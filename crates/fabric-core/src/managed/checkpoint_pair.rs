//! Binds an acknowledged checkpoint to the starting snapshot of its attempt.

use super::{GrantToken, ManagedState};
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
        if token.job != self.job.id {
            return Err(CheckpointPairError::WrongJob);
        }
        let attempt = self
            .attempt(token.attempt)
            .filter(|attempt| attempt.generation == token.generation)
            .ok_or(CheckpointPairError::WrongAttempt)?;
        if attempt.initial_checkpoint != Some(base) {
            return Err(CheckpointPairError::WrongBase);
        }
        self.checkpoint(result)
            .and_then(|checkpoint| checkpoint.ack.as_ref())
            .filter(|ack| ack.attempt == token.attempt && ack.generation == token.generation)
            .ok_or(CheckpointPairError::UnacknowledgedResult)?;

        Ok(AcceptedCheckpointPair {
            token,
            base,
            result,
        })
    }
}
