//! What accepting a plain result needs: the changed files of both sides on
//! disk, and a list that says what every other file holds.
//!
//! Invariant: every object of all three snapshots is read and hashed, as for
//! the full preview, and each file written here is read back against the
//! store. A caller proves its checkout against the list, so a comparison
//! this module cannot describe exactly as restored trees would is left to
//! [`preview_checkpoint_review`](crate::review::preview_checkpoint_review).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use fabric_core::managed::AcceptedCheckpointPair;
use fabric_core::managed::review_diff::Listing;
use fabric_core::snapshot::{Entry, EntryKind, SnapshotManifest};

use crate::diff::{
    PathChange, check_job, compare_workspace_entries, described, verified, workspace_entries,
};
use crate::durable::temp_path;
use crate::restore::{open_up, restore_review_files};
use crate::review::CheckpointReviewError;
use crate::store::{Store, StoreError};

/// The changed files of both sides in a private directory of their own.
#[derive(Debug)]
pub struct ReviewChanges {
    /// Holds `target` and `child`, each with only the files that differ.
    pub root: PathBuf,
    /// Every file and link of both sides, changed or not.
    pub listing: Listing,
}

/// Prepare the changes from `target` to `result` in a new directory under
/// `scratch_parent`, which the caller then owns. `base` and `result` are the
/// manifests of `pair`. `None` asks for the full preview.
pub fn prepare_review_changes(
    store: &Store,
    pair: &AcceptedCheckpointPair,
    [base, target, result]: [&SnapshotManifest; 3],
    scratch_parent: &Path,
) -> Result<Option<ReviewChanges>, CheckpointReviewError> {
    check_job(result, pair.token().job)?;
    if !verified(store, [base, target, result])? {
        return Ok(None);
    }
    let changes = compare_workspace_entries(target, result);
    if respells_a_directory(target, &changes) {
        return Ok(None);
    }
    let differing = changes
        .iter()
        .map(|change| change.path.as_str())
        .collect::<HashSet<_>>();
    let listing = listing(store, [target, result], &differing)?;
    let root = temp_path(scratch_parent).with_extension("changes");
    let written = write(store, &root, [target, result], &differing);
    if written.is_err() {
        let _ = open_up(&root);
        let _ = fs::remove_dir_all(&root);
    }
    written?;
    Ok(Some(ReviewChanges { root, listing }))
}

// Where names that differ only in case are one name, a directory the result
// adds can be one the target has. Only the restored trees show that. Letters
// outside ASCII fold by rules of the filesystem's own.
fn respells_a_directory(target: &SnapshotManifest, changes: &[PathChange]) -> bool {
    let added = changes
        .iter()
        .filter(|change| change.before.is_none())
        .filter(|change| matches!(&change.after, Some(v) if v.kind == EntryKind::Dir))
        .map(|change| change.path.as_str().to_ascii_lowercase())
        .collect::<HashSet<_>>();
    added.iter().any(|path| !path.is_ascii())
        || !added.is_empty()
            && workspace_entries(target).any(|entry| {
                entry.kind == EntryKind::Dir
                    && added.contains(&entry.rel_path.as_str().to_ascii_lowercase())
            })
}

fn files(manifest: &SnapshotManifest) -> impl Iterator<Item = (&str, &Entry)> {
    workspace_entries(manifest)
        .filter(|entry| entry.kind != EntryKind::Dir)
        .map(|entry| (entry.rel_path.as_str(), entry))
}

fn listing(
    store: &Store,
    [target, result]: [&SnapshotManifest; 2],
    changed: &HashSet<&str>,
) -> Result<Listing, StoreError> {
    let mut before = BTreeMap::new();
    for (path, entry) in files(target) {
        before.insert(path.to_owned(), described(store, entry)?);
    }
    let mut after = BTreeMap::new();
    for (path, entry) in files(result) {
        // A path that did not change has the same chunks and mode here.
        let version = match before.get(path) {
            Some(same) if !changed.contains(path) => same.clone(),
            _ => described(store, entry)?,
        };
        after.insert(path.to_owned(), version);
    }
    Ok(Listing {
        target: before,
        child: after,
    })
}

fn write(
    store: &Store,
    root: &Path,
    [target, result]: [&SnapshotManifest; 2],
    changed: &HashSet<&str>,
) -> Result<(), CheckpointReviewError> {
    let directory = |path: &Path| {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(path)
            .map_err(|source| CheckpointReviewError::Directory {
                path: path.to_owned(),
                source,
            })
    };
    directory(root)?;
    for (name, manifest) in [("target", target), ("child", result)] {
        let side = root.join(name);
        directory(&side)?;
        let files = files(manifest)
            .filter(|(path, _)| changed.contains(path))
            .map(|(_, entry)| entry.clone())
            .collect::<Vec<_>>();
        restore_review_files(store, &files, &side)?;
    }
    Ok(())
}
