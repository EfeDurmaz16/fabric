//! Compare the workspace files carried by an accepted checkpoint.

use std::collections::HashSet;

use fabric_core::id::{JobId, SnapshotId};
use fabric_core::managed::AcceptedCheckpointPair;
use fabric_core::path::RelPath;
use fabric_core::snapshot::{Entry, EntryKind, Mode, SnapshotManifest};

pub mod git;
mod plain;

pub(crate) use plain::{described, verified};
pub use plain::{verified_batch_changes, verified_changes};

use crate::store::{Store, StoreError};

/// The workspace changes between the pinned base and the accepted output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointDiff {
    /// The authority-validated provenance of the two snapshots.
    pub pair: AcceptedCheckpointPair,
    /// Added, removed or changed paths in relative path order.
    pub paths: Vec<PathChange>,
}

/// What changed at one workspace path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathChange {
    /// The path relative to the workspace root.
    pub path: RelPath,
    /// The base version, absent for an addition.
    pub before: Option<PathVersion>,
    /// The result version, absent for a removal.
    pub after: Option<PathVersion>,
}

/// A path's content references and permissions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathVersion {
    /// The path kind, with chunk references for regular files.
    pub kind: EntryKind,
    /// The captured permissions.
    pub mode: Mode,
}

impl From<&Entry> for PathVersion {
    fn from(entry: &Entry) -> Self {
        Self {
            kind: entry.kind.clone(),
            mode: entry.mode,
        }
    }
}

/// Why a checkpoint file diff could not be read.
#[derive(Debug, thiserror::Error)]
pub enum CheckpointDiffError {
    /// A verified manifest could not be read.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The result manifest was captured for a different job.
    #[error("result manifest belongs to job {actual}, expected {expected}")]
    WrongResultJob {
        /// The job named by the manifest.
        actual: JobId,
        /// The job named by the authority.
        expected: JobId,
    },
    /// Git worktree content lives in the captured Git tree.
    #[error("Git checkpoints require a Git tree comparison")]
    GitWorkspace,
}

/// The workspace entries outside cache roots, including when cache bytes were carried.
pub fn workspace_entries(manifest: &SnapshotManifest) -> impl Iterator<Item = &Entry> {
    let roots: HashSet<&str> = manifest
        .caches
        .iter()
        .map(|cache| cache.path.as_str())
        .collect();
    manifest.files.iter().filter(move |entry| {
        let path = entry.rel_path.as_str();
        roots.is_empty()
            || !roots.contains(path)
                && !path
                    .match_indices('/')
                    .any(|(end, _)| roots.contains(&path[..end]))
    })
}

/// Compare a journal-bound pair in the authority's store. This read-only
/// path covers non-Git workspaces. It compares captured paths and their
/// contents and modes. It excludes caches, harness state and mtime-only changes.
pub fn checkpoint_diff(
    store: &Store,
    pair: &AcceptedCheckpointPair,
) -> Result<CheckpointDiff, CheckpointDiffError> {
    let (base, result) = verified_manifests(store, pair)?;
    if base.git.is_some() || result.git.is_some() {
        return Err(CheckpointDiffError::GitWorkspace);
    }
    Ok(CheckpointDiff {
        pair: *pair,
        paths: compare_workspace_entries(&base, &result),
    })
}

pub(crate) fn verified_manifests(
    store: &Store,
    pair: &AcceptedCheckpointPair,
) -> Result<(SnapshotManifest, SnapshotManifest), CheckpointDiffError> {
    let result = verified_result(store, pair.result(), pair.token().job)?;
    let base = store.manifest(pair.base())?;
    Ok((base, result))
}

fn verified_result(
    store: &Store,
    snapshot: SnapshotId,
    expected: JobId,
) -> Result<SnapshotManifest, CheckpointDiffError> {
    let result = store.manifest(snapshot)?;
    check_job(&result, expected)?;
    Ok(result)
}

pub(crate) fn check_job(
    result: &SnapshotManifest,
    expected: JobId,
) -> Result<(), CheckpointDiffError> {
    if result.job_id != expected {
        return Err(CheckpointDiffError::WrongResultJob {
            actual: result.job_id,
            expected,
        });
    }
    Ok(())
}

pub(crate) fn compare_workspace_entries(
    base: &SnapshotManifest,
    result: &SnapshotManifest,
) -> Vec<PathChange> {
    compare_entries(workspace_entries(base), workspace_entries(result))
}

fn compare_entries<'a>(
    base: impl Iterator<Item = &'a Entry>,
    result: impl Iterator<Item = &'a Entry>,
) -> Vec<PathChange> {
    // Both iterators filter validated manifests already sorted by path.
    // Walk them in lockstep without allocating a tree for every sibling.
    let (mut base, mut result) = (base.peekable(), result.peekable());
    let mut paths = Vec::new();
    while let Some(&left) = base.peek() {
        let right = result.next_if(|r| r.rel_path <= left.rel_path);
        if let Some(r) = right
            && r.rel_path < left.rel_path
        {
            paths.push(PathChange {
                path: r.rel_path.clone(),
                before: None,
                after: Some(r.into()),
            });
            continue;
        }
        base.next();
        if right.is_some_and(|r| r.mode == left.mode && r.kind == left.kind) {
            continue;
        }
        paths.push(PathChange {
            path: left.rel_path.clone(),
            before: Some(left.into()),
            after: right.map(PathVersion::from),
        });
    }
    paths.extend(result.map(|entry| PathChange {
        path: entry.rel_path.clone(),
        before: None,
        after: Some(entry.into()),
    }));
    paths
}
