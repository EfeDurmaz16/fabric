//! Git-side comparison of the committed tree, index and worktree in two checkpoints.

use std::collections::BTreeMap;

use fabric_core::git::GitOid;
use fabric_core::managed::{AcceptedCheckpointPair, AcceptedGitCheckpoint, CommitId};
use fabric_core::path::RelPath;
use fabric_core::snapshot::{GitHead, GitState, Mode, SnapshotManifest};

use super::{
    CheckpointDiffError, PathChange, compare_entries, compare_workspace_entries,
    verified_manifests, verified_result, workspace_entries,
};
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

/// Changes from a clean pinned Git source to an accepted checkpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitSourceCheckpointDiff {
    /// The authority-validated source and result.
    pub proof: AcceptedGitCheckpoint,
    /// The checkout's result commit, absent if its branch is unborn.
    pub result_head: Option<GitOid>,
    /// The pinned commit tree to the result HEAD tree.
    pub committed: Vec<GitPathChange>,
    /// The pinned commit tree to the result index.
    pub index: Vec<GitPathChange>,
    /// The pinned commit tree to the result worktree, including carried untracked files.
    pub worktree: Vec<GitPathChange>,
    /// Captured Fabric paths outside the Git tree, against an empty baseline.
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
    /// The comparison requires Git state in each checkpoint it reads.
    #[error("a checkpoint is missing required Git state")]
    MissingGitState,
    /// Git object ids cannot be compared across SHA-1 and SHA-256 repositories.
    #[error("the checkpoints use different Git object formats")]
    ObjectFormatMismatch,
    /// The pinned source commit is missing or unreadable in the stored result chain.
    #[error("the stored result cannot provide the pinned source commit {commit}: {source}")]
    SourceBaseUnavailable {
        /// The exact pinned source commit.
        commit: CommitId,
        /// Why the captured repository could not read it as a commit.
        #[source]
        source: RestoreError,
    },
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
    let base_trees = Trees::read(base_objects, base_git, Some(&base_git.worktree_modes))?;
    let result_trees = Trees::read(result_objects, result_git, Some(&result_git.worktree_modes))?;
    Ok(GitCheckpointDiff {
        pair: *pair,
        base_head: base_trees.head,
        result_head: result_trees.head,
        committed: compare(&base_trees.committed, result_trees.committed),
        index: compare(&base_trees.index, result_trees.index),
        worktree: compare(&base_trees.worktree, result_trees.worktree),
        supplemental: compare_workspace_entries(base, result),
    })
}

/// Compare the pinned clean Git commit with the captured result. The base
/// commit must be available in the result's stored bundle chain. No remote
/// is contacted, and the clean baseline has no captured filesystem modes.
pub fn git_source_checkpoint_diff(
    store: &Store,
    proof: &AcceptedGitCheckpoint,
) -> Result<GitSourceCheckpointDiff, GitCheckpointDiffError> {
    let result = verified_result(store, proof.result(), proof.token().job)?;
    let git = result
        .git
        .as_ref()
        .ok_or(GitCheckpointDiffError::MissingGitState)?;
    let commit =
        GitOid::parse(proof.commit().as_str()).map_err(|error| RestoreError::BadTreeOutput {
            text: error.to_string(),
        })?;
    if commit.is_sha256() != git.index_commit.is_sha256() {
        return Err(GitCheckpointDiffError::ObjectFormatMismatch);
    }

    let repo = CheckpointRepository::open(store, proof.result(), &result, git)?;
    let head = head_commit(git);
    let [committed, index, worktree] = checkpoint_commits(git, head.as_ref());
    let [base, committed, index, worktree] = repo
        .checkpoint_trees([&commit, committed, index, worktree])
        .map_err(|(slot, source)| {
            if slot == 0 {
                GitCheckpointDiffError::SourceBaseUnavailable {
                    commit: proof.commit().clone(),
                    source,
                }
            } else {
                GitCheckpointDiffError::Tree(source)
            }
        })?;
    let base = versions(&base, None)?;
    let trees = Trees::from_items(head, &committed, &index, &worktree, None)?;
    Ok(GitSourceCheckpointDiff {
        proof: proof.clone(),
        result_head: trees.head,
        committed: compare(&base, trees.committed),
        index: compare(&base, trees.index),
        worktree: compare(&base, trees.worktree),
        supplemental: compare_entries(std::iter::empty(), workspace_entries(&result)),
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
    fn read(
        repo: &CheckpointRepository,
        state: &GitState,
        captured_modes: Option<&[(RelPath, Mode)]>,
    ) -> Result<Self, RestoreError> {
        let head = head_commit(state);
        let [committed, index, worktree] = repo
            .checkpoint_trees(checkpoint_commits(state, head.as_ref()))
            .map_err(|(_, error)| error)?;
        Self::from_items(head, &committed, &index, &worktree, captured_modes)
    }

    fn from_items(
        head: Option<GitOid>,
        committed: &[TreeItem],
        index: &[TreeItem],
        worktree: &[TreeItem],
        captured_modes: Option<&[(RelPath, Mode)]>,
    ) -> Result<Self, RestoreError> {
        let committed = if head.is_some() {
            versions(committed, None)?
        } else {
            Versions::new()
        };
        let index = versions(index, None)?;
        let worktree = versions(worktree, captured_modes)?;
        Ok(Self {
            head,
            committed,
            index,
            worktree,
        })
    }
}

// An unborn branch has no committed files. Reuse the index slot in the batch.
fn checkpoint_commits<'a>(state: &'a GitState, head: Option<&'a GitOid>) -> [&'a GitOid; 3] {
    [
        head.unwrap_or(&state.index_commit),
        &state.index_commit,
        &state.worktree_commit,
    ]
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

fn compare(base: &Versions, mut result: Versions) -> Vec<GitPathChange> {
    let mut changes = Vec::new();
    for (path, before) in base {
        let after = result.remove(path);
        if after.as_ref() != Some(before) {
            changes.push(GitPathChange {
                path: path.clone(),
                before: Some(before.clone()),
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
