//! Git-side comparison of the committed tree, index and worktree in two checkpoints.

use std::collections::BTreeMap;

use fabric_core::git::GitOid;
use fabric_core::managed::AcceptedCheckpointPair;
use fabric_core::path::RelPath;
use fabric_core::snapshot::{GitHead, GitState, Mode, SnapshotManifest};

use super::{CheckpointDiffError, PathChange, compare_workspace_entries, verified_manifests};
use crate::restore::{CheckpointRepository, RestoreError, TreeItem, file_modes};
use crate::store::Store;

pub use crate::restore::TreeMode as GitTreeMode;

/// Before and after for one path in a captured Git tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPathChange {
    /// The path relative to the repository root.
    pub path: RelPath,
    /// The base version, absent when added.
    pub before: Option<GitPathVersion>,
    /// The result version, absent when removed.
    pub after: Option<GitPathVersion>,
}

/// An object and its permissions in one captured Git tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitPathVersion {
    /// The tree's blob or gitlink object id.
    pub oid: GitOid,
    /// The entry type and mode from the Git tree.
    pub mode: GitTreeMode,
    /// Full filesystem permissions for a regular file in the worktree.
    pub worktree_permissions: Option<Mode>,
}

/// Captured Git changes between two checkpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitCheckpointDiff {
    /// The authority-validated checkpoint provenance.
    pub pair: AcceptedCheckpointPair,
    /// The checkout's commit at the base, absent if its branch was unborn.
    pub base_head: Option<GitOid>,
    /// The checkout's commit at the result, absent if its branch was unborn.
    pub result_head: Option<GitOid>,
    /// Base HEAD tree to result HEAD tree.
    pub committed: Vec<GitPathChange>,
    /// Base index tree to result index tree.
    pub index: Vec<GitPathChange>,
    /// Base worktree to result worktree, including untracked work carried by Git.
    pub worktree: Vec<GitPathChange>,
    /// Changes carried through Fabric's manifest entries outside the Git tree.
    pub supplemental: Vec<PathChange>,
}

/// Why Git checkpoints could not be compared.
#[derive(Debug, thiserror::Error)]
pub enum GitCheckpointDiffError {
    /// A bound manifest could not be loaded.
    #[error(transparent)]
    Checkpoint(#[from] CheckpointDiffError),
    /// A stored Git tree could not be read.
    #[error(transparent)]
    Tree(#[from] RestoreError),
    /// Plain and mixed workspaces cannot be compared as Git trees.
    #[error("both checkpoints must contain Git state")]
    MissingGitState,
    /// Git object ids cannot be compared across SHA-1 and SHA-256 repositories.
    #[error("the checkpoints use different Git object formats")]
    ObjectFormatMismatch,
}

/// Compare the committed, index and worktree contents captured by Git.
/// Loads the verified bundle chains into private temporary object databases
/// without checking out either workspace or using network Git operations.
pub fn git_checkpoint_diff(
    store: &Store,
    pair: &AcceptedCheckpointPair,
) -> Result<GitCheckpointDiff, GitCheckpointDiffError> {
    let (base, result) = verified_manifests(store, pair)?;
    let (Some(base_git), Some(result_git)) = (&base.git, &result.git) else {
        return Err(GitCheckpointDiffError::MissingGitState);
    };
    if base_git.index_commit.is_sha256() != result_git.index_commit.is_sha256() {
        return Err(GitCheckpointDiffError::ObjectFormatMismatch);
    }

    let base_objects = CheckpointRepository::open(store, pair.base(), &base, base_git)?;
    let result_objects = CheckpointRepository::open(store, pair.result(), &result, result_git)?;
    compare_verified_git(
        pair,
        (&base, base_git, &base_objects),
        (&result, result_git, &result_objects),
    )
}

pub(crate) fn compare_verified_git(
    pair: &AcceptedCheckpointPair,
    (base, base_git, base_objects): (&SnapshotManifest, &GitState, &CheckpointRepository),
    (result, result_git, result_objects): (&SnapshotManifest, &GitState, &CheckpointRepository),
) -> Result<GitCheckpointDiff, GitCheckpointDiffError> {
    let base_trees = Trees::read(base_objects, base_git)?;
    let result_trees = Trees::read(result_objects, result_git)?;
    Ok(GitCheckpointDiff {
        pair: *pair,
        base_head: base_trees.head,
        result_head: result_trees.head,
        committed: compare(base_trees.committed, result_trees.committed),
        index: compare(base_trees.index, result_trees.index),
        worktree: compare(base_trees.worktree, result_trees.worktree),
        supplemental: compare_workspace_entries(base, result),
    })
}

type Versions = BTreeMap<RelPath, GitPathVersion>;

struct Trees {
    head: Option<GitOid>,
    committed: Versions,
    index: Versions,
    worktree: Versions,
}

impl Trees {
    fn read(repo: &CheckpointRepository, state: &GitState) -> Result<Self, RestoreError> {
        let head = head_commit(state);
        let committed = match &head {
            Some(oid) => versions(&repo.tree(oid)?, None)?,
            None => Versions::new(),
        };
        let index = versions(&repo.tree(&state.index_commit)?, None)?;
        let worktree = versions(
            &repo.tree(&state.worktree_commit)?,
            Some(&state.worktree_modes),
        )?;
        Ok(Self {
            head,
            committed,
            index,
            worktree,
        })
    }
}

pub(crate) fn head_commit(state: &GitState) -> Option<GitOid> {
    match &state.head {
        GitHead::Detached(oid) => Some(oid.clone()),
        GitHead::Branch(branch) => {
            let branch_ref = format!("refs/heads/{}", branch.as_str());
            let resolved = state
                .symbolic_refs
                .iter()
                .find(|(name, _)| name.as_str() == branch_ref)
                .map_or(branch_ref.as_str(), |(_, target)| target.as_str());
            state
                .refs
                .iter()
                .find(|(name, _)| name.as_str() == resolved)
                .map(|(_, oid)| oid.clone())
        }
    }
}

fn versions(
    items: &[TreeItem],
    captured_modes: Option<&[(RelPath, Mode)]>,
) -> Result<Versions, RestoreError> {
    let modes = captured_modes
        .map(|recorded| file_modes(items, recorded))
        .transpose()?;
    Ok(items
        .iter()
        .map(|item| {
            (
                item.rel.clone(),
                GitPathVersion {
                    oid: item.oid.clone(),
                    mode: item.mode,
                    worktree_permissions: modes
                        .as_ref()
                        .and_then(|mode| mode.get(&item.rel).copied()),
                },
            )
        })
        .collect())
}

fn compare(base: Versions, mut result: Versions) -> Vec<GitPathChange> {
    let mut changes = Vec::new();
    for (path, before) in base {
        let after = result.remove(&path);
        if after.as_ref() != Some(&before) {
            changes.push(GitPathChange {
                path,
                before: Some(before),
                after,
            });
        }
    }
    changes.extend(result.into_iter().map(|(path, after)| GitPathChange {
        path,
        before: None,
        after: Some(after),
    }));
    changes.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    changes
}
