//! Read plain review changes without materializing three workspace trees.

use std::collections::{HashMap, HashSet, hash_map};

use fabric_core::id::{ChunkId, SnapshotId};
use fabric_core::managed::AcceptedCheckpointPair;
use fabric_core::managed::review_diff::{Change, Version, edit};
use fabric_core::snapshot::{EntryKind, SnapshotManifest};

use super::{
    CheckpointDiffError, PathVersion, compare_workspace_entries, verified_manifests,
    workspace_entries,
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
    let (base, result) = verified_manifests(store, pair)?;
    let independent;
    let target = if target == pair.base() {
        &base
    } else if target == pair.result() {
        &result
    } else {
        independent = store.manifest(target)?;
        &independent
    };
    compare(store, &base, target, &result, edit_budget as usize)
}

fn compare(
    store: &Store,
    base: &SnapshotManifest,
    target: &SnapshotManifest,
    result: &SnapshotManifest,
    mut budget: usize,
) -> Result<Option<Vec<Change>>, CheckpointDiffError> {
    let mut lengths = HashMap::new();
    // A recovery can start from a third snapshot. Restore streamed that
    // base, but the CLI only ever read whole files from target and result.
    let retry = (!std::ptr::eq(base, target) && !std::ptr::eq(base, result)).then_some(base);
    let mut needs_preview = false;
    for (manifest, compared) in [(target, true), (result, true)]
        .into_iter()
        .chain(retry.map(|base| (base, false)))
    {
        if manifest.git.is_some() {
            return Ok(None);
        }
        needs_preview |= !verify(store, manifest, &mut lengths, compared)?;
    }
    if needs_preview {
        return Ok(None);
    }

    let mut changes = Vec::new();
    let mut path_bytes = 0;
    for path in compare_workspace_entries(target, result) {
        // Bound the in-memory reply. The transport checks the encoded frame.
        path_bytes += path.path.as_str().len();
        if changes.len() >= 64 * 1024 || path_bytes > 16 << 20 {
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
        let (before, left) = version(store, path.before, budget > 0)?;
        let (after, right) = version(store, path.after, budget > 0)?;
        // Equal bytes may have different chunk boundaries.
        if before == after {
            continue;
        }
        changes.push(Change {
            path: path.path.as_str().to_owned(),
            before,
            after,
            edit: left.zip(right).and_then(|(a, b)| edit(&a, &b, &mut budget)),
        });
    }
    Ok(Some(changes))
}

// Keep only lengths across snapshots. ObjectStore::read verifies the hash
// even for unchanged files, cache bytes, harness state and environment specs.
fn verify(
    store: &Store,
    manifest: &SnapshotManifest,
    lengths: &mut HashMap<ChunkId, u64>,
    compared: bool,
) -> Result<bool, CheckpointDiffError> {
    for id in Store::data_chunks(manifest) {
        if let hash_map::Entry::Vacant(slot) = lengths.entry(id) {
            slot.insert(store.objects().read(id).map_err(StoreError::from)?.len() as u64);
        }
    }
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
    entry: Option<PathVersion>,
    excerpt: bool,
) -> Result<(Option<Version>, Option<String>), StoreError> {
    let Some(entry) = entry else {
        return Ok((None, Some(String::new())));
    };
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
                let mut bytes = Vec::new();
                for id in chunks {
                    bytes.extend(store.objects().read(id)?);
                }
                let hash = ChunkId::of(&bytes);
                if excerpt && !bytes.contains(&0) {
                    text = String::from_utf8(bytes).ok();
                }
                hash
            };
            ("file", Some(hash))
        }
    };
    Ok((
        Some(Version {
            kind: kind.to_owned(),
            mode,
            blake3: hash.map(|id| id.to_string()),
        }),
        text,
    ))
}

#[cfg(test)]
mod tests;
