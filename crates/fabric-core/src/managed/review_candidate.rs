//! Stable identity of an exact clean Git checkpoint review.

use crate::git::GitOid;
use crate::id::{ReviewCandidateId, SnapshotId};

use super::GrantToken;

/// The exact authority result and immutable target selected for review.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewSelection {
    /// The child's exact grant.
    pub token: GrantToken,
    /// The checkpoint the grant started from.
    pub base: SnapshotId,
    /// The acknowledged output of this grant.
    pub result: SnapshotId,
    /// The independently selected, immutable review target.
    pub target: SnapshotId,
}

/// A clean staged Git tree derived by previewing the selected result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitReviewCandidate {
    /// The exact selection from which the preview was derived.
    pub selection: ReviewSelection,
    /// The commit from the selected target snapshot.
    pub target_commit: GitOid,
    /// The Git tree written from the clean staged index.
    pub staged_tree: GitOid,
}

impl GitReviewCandidate {
    /// V1 identity. The exact tree and target are bound independently of
    /// directory paths, clocks and the identity of the reviewing process.
    #[must_use]
    pub fn id(&self) -> ReviewCandidateId {
        let selection = &self.selection;
        let token = selection.token;
        let mut hash = blake3::Hasher::new();
        hash.update(b"fabric.checkpoint-git-review.v1\0");
        hash.update(&token.job.to_bytes());
        hash.update(&token.attempt.to_bytes());
        hash.update(&token.generation.get().to_be_bytes());
        hash.update(&selection.base.to_bytes());
        hash.update(&selection.result.to_bytes());
        hash.update(&selection.target.to_bytes());
        // Git object IDs consist of hex, so NUL separates their variable widths.
        hash.update(self.target_commit.as_str().as_bytes());
        hash.update(b"\0");
        hash.update(self.staged_tree.as_str().as_bytes());
        ReviewCandidateId::from_bytes(*hash.finalize().as_bytes())
    }
}
