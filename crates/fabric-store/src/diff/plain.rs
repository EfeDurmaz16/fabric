//! Read plain review changes without materializing three workspace trees.

use std::collections::{HashMap, HashSet, hash_map};

use fabric_core::id::{ChunkHasher, ChunkId, SnapshotId};
use fabric_core::managed::AcceptedCheckpointPair;
use fabric_core::managed::review_diff::{Change, Version, edit};
use fabric_core::snapshot::{Entry, EntryKind, SnapshotManifest};

use super::{
    CheckpointDiffError, PathVersion, compare_workspace_entries, verified_result, workspace_entries,
};
use crate::capture::LARGE_UNTRACKED_LIMIT;
use crate::store::{Store, StoreError};

/// Compare the original target to the accepted result, even when a retry
/// started at a different base. Verify all three snapshots before returning
/// changes. `None` asks the caller to use the full preview path.
pub fn verified_changes(
    store: &Store,
    pair: &AcceptedCheckpointPair,
    target: SnapshotId,
    edit_budget: u32,
) -> Result<Option<Vec<Change>>, CheckpointDiffError> {
    Ok(
        verified_batch_changes(store, &[(*pair, target)], edit_budget)?
            .and_then(|mut rows| rows.pop()),
    )
}

/// Compare selections in order with one set of verified object lengths.
/// Drop the ID map at the end of this call. Later batches must reread the
/// stored bytes. A preview fallback returns no partial rows or excerpts.
pub fn verified_batch_changes(
    store: &Store,
    selections: &[(AcceptedCheckpointPair, SnapshotId)],
    edit_budget: u32,
) -> Result<Option<Vec<Vec<Change>>>, CheckpointDiffError> {
    let mut batch = Batch::new(edit_budget as usize);
    let mut rows = Vec::new();
    // Source projections may have different targets. Keep just one target
    // resident and preserve the submitted order for the shared edit budget.
    for group in selections.chunk_by(|a, b| a.1 == b.1) {
        let target = store.manifest(group[0].1)?;
        // Decode at most eight small (256 KiB encoded) results together.
        // Large manifests and catalog errors stay on the ordered path. The
        // catalog hint only selects concurrency, never proves integrity.
        let mut first = true;
        for window in group.chunks(8) {
            let results = crate::objects::read_siblings(window, |(pair, _)| {
                (window.len() > 1
                    && store
                        .snapshot(pair.result())
                        .is_ok_and(|row| row.manifest_len <= 256 << 10))
                .then(|| verified_result(store, pair.result(), pair.token().job))
            });
            for ((pair, target_id), loaded) in window.iter().zip(results) {
                // Limit retained state across comparisons. A single comparison
                // remains subject to the existing manifest limits.
                if batch.lengths.len() > 1 << 20 {
                    return Ok(None);
                }
                let result = loaded
                    .unwrap_or_else(|| verified_result(store, pair.result(), pair.token().job))?;
                let retry;
                let base = if pair.base() == *target_id {
                    &target
                } else if pair.base() == pair.result() {
                    &result
                } else {
                    retry = store.manifest(pair.base())?;
                    &retry
                };
                let Some(changes) = batch.compare(store, base, &target, &result, first)? else {
                    return Ok(None);
                };
                rows.push(changes);
                first = false;
            }
        }
    }
    Ok(Some(rows))
}

/// The checks [`verified_changes`] makes before it compares, for a caller
/// that reads the changed files itself. Every object of all three snapshots
/// is read and hashed. `false` asks for the full preview.
pub(crate) fn verified(
    store: &Store,
    [base, target, result]: [&SnapshotManifest; 3],
) -> Result<bool, CheckpointDiffError> {
    if [base, target, result].iter().any(|m| m.git.is_some()) {
        return Ok(false);
    }
    let mut batch = Batch::default();
    let mut usable = true;
    for (manifest, compared) in [(target, true), (result, true), (base, false)] {
        usable &= batch.verify(store, manifest, compared)?;
    }
    Ok(usable)
}

/// A path as a reader of the restored tree would describe it.
pub(crate) fn described(store: &Store, entry: &Entry) -> Result<Version, StoreError> {
    Ok(describe(store, &HashMap::new(), entry.into(), false)?.0)
}

#[derive(Default)]
struct Batch {
    lengths: HashMap<ChunkId, u64>,
    budget: usize,
    excerpts: HashMap<ChunkId, Box<[u8]>>,
    excerpt_bytes: usize,
    paths: usize,
    path_bytes: usize,
    #[cfg(test)]
    reads: usize,
}

impl Batch {
    fn new(budget: usize) -> Self {
        Self {
            budget,
            ..Self::default()
        }
    }

    fn compare(
        &mut self,
        store: &Store,
        base: &SnapshotManifest,
        target: &SnapshotManifest,
        result: &SnapshotManifest,
        first_in_group: bool,
    ) -> Result<Option<Vec<Change>>, CheckpointDiffError> {
        if [base, target, result].iter().any(|m| m.git.is_some()) {
            return Ok(None);
        }
        let paths = compare_workspace_entries(target, result);
        if self.budget > 0 {
            // Reuse a common edited input too. Read its bytes once, before
            // the length pass, so the same read serves both purposes.
            for path in &paths {
                for side in [&path.before, &path.after].into_iter().flatten() {
                    self.prepare_excerpt(store, side)?;
                }
            }
        }
        // A recovery can start from a third snapshot. Restore streamed that
        // base, but the CLI only ever read whole files from target and result.
        let retry = (!std::ptr::eq(base, target) && !std::ptr::eq(base, result)).then_some(base);
        let mut needs_preview = false;
        // The immutable target is borrowed from the same manifest for the
        // entire group. Results and independent retry bases still vary.
        for (manifest, compared) in first_in_group
            .then_some((target, true))
            .into_iter()
            .chain([(result, true)])
            .chain(retry.map(|base| (base, false)))
        {
            needs_preview |= !self.verify(store, manifest, compared)?;
        }
        if needs_preview {
            return Ok(None);
        }

        let mut changes = Vec::new();

        for path in paths {
            // Bound the in-memory reply. The transport checks the encoded frame.
            self.path_bytes += path.path.as_str().len();
            self.paths += 1;
            if self.paths > 64 * 1024 || self.path_bytes > 16 << 20 {
                return Ok(None);
            }
            // Restore creates a fresh link. On macOS its permissions depend on
            // the daemon's umask, which is not recorded in either manifest.
            if !cfg!(target_os = "linux")
                && [&path.before, &path.after]
                    .into_iter()
                    .flatten()
                    .any(|v| matches!(v.kind, EntryKind::Symlink { .. }))
            {
                return Ok(None);
            }
            let (before, left) = version(store, &self.excerpts, path.before, self.budget > 0)?;
            let (after, right) = version(store, &self.excerpts, path.after, self.budget > 0)?;
            // Equal bytes may have different chunk boundaries.
            if before == after {
                continue;
            }
            changes.push(Change {
                path: path.path.as_str().to_owned(),
                before,
                after,
                edit: left
                    .zip(right)
                    .and_then(|(a, b)| edit(&a, &b, &mut self.budget)),
            });
        }
        Ok(Some(changes))
    }

    // Keep at most 4 MiB of small changed inputs for this request only.
    // Large files and excess data use the normal read path.
    fn prepare_excerpt(&mut self, store: &Store, side: &PathVersion) -> Result<(), StoreError> {
        const LIMIT: usize = 4 << 20;
        let EntryKind::File { size, chunks } = &side.kind else {
            return Ok(());
        };
        if *size > 128 * 1024 {
            return Ok(());
        }
        for &id in chunks {
            if self.excerpts.len() >= 4096 || self.excerpt_bytes >= LIMIT {
                break;
            }
            if let hash_map::Entry::Vacant(slot) = self.excerpts.entry(id) {
                let data = store.objects().review_bytes(id)?;
                #[cfg(test)]
                {
                    self.reads += 1;
                }
                self.lengths.insert(id, data.len() as u64);
                if data.len() > LIMIT - self.excerpt_bytes {
                    self.excerpt_bytes = LIMIT;
                    break;
                }
                self.excerpt_bytes += data.len();
                slot.insert(data.into_boxed_slice());
            }
        }
        Ok(())
    }

    fn verify(
        &mut self,
        store: &Store,
        manifest: &SnapshotManifest,
        compared: bool,
    ) -> Result<bool, CheckpointDiffError> {
        let mut missing = Vec::new();
        for id in Store::data_chunks(manifest) {
            if let hash_map::Entry::Vacant(slot) = self.lengths.entry(id) {
                // No placeholder survives a failed read: the entire batch fails.
                slot.insert(0);
                missing.push(id);
            }
        }
        if !missing.is_empty() {
            let sizes = store
                .objects()
                .verified_lengths(&missing)
                .map_err(StoreError::from)?;
            #[cfg(test)]
            {
                self.reads += missing.len();
            }
            for (id, len) in missing.into_iter().zip(sizes) {
                self.lengths.insert(id, len);
            }
        }
        // Size, permissions and path layout are properties of each manifest,
        // even when its bytes were already verified for another selection.
        check_layout(manifest, &self.lengths, compared)
    }
}

fn check_layout(
    manifest: &SnapshotManifest,
    lengths: &HashMap<ChunkId, u64>,
    compared: bool,
) -> Result<bool, CheckpointDiffError> {
    // Respect the owner's read and directory search permissions just as
    // the preview reader would. Let the filesystem decide unusual cases.
    if manifest
        .root_meta
        .is_some_and(|meta| meta.mode.bits() & 0o500 != 0o500)
    {
        return Ok(false);
    }
    let mut directories = HashSet::new();
    for entry in workspace_entries(manifest) {
        let name = entry.rel_path.as_str();
        // A restore invents permissions for implicit parent directories.
        if let Some((parent, _)) = name.rsplit_once('/')
            && !directories.contains(parent)
        {
            return Ok(false);
        }
        match &entry.kind {
            EntryKind::Dir => {
                if entry.mode.bits() & 0o500 != 0o500 {
                    return Ok(false);
                }
                directories.insert(name);
            }
            EntryKind::Symlink { target }
                if target.is_empty() || target.contains('\0') || target.len() >= 1024 =>
            {
                return Ok(false);
            }
            EntryKind::Symlink { .. } => {}
            EntryKind::File { size, chunks } => {
                if entry.mode.bits() & 0o400 == 0 {
                    return Ok(false);
                }
                let held = chunks.iter().map(|id| lengths[id]).sum::<u64>();
                if held != *size {
                    return Err(StoreError::SizeMismatch {
                        path: entry.rel_path.clone(),
                        size: *size,
                        held,
                    }
                    .into());
                }
                // Let the CLI enforce its review limit on the preview. Its
                // JSON error code must be independent of daemon version.
                if compared && *size > LARGE_UNTRACKED_LIMIT {
                    return Ok(false);
                }
            }
        }
    }
    Ok(true)
}

fn version(
    store: &Store,
    excerpts: &HashMap<ChunkId, Box<[u8]>>,
    entry: Option<PathVersion>,
    excerpt: bool,
) -> Result<(Option<Version>, Option<String>), StoreError> {
    let Some(entry) = entry else {
        return Ok((None, Some(String::new())));
    };
    let (version, text) = describe(store, excerpts, entry, excerpt)?;
    Ok((Some(version), text))
}

fn describe(
    store: &Store,
    excerpts: &HashMap<ChunkId, Box<[u8]>>,
    entry: PathVersion,
    excerpt: bool,
) -> Result<(Version, Option<String>), StoreError> {
    let mut mode = u32::from(entry.mode.bits());
    let mut text = None;
    let (kind, hash) = match entry.kind {
        EntryKind::Dir => ("directory", None),
        EntryKind::Symlink { target } => {
            mode = 0o777; // Linux symlink permissions are fixed.
            ("symlink", Some(ChunkId::of(target.as_bytes())))
        }
        EntryKind::File { size, chunks } => {
            let excerpt = excerpt && size <= 128 * 1024;
            let hash = if let [id] = chunks.as_slice()
                && !excerpt
            {
                *id
            } else {
                // Only an excerpt, which is small, is held whole.
                let mut hasher = ChunkHasher::default();
                let mut bytes = Vec::new();
                for id in chunks {
                    let read;
                    let data = if let Some(data) = excerpts.get(&id) {
                        data
                    } else {
                        read = store.objects().review_bytes(id)?;
                        read.as_slice()
                    };
                    hasher.update(data);
                    if excerpt {
                        bytes.extend_from_slice(data);
                    }
                }
                if excerpt && !bytes.contains(&0) {
                    text = String::from_utf8(bytes).ok();
                }
                hasher.finish()
            };
            ("file", Some(hash))
        }
    };
    Ok((
        Version {
            kind: kind.to_owned(),
            mode,
            blake3: hash.map(|id| id.to_string()),
        },
        text,
    ))
}

#[cfg(test)]
mod tests;
