//! Binds an acknowledged checkpoint to the starting snapshot of its attempt.

use super::{Attempt, CommitId, GitUri, GrantToken, ManagedState, SourceBinding};
use crate::id::SnapshotId;

/// A starting snapshot and an authority-acknowledged output of the same attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AcceptedCheckpointPair {
    token: GrantToken,
    base: SnapshotId,
    result: SnapshotId,
}

impl AcceptedCheckpointPair {
    /// The grant that produced the result.
    #[must_use]
    pub const fn token(&self) -> GrantToken {
        self.token
    }

    /// The snapshot pinned when the attempt was granted.
    #[must_use]
    pub const fn base(&self) -> SnapshotId {
        self.base
    }

    /// The snapshot acknowledged by the authority.
    #[must_use]
    pub const fn result(&self) -> SnapshotId {
        self.result
    }
}

/// Why the authority's state cannot establish a checkpoint pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CheckpointPairError {
    /// The grant claims another job.
    #[error("the grant names a different job")]
    WrongJob,
    /// The job has no attempt under the supplied id and generation.
    #[error("the attempt and generation do not match a grant for this job")]
    WrongAttempt,
    /// The grant did not start at the requested checkpoint.
    #[error("the base is not the starting checkpoint of this attempt")]
    WrongBase,
    /// The result is either unacknowledged or from another attempt.
    #[error("the result is not acknowledged for this attempt")]
    UnacknowledgedResult,
}

impl ManagedState {
    /// Bind a result to its base using state read from the authority's journal.
    /// A past acknowledgement remains readable after the attempt ends. This
    /// method does not admit writes for that attempt.
    pub fn accepted_checkpoint_pair(
        &self,
        token: GrantToken,
        base: SnapshotId,
        result: SnapshotId,
    ) -> Result<AcceptedCheckpointPair, CheckpointPairError> {
        let attempt = self.checkpoint_grant(token)?;
        if attempt.initial_checkpoint != Some(base) {
            return Err(CheckpointPairError::WrongBase);
        }
        self.checkpoint_acknowledged(token, result)?;

        Ok(AcceptedCheckpointPair {
            token,
            base,
            result,
        })
    }

    /// Bind an accepted output to the Git source pinned by the journal.
    /// Attempts that resumed a snapshot use `accepted_checkpoint_pair`.
    pub fn accepted_git_checkpoint(
        &self,
        token: GrantToken,
        result: SnapshotId,
    ) -> Result<AcceptedGitCheckpoint, GitCheckpointProofError> {
        let attempt = self.checkpoint_grant(token)?;
        let SourceBinding::Git { uri, commit } = &self.job.source else {
            return Err(GitCheckpointProofError::NotGitSource);
        };
        if attempt.initial_checkpoint.is_some() {
            return Err(GitCheckpointProofError::ResumedSnapshot);
        }
        self.checkpoint_acknowledged(token, result)?;

        Ok(AcceptedGitCheckpoint {
            token,
            uri: uri.clone(),
            commit: commit.clone(),
            result,
        })
    }

    fn checkpoint_grant(&self, token: GrantToken) -> Result<&Attempt, CheckpointPairError> {
        if token.job != self.job.id {
            return Err(CheckpointPairError::WrongJob);
        }
        self.attempt(token.attempt)
            .filter(|attempt| attempt.generation == token.generation)
            .ok_or(CheckpointPairError::WrongAttempt)
    }

    fn checkpoint_acknowledged(
        &self,
        token: GrantToken,
        result: SnapshotId,
    ) -> Result<(), CheckpointPairError> {
        self.checkpoint(result)
            .and_then(|checkpoint| checkpoint.ack.as_ref())
            .filter(|ack| ack.attempt == token.attempt && ack.generation == token.generation)
            .ok_or(CheckpointPairError::UnacknowledgedResult)?;
        Ok(())
    }
}

/// An acknowledged output of an attempt that started from a pinned Git source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcceptedGitCheckpoint {
    token: GrantToken,
    uri: GitUri,
    commit: CommitId,
    result: SnapshotId,
}

impl AcceptedGitCheckpoint {
    /// The grant that produced the result.
    #[must_use]
    pub const fn token(&self) -> GrantToken {
        self.token
    }

    /// The source repository from the authority's job.
    #[must_use]
    pub const fn uri(&self) -> &GitUri {
        &self.uri
    }

    /// The exact starting commit from the authority's job.
    #[must_use]
    pub const fn commit(&self) -> &CommitId {
        &self.commit
    }

    /// The attempt's acknowledged output snapshot.
    #[must_use]
    pub const fn result(&self) -> SnapshotId {
        self.result
    }
}

/// Why the journal does not establish that an output started from a Git source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GitCheckpointProofError {
    /// The grant or acknowledgement was not established.
    #[error(transparent)]
    Checkpoint(#[from] CheckpointPairError),
    /// The job has no pinned Git source.
    #[error("the job has no pinned Git source")]
    NotGitSource,
    /// The attempt started from a checkpoint.
    #[error("the attempt started from a snapshot checkpoint")]
    ResumedSnapshot,
}
