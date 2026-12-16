//! Compare the workspace files carried by an accepted checkpoint.

use std::collections::{BTreeMap, HashSet};

use fabric_core::id::{JobId, SnapshotId};
use fabric_core::managed::AcceptedCheckpointPair;
use fabric_core::path::RelPath;
use fabric_core::snapshot::{Entry, EntryKind, Mode, SnapshotManifest};

pub mod git;
mod plain;

pub use plain::verified_changes;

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
    /// The CLI cannot read files above its review limit.
    #[error("review file exceeds 64 MiB")]
    FileTooLarge,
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
        !roots.contains(path)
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
    if result.job_id != expected {
        return Err(CheckpointDiffError::WrongResultJob {
            actual: result.job_id,
            expected,
        });
    }

    Ok(result)
}

fn compare_workspace_entries(
    base: &SnapshotManifest,
    result: &SnapshotManifest,
) -> Vec<PathChange> {
    compare_entries(workspace_entries(base), workspace_entries(result))
}

fn compare_entries<'a>(
    base: impl Iterator<Item = &'a Entry>,
    result: impl Iterator<Item = &'a Entry>,
) -> Vec<PathChange> {
    let mut paths = BTreeMap::new();
    for entry in base {
        paths.entry(&entry.rel_path).or_insert((None, None)).0 = Some(entry);
    }
    for entry in result {
        paths.entry(&entry.rel_path).or_insert((None, None)).1 = Some(entry);
    }

    paths
        .into_iter()
        .filter_map(|(path, (before, after))| {
            if let (Some(before), Some(after)) = (before, after)
                && before.mode == after.mode
                && before.kind == after.kind
            {
                return None;
            }
            Some(PathChange {
                path: path.clone(),
                before: before.map(PathVersion::from),
                after: after.map(PathVersion::from),
            })
        })
        .collect()
}
