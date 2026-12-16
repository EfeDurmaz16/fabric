//! Local previews of an authority-acknowledged plain workspace result.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use fabric_core::id::SnapshotId;
use fabric_core::managed::AcceptedCheckpointPair;
use fabric_core::path::RelPath;
use fabric_core::snapshot::{Entry, EntryKind, Mode};

use crate::diff::{
    CheckpointDiffError, PathChange, PathVersion, checkpoint_diff, workspace_entries,
};
use crate::durable::{fsync_dir, temp_path};
use crate::restore::{RestoreError, RestoreReport, open_up, restore_review_side};
use crate::store::{Store, StoreError};

/// A pinned comparison with separate base, target and child workspaces.
#[derive(Debug)]
pub struct CheckpointReview {
    /// The journal-bound job, attempt, generation, base and child result.
    pub pair: AcceptedCheckpointPair,
    /// The private directory that contains all three workspaces.
    pub root: PathBuf,
    /// The starting workspace of the child attempt.
    pub base: ReviewSide,
    /// The workspace the reviewer is comparing the change against.
    pub target: ReviewSide,
    /// The acknowledged output of the child attempt.
    pub child: ReviewSide,
    /// Paths changed by the child, ordered by relative path.
    pub changes: Vec<ReviewedPath>,
}

/// One verified tree in the review directory.
#[derive(Debug)]
pub struct ReviewSide {
    /// The snapshot this tree was restored from.
    pub snapshot: SnapshotId,
    /// The directory containing this tree.
    pub workspace: PathBuf,
    /// The restore's report, including links that point outside this tree.
    pub restored: RestoreReport,
}

/// How a child change compares with the independently pinned target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewDisposition {
    /// The target path already matches the child's version.
    AlreadyPresent,
    /// The target path retains the base version and has no structural conflict.
    Incoming,
    /// The target diverged, or applying the child change could replace a target subtree.
    Conflict,
}

/// One path in the review report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewedPath {
    /// The path relative to each side's workspace.
    pub path: RelPath,
    /// The comparison against the target.
    pub disposition: ReviewDisposition,
}

/// Why the preview could not be prepared.
#[derive(Debug, thiserror::Error)]
pub enum CheckpointReviewError {
    /// The child change could not be determined.
    #[error(transparent)]
    Diff(#[from] CheckpointDiffError),
    /// A pinned base or target manifest could not be read.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// This preview does not compare Git workspaces.
    #[error("Git targets require a Git review")]
    GitTarget,
    /// The preview directory could not be created below the supplied parent.
    #[error("create review directory {path}: {source}")]
    Directory {
        /// The new directory's path.
        path: PathBuf,
        /// The filesystem error.
        #[source]
        source: io::Error,
    },
    /// A side could not be restored and verified.
    #[error(transparent)]
    Restore(#[from] RestoreError),
}

type Entries<'a> = BTreeMap<&'a str, &'a Entry>;

fn matches_version(entry: Option<&Entry>, version: Option<&PathVersion>) -> bool {
    match (entry, version) {
        (Some(entry), Some(version)) => entry.kind == version.kind && entry.mode == version.mode,
        (None, None) => true,
        _ => false,
    }
}

fn is_dir(entry: Option<&Entry>) -> bool {
    entry.is_some_and(|entry| entry.kind == EntryKind::Dir)
}

fn descendants<'a>(
    entries: &'a Entries<'_>,
    prefix: &'a str,
) -> impl Iterator<Item = (&'a str, &'a EntryKind, Mode)> + 'a {
    entries
        .range(prefix..)
        .take_while(move |(path, _)| path.starts_with(prefix))
        .map(|(path, entry)| (*path, &entry.kind, entry.mode))
}

fn disposition(change: &PathChange, base: &Entries<'_>, target: &Entries<'_>) -> ReviewDisposition {
    let path = change.path.as_str();
    let there = target.get(path).copied();
    if matches_version(there, change.after.as_ref()) {
        return ReviewDisposition::AlreadyPresent;
    }
    if !matches_version(there, change.before.as_ref()) {
        return ReviewDisposition::Conflict;
    }
    let ancestor_changed = path.match_indices('/').any(|(split, _)| {
        let prefix = &path[..split];
        let ancestor = target.get(prefix).copied();
        !is_dir(ancestor) && (ancestor.is_some() || is_dir(base.get(prefix).copied()))
    });
    let replaces_changed_subtree = is_dir(there)
        && !change
            .after
            .as_ref()
            .is_some_and(|entry| entry.kind == EntryKind::Dir)
        && {
            let prefix = format!("{path}/");
            !descendants(base, &prefix).eq(descendants(target, &prefix))
        };
    if ancestor_changed || replaces_changed_subtree {
        ReviewDisposition::Conflict
    } else {
        ReviewDisposition::Incoming
    }
}

/// Prepare a local review under an existing private `scratch_parent` chosen
/// by the caller. The target is selected independently by the local reviewer.
/// The original workspaces, journal and checkpoints are unchanged. Only the
/// new review directory is written. Harness state and cache files are omitted.
/// Even when paths conflict, the child workspace stays available separately.
pub fn preview_checkpoint_review(
    store: &Store,
    pair: &AcceptedCheckpointPair,
    target: SnapshotId,
    scratch_parent: &Path,
) -> Result<CheckpointReview, CheckpointReviewError> {
    let diff = checkpoint_diff(store, pair)?;
    let target_manifest = store.manifest(target)?;
    if target_manifest.git.is_some() {
        return Err(CheckpointReviewError::GitTarget);
    }
    let base_manifest = store.manifest(pair.base())?;
    let base_entries = workspace_entries(&base_manifest)
        .map(|entry| (entry.rel_path.as_str(), entry))
        .collect();
    let target_entries = workspace_entries(&target_manifest)
        .map(|entry| (entry.rel_path.as_str(), entry))
        .collect();
    let changes = diff
        .paths
        .into_iter()
        .map(|change| ReviewedPath {
            disposition: disposition(&change, &base_entries, &target_entries),
            path: change.path,
        })
        .collect();

    let root = temp_path(scratch_parent).with_extension("review");
    let [base, target, child] = restore_sides(
        store,
        &root,
        [pair.base(), target, pair.result()],
        fsync_dir,
    )?;
    Ok(CheckpointReview {
        pair: *pair,
        root,
        base,
        target,
        child,
        changes,
    })
}

fn restore_sides(
    store: &Store,
    root: &Path,
    [base, target, child]: [SnapshotId; 3],
    flush: impl FnOnce(&Path) -> io::Result<()>,
) -> Result<[ReviewSide; 3], CheckpointReviewError> {
    fs::DirBuilder::new()
        .mode(0o700)
        .create(root)
        .map_err(|source| CheckpointReviewError::Directory {
            path: root.to_owned(),
            source,
        })?;
    let restore_side = |name: &str, snapshot| -> Result<ReviewSide, RestoreError> {
        let workspace = root.join(name);
        let restored = restore_review_side(store, snapshot, &workspace)?;
        Ok(ReviewSide {
            snapshot,
            workspace,
            restored,
        })
    };
    let sides = (|| {
        let sides = [
            restore_side("base", base)?,
            restore_side("target", target)?,
            restore_side("child", child)?,
        ];
        flush(root).map_err(|source| RestoreError::Io {
            path: root.to_owned(),
            source,
        })?;
        Ok(sides)
    })();
    if sides.is_err() {
        let _ = open_up(root);
        let _ = fs::remove_dir_all(root);
    }
    sides
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{CaptureRequest, UnmeasuredKeys, capture};
    use crate::objects::ChunkParams;
    use crate::policy::IgnorePolicy;
    use fabric_core::id::{JobId, NodeId};

    #[test]
    fn failed_flush_discards_all_sides_and_allows_retry() -> Result<(), Box<dyn std::error::Error>>
    {
        let temp = tempfile::tempdir()?;
        let mut store = Store::create(&temp.path().join("store"), ChunkParams::DEFAULT)?;
        let source = temp.path().join("source");
        fs::create_dir(&source)?;
        fs::write(source.join("input"), b"original")?;
        let captured = capture(
            &store,
            &CaptureRequest {
                root: &source,
                job_id: JobId::from_bytes([7; 16]),
                created_by: NodeId::from_bytes([1; 32]),
                created_at: 1_760_000_000_000,
                parent: None,
                policy: &IgnorePolicy::default(),
                carry_keys: &UnmeasuredKeys,
                harness_state: None,
                env_spec: None,
                allow_large_untracked: false,
            },
        )?;
        let snapshot = store.publish(&captured.manifest)?;
        let root = temp.path().join("review");
        let error = restore_sides(&store, &root, [snapshot; 3], |dir| {
            assert_eq!(dir, root);
            for name in ["base", "target", "child"] {
                assert_eq!(fs::read(dir.join(name).join("input"))?, b"original");
            }
            Err(io::Error::other("injected flush failure"))
        })
        .unwrap_err();
        let CheckpointReviewError::Restore(RestoreError::Io { path, source }) = error else {
            return Err(error.into());
        };
        assert_eq!(path, root);
        assert_eq!(source.to_string(), "injected flush failure");
        assert!(!root.try_exists()?);
        let sides = restore_sides(&store, &root, [snapshot; 3], fsync_dir)?;
        for side in sides {
            assert_eq!(side.restored.verified, 1);
            assert_eq!(fs::read(side.workspace.join("input"))?, b"original");
        }
        Ok(())
    }
}
