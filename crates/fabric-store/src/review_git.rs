//! Offline review checkouts for an acknowledged committed Git result.

use std::fs;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use fabric_core::git::GitOid;
use fabric_core::id::SnapshotId;
use fabric_core::managed::AcceptedCheckpointPair;
use fabric_core::path::RelPath;
use fabric_core::snapshot::{GitState, SnapshotManifest};

use crate::diff::git::{
    GitCheckpointDiff, GitCheckpointDiffError, GitPathVersion, GitTreeMode, compare_verified_git,
    head_commit,
};
use crate::diff::{CheckpointDiffError, verified_manifests};
use crate::durable::temp_path;
use crate::git::{Git, GitError};
use crate::restore::{
    CheckpointRepository, Durability, RestoreError, RestoreRequest, Verify,
    load_checkpoint_objects, open_up, restore,
};
use crate::store::{Store, StoreError};

/// A disposable Git checkout and its exact accepted child source.
#[derive(Debug)]
pub struct GitCheckpointReview {
    /// The accepted pair and committed, index and worktree changes it describes.
    pub diff: GitCheckpointDiff,
    /// The snapshot reviewed as the target.
    pub target_snapshot: SnapshotId,
    /// The pinned commit that remains as the review checkout's detached HEAD.
    pub target_commit: GitOid,
    /// The exact clean staged tree, present only when Git staged the result.
    pub staged_tree: Option<GitOid>,
    /// The private directory holding the two checkouts.
    pub root: PathBuf,
    /// The scratch checkout with staged changes or an unmerged index.
    pub checkout: PathBuf,
    /// A separate, unmodified restore of the accepted child snapshot.
    pub child: PathBuf,
    /// Whether Git could stage the change without a conflict.
    pub status: GitReviewStatus,
}

impl GitCheckpointReview {
    /// Read the distinct paths Git left unmerged in the scratch checkout.
    pub fn conflict_paths(&self) -> Result<Vec<RelPath>, GitError> {
        let output = Git::new(&self.checkout).run(&[
            "--no-replace-objects",
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--name-only",
            "--diff-filter=U",
            "-z",
        ])?;
        Git::records(&output)
            .map(|record| {
                let path = Git::text("conflict path", record)?;
                RelPath::parse(path).map_err(|_| GitError::Parse {
                    what: "conflict path",
                    text: path.to_owned(),
                })
            })
            .collect()
    }
}

/// The state of a detached review checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitReviewStatus {
    /// Git staged the changes without creating a commit.
    Staged,
    /// Git left an unmerged index for the reviewer.
    Conflicted,
}

/// Which checkout a Git preview could not use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitReviewSide {
    /// The starting checkpoint of the accepted result.
    Base,
    /// The acknowledged output of the attempt.
    Child,
    /// The independently selected review target.
    Target,
}

/// Why Git could not create the review checkout.
#[derive(Debug, thiserror::Error)]
pub enum GitReviewError {
    /// The accepted Git diff could not be read.
    #[error(transparent)]
    Diff(#[from] GitCheckpointDiffError),
    /// An accepted pair's manifest could not be loaded.
    #[error(transparent)]
    Checkpoint(#[from] CheckpointDiffError),
    /// The target manifest is unavailable.
    #[error(transparent)]
    Store(#[from] StoreError),
    /// The stored Git objects or workspace could not be restored.
    #[error(transparent)]
    Restore(#[from] RestoreError),
    /// A local Git operation failed without producing a reviewable conflict.
    #[error(transparent)]
    Git(#[from] GitError),
    /// The snapshot has no committed Git HEAD.
    #[error("{0:?} requires a committed Git checkout")]
    MissingHead(GitReviewSide),
    /// This preview verifies the original objects addressed by their IDs.
    #[error("{0:?} has Git replacement refs; review its checkpoint diff separately")]
    ReplacementRefs(GitReviewSide),
    /// The staged or working tree has changes outside the committed tree.
    #[error("{0:?} has uncommitted changes; review its checkpoint diff separately")]
    Uncommitted(GitReviewSide),
    /// The result has changes Git cannot apply with its recorded commit.
    #[error("the child has supplemental file changes or permissions outside the Git commit")]
    SupplementalChanges,
    /// The pinned target's Git object format differs from the accepted pair.
    #[error("the target uses a different Git object format")]
    ObjectFormatMismatch,
    /// The accepted child is more than one commit from the base, a merge or unrelated.
    #[error("the child commit must have the pinned base as its sole parent")]
    UnsupportedChildHistory,
    /// The target isn't in the same history at the pinned base.
    #[error("the target commit must descend from the pinned base")]
    UnrelatedTarget,
    /// The scratch location falls inside a captured source workspace.
    #[error("the review scratch parent must be outside the captured workspaces: {0}")]
    InsideWorkspace(PathBuf),
    /// A private scratch path could not be opened or created.
    #[error("prepare review directory {path}: {source}")]
    Directory {
        /// The filesystem path that failed.
        path: PathBuf,
        /// The filesystem error.
        #[source]
        source: io::Error,
    },
}

fn state_and_head(
    manifest: &SnapshotManifest,
    side: GitReviewSide,
) -> Result<(&GitState, GitOid), GitReviewError> {
    let state = manifest
        .git
        .as_ref()
        .ok_or(GitReviewError::MissingHead(side))?;
    let mut ref_names = state
        .refs
        .iter()
        .map(|(name, _)| name)
        .chain(state.symbolic_refs.iter().map(|(name, _)| name));
    if ref_names.any(|name| name.as_str().starts_with("refs/replace/")) {
        return Err(GitReviewError::ReplacementRefs(side));
    }
    let head = head_commit(state).ok_or(GitReviewError::MissingHead(side))?;
    Ok((state, head))
}

fn require_clean(
    git: &Git,
    state: &GitState,
    head: &GitOid,
    side: GitReviewSide,
) -> Result<(), GitReviewError> {
    let tree = |oid: &GitOid| {
        git.run(&[
            "--no-replace-objects",
            "rev-parse",
            "--verify",
            &format!("{oid}^{{tree}}"),
        ])
    };
    let committed = tree(head)?;
    if committed != tree(&state.index_commit)? || committed != tree(&state.worktree_commit)? {
        return Err(GitReviewError::Uncommitted(side));
    }
    Ok(())
}

fn extra_permissions(version: Option<&GitPathVersion>) -> u16 {
    let Some(version) = version else { return 0 };
    let standard = if version.mode == GitTreeMode::Exec {
        0o755
    } else {
        0o644
    };
    version
        .worktree_permissions
        .map_or(0, |mode| mode.bits() ^ standard)
}

fn scratch_path(parent: &Path, sources: [&SnapshotManifest; 3]) -> Result<PathBuf, GitReviewError> {
    let directory_error = |path, source| GitReviewError::Directory { path, source };
    let parent = fs::canonicalize(parent).map_err(|e| directory_error(parent.to_path_buf(), e))?;
    for manifest in sources {
        let path = Path::new(manifest.root.as_str());
        let source = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        if parent.starts_with(&source) {
            return Err(GitReviewError::InsideWorkspace(parent));
        }
    }
    let root = temp_path(&parent).with_extension("git-review");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .map_err(|e| directory_error(root.clone(), e))?;
    Ok(root)
}

fn restore_checkout(
    store: &Store,
    snapshot: SnapshotId,
    target: &Path,
) -> Result<(), RestoreError> {
    restore(
        store,
        &RestoreRequest {
            snapshot,
            target,
            harness_state: None,
            verify: Verify::All,
            durability: Durability::ProcessCrash,
            carry: &|_| false,
            label: None,
        },
    )?;
    Ok(())
}

fn trial_pick(git: &Git, target: &GitOid, child: &GitOid) -> Result<GitReviewStatus, GitError> {
    git.run(&[
        "--no-replace-objects",
        "update-ref",
        "--no-deref",
        "HEAD",
        target.as_str(),
    ])?;
    let args = [
        "--no-replace-objects",
        "-c",
        "rerere.enabled=false",
        "cherry-pick",
        "--no-commit",
        child.as_str(),
    ];
    let output = git.output(&args, &[])?;
    if output.status.success() {
        return Ok(GitReviewStatus::Staged);
    }
    if !git
        .run(&["--no-replace-objects", "ls-files", "--unmerged", "-z"])?
        .is_empty()
    {
        return Ok(GitReviewStatus::Conflicted);
    }
    Git::checked(&args, output).map(|_| GitReviewStatus::Staged)
}

/// Preview a single accepted child commit in a private detached checkout.
/// Only clean checkpoints from the same pinned base are eligible. A separate
/// restore retains the child bytes after a conflict. No network operation,
/// commit, source checkout write or change to the authority journal occurs.
/// The local caller supplies an existing private scratch parent and owns cleanup.
pub fn preview_git_checkpoint_review(
    store: &Store,
    pair: &AcceptedCheckpointPair,
    target_snapshot: SnapshotId,
    scratch_parent: &Path,
) -> Result<GitCheckpointReview, GitReviewError> {
    let (base, child) = verified_manifests(store, pair)?;
    let target = store.manifest(target_snapshot)?;
    let (base_state, base_head) = state_and_head(&base, GitReviewSide::Base)?;
    let (child_state, child_head) = state_and_head(&child, GitReviewSide::Child)?;
    let (target_state, target_commit) = state_and_head(&target, GitReviewSide::Target)?;
    if base_head.is_sha256() != child_head.is_sha256() {
        return Err(GitCheckpointDiffError::ObjectFormatMismatch.into());
    }
    if base_head.is_sha256() != target_commit.is_sha256() {
        return Err(GitReviewError::ObjectFormatMismatch);
    }
    let child_objects = CheckpointRepository::open(store, pair.result(), &child, child_state)?;
    let base_objects = CheckpointRepository::open(store, pair.base(), &base, base_state)?;
    let target_objects = CheckpointRepository::open(store, target_snapshot, &target, target_state)?;
    require_clean(
        child_objects.git(),
        child_state,
        &child_head,
        GitReviewSide::Child,
    )?;
    require_clean(
        base_objects.git(),
        base_state,
        &base_head,
        GitReviewSide::Base,
    )?;
    require_clean(
        target_objects.git(),
        target_state,
        &target_commit,
        GitReviewSide::Target,
    )?;
    let diff = compare_verified_git(
        pair,
        (&base, base_state, &base_objects),
        (&child, child_state, &child_objects),
    )?;
    if !diff.supplemental.is_empty()
        || diff.worktree.iter().any(|change| {
            change.after.is_some()
                && extra_permissions(change.before.as_ref())
                    != extra_permissions(change.after.as_ref())
        })
    {
        return Err(GitReviewError::SupplementalChanges);
    }
    let parents = child_objects.git().run_text(&[
        "--no-replace-objects",
        "rev-list",
        "--parents",
        "-n",
        "1",
        child_head.as_str(),
    ])?;
    if !parents
        .split_whitespace()
        .eq([child_head.as_str(), base_head.as_str()])
    {
        return Err(GitReviewError::UnsupportedChildHistory);
    }
    let ancestry = [
        "--no-replace-objects",
        "merge-base",
        "--is-ancestor",
        base_head.as_str(),
        target_commit.as_str(),
    ];
    let outcome = target_objects.git().output(&ancestry, &[])?;
    if outcome.status.code() == Some(1) {
        return Err(GitReviewError::UnrelatedTarget);
    }
    Git::checked(&ancestry, outcome)?;

    let root = scratch_path(scratch_parent, [&base, &child, &target])?;
    let checkout = root.join("checkout");
    let child_checkout = root.join("child");
    let preview = (|| -> Result<_, GitReviewError> {
        restore_checkout(store, pair.result(), &child_checkout)?;
        restore_checkout(store, target_snapshot, &checkout)?;
        let git = Git::new(&checkout);
        load_checkpoint_objects(store, pair.result(), &child, &git, &root)?;
        let status = trial_pick(&git, &target_commit, &child_head)?;
        let staged_tree = if status == GitReviewStatus::Staged {
            let tree = git.run_text(&["--no-replace-objects", "write-tree"])?;
            Some(GitOid::parse(tree.trim()).map_err(GitError::from)?)
        } else {
            None
        };
        Ok((status, staged_tree))
    })();
    match preview {
        Ok((status, staged_tree)) => Ok(GitCheckpointReview {
            diff,
            target_snapshot,
            target_commit,
            staged_tree,
            root,
            checkout,
            child: child_checkout,
            status,
        }),
        Err(error) => {
            let _ = open_up(&root);
            let _ = fs::remove_dir_all(&root);
            Err(error)
        }
    }
}
