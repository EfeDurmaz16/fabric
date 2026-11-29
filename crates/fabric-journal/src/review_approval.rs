//! The journal's immutable local owner decisions on exact Git previews.

use fabric_core::git::GitOid;
use fabric_core::id::{JobId, ReviewCandidateId, SnapshotId};
use fabric_core::managed::{
    AttemptId, DomainError, Generation, GitReviewCandidate, GrantToken, OperationId, OperationKey,
    ReviewSelection,
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};

use crate::project::get_u64;
use crate::{CommitError, Journal, load_state, sql_u64};

/// The exact candidate the owner chooses to approve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReviewApprovalRequest {
    /// The selected checkpoint and target.
    pub selection: ReviewSelection,
    /// The candidate ID the verified preview returned.
    pub expected: ReviewCandidateId,
}

/// A durable decision to approve one verified clean Git candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointReviewApproval {
    /// Stable ID of the approval.
    pub approval: OperationId,
    /// The exact source, target and tree the approval pins.
    pub candidate: GitReviewCandidate,
    /// Unix milliseconds when the journal committed the approval.
    pub approved_ms: u64,
}

const APPROVAL_COLUMNS: &str = "approval_id, candidate_id, child_job, attempt_id,
    generation, base, result, target, target_commit, staged_tree, approved_ms";

struct ApprovalRow {
    approval: OperationId,
    candidate: ReviewCandidateId,
    job: JobId,
    attempt: AttemptId,
    generation: u64,
    base: SnapshotId,
    result: SnapshotId,
    target: SnapshotId,
    target_commit: String,
    staged_tree: String,
    approved_ms: u64,
}

impl ApprovalRow {
    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            approval: OperationId::from_bytes(row.get(0)?),
            candidate: ReviewCandidateId::from_bytes(row.get(1)?),
            job: JobId::from_bytes(row.get(2)?),
            attempt: AttemptId::from_bytes(row.get(3)?),
            generation: get_u64(row, 4)?,
            base: SnapshotId::from_bytes(row.get(5)?),
            result: SnapshotId::from_bytes(row.get(6)?),
            target: SnapshotId::from_bytes(row.get(7)?),
            target_commit: row.get(8)?,
            staged_tree: row.get(9)?,
            approved_ms: get_u64(row, 10)?,
        })
    }

    fn verify(self) -> Result<CheckpointReviewApproval, CommitError> {
        let corrupt = || CommitError::Corrupt {
            job: Some(self.job),
            reason: format!("invalid checkpoint review approval {}", self.approval),
        };
        let candidate = GitReviewCandidate {
            selection: ReviewSelection {
                token: GrantToken {
                    job: self.job,
                    attempt: self.attempt,
                    generation: Generation::new(self.generation).ok_or_else(corrupt)?,
                },
                base: self.base,
                result: self.result,
                target: self.target,
            },
            target_commit: GitOid::parse(&self.target_commit).map_err(|_| corrupt())?,
            staged_tree: GitOid::parse(&self.staged_tree).map_err(|_| corrupt())?,
        };
        if candidate.id() != self.candidate
            || candidate.target_commit.is_sha256() != candidate.staged_tree.is_sha256()
        {
            return Err(corrupt());
        }
        Ok(CheckpointReviewApproval {
            approval: self.approval,
            candidate,
            approved_ms: self.approved_ms,
        })
    }
}

fn conflict(key: &OperationKey) -> CommitError {
    DomainError::OperationConflict { key: key.clone() }.into()
}

fn read(conn: &Connection, key: &OperationKey) -> Result<Option<ApprovalRow>, CommitError> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {APPROVAL_COLUMNS} FROM checkpoint_review_approvals WHERE op_key = ?1"
            ),
            [key.as_str()],
            ApprovalRow::read,
        )
        .optional()?)
}

pub(crate) fn refuse_approval_key(
    conn: &Connection,
    key: &OperationKey,
) -> Result<(), CommitError> {
    let used = conn
        .query_row(
            "SELECT 1 FROM checkpoint_review_approvals WHERE op_key = ?1",
            [key.as_str()],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if used {
        return Err(conflict(key));
    }
    Ok(())
}

fn replay(
    conn: &Connection,
    key: &OperationKey,
    request: ReviewApprovalRequest,
) -> Result<Option<CheckpointReviewApproval>, CommitError> {
    if let Some(row) = read(conn, key)? {
        let approval = row.verify()?;
        if approval.candidate.selection != request.selection
            || approval.candidate.id() != request.expected
        {
            return Err(conflict(key));
        }
        return Ok(Some(approval));
    }
    let used = conn
        .query_row(
            "SELECT 1 FROM operations WHERE op_key = ?1
         UNION SELECT 1 FROM request_keys WHERE op_key = ?1
         UNION SELECT 1 FROM provider_operations WHERE op_key = ?1
         UNION SELECT 1 FROM checkpoint_consumer_plans WHERE op_key = ?1
         UNION SELECT 1 FROM checkpoint_review_approvals WHERE candidate_id = ?2",
            params![key.as_str(), request.expected.to_bytes()],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if used {
        return Err(conflict(key));
    }
    Ok(None)
}

pub(crate) fn verify_approvals(journal: &Journal) -> Result<(), CommitError> {
    let mut stmt = journal.conn.prepare(&format!(
        "SELECT {APPROVAL_COLUMNS} FROM checkpoint_review_approvals"
    ))?;
    for row in stmt.query_map([], ApprovalRow::read)? {
        let approval = row?.verify()?;
        let selection = approval.candidate.selection;
        let state = load_state(&journal.conn, selection.token.job)?;
        if !state.is_some_and(|state| {
            state
                .accepted_checkpoint_pair(selection.token, selection.base, selection.result)
                .is_ok()
        }) {
            return Err(CommitError::Corrupt {
                job: Some(selection.token.job),
                reason: format!(
                    "review approval {} has no matching acknowledged grant",
                    approval.approval
                ),
            });
        }
    }
    Ok(())
}

impl Journal {
    /// Look up a replay before the caller needs to access the object store.
    pub fn replay_checkpoint_review_approval(
        &self,
        key: &OperationKey,
        request: ReviewApprovalRequest,
    ) -> Result<Option<CheckpointReviewApproval>, CommitError> {
        replay(&self.conn, key, request)
    }

    /// Approve a candidate the local authority rebuilt from the verified
    /// object store. The caller provides the daemon-derived candidate.
    /// Selection validity and exactly-once replay are checked in one write.
    pub fn approve_checkpoint_review(
        &mut self,
        key: &OperationKey,
        request: ReviewApprovalRequest,
        candidate: GitReviewCandidate,
        approval: OperationId,
        approved_ms: u64,
    ) -> Result<(CheckpointReviewApproval, bool), CommitError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(stored) = replay(&tx, key, request)? {
            return Ok((stored, true));
        }
        if candidate.selection != request.selection
            || candidate.id() != request.expected
            || candidate.target_commit.is_sha256() != candidate.staged_tree.is_sha256()
        {
            return Err(CommitError::ReviewCandidateMismatch);
        }
        let selected = candidate.selection;
        validate_current(&tx, selected)?;
        tx.execute(
            "INSERT INTO checkpoint_review_approvals (op_key, approval_id, candidate_id,
                child_job, attempt_id, generation, base, result, target, target_commit,
                staged_tree, approved_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                key.as_str(),
                approval.to_bytes(),
                request.expected.to_bytes(),
                selected.token.job.to_bytes(),
                selected.token.attempt.to_bytes(),
                sql_u64(selected.token.generation.get())?,
                selected.base.to_bytes(),
                selected.result.to_bytes(),
                selected.target.to_bytes(),
                candidate.target_commit.as_str(),
                candidate.staged_tree.as_str(),
                sql_u64(approved_ms)?,
            ],
        )?;
        tx.commit()?;
        Ok((
            CheckpointReviewApproval {
                approval,
                candidate,
                approved_ms,
            },
            false,
        ))
    }
}

fn validate_current(conn: &Connection, selection: ReviewSelection) -> Result<(), CommitError> {
    // The owner preview branch supplies the shared transaction-safe validator.
    let token = selection.token;
    let refuse = |reason| CommitError::ReviewInput {
        job: token.job,
        reason,
    };
    let state = load_state(conn, token.job)?.ok_or_else(|| refuse("unknown child"))?;
    if state.job.generation != token.generation
        || !state.attempt(token.attempt).is_some_and(|attempt| {
            attempt.task == state.job.primary
                && attempt.status == fabric_core::managed::AttemptStatus::Succeeded
        })
    {
        return Err(refuse(
            "the selection is not the current successful primary attempt",
        ));
    }
    state
        .accepted_checkpoint_pair(token, selection.base, selection.result)
        .map_err(|_| refuse("the promised base and acknowledged result do not match the grant"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use fabric_core::harness::HarnessKind;
    use fabric_core::managed::{Command, Intent, JobPolicy, ResourceRef, RestartPolicy};

    use crate::CheckpointConsumerPlan;
    use crate::checkpoint_consumer::tests::result;
    use crate::tests::{Fixture, NODE, accepted, create, envelope};

    use super::*;

    fn candidate(f: &mut Fixture) -> GitReviewCandidate {
        let plan = CheckpointConsumerPlan {
            children: [JobId::from_bytes([1; 16]), JobId::from_bytes([2; 16])],
            base: SnapshotId::of(b"shared base"),
            intent: Intent {
                goal: "produce result".into(),
                harness: HarnessKind::Codex,
                acceptance: Vec::new(),
            },
            policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
        };
        let input = result(f, 1, &plan);
        GitReviewCandidate {
            selection: ReviewSelection {
                token: input.token,
                base: plan.base,
                result: input.result,
                target: SnapshotId::of(b"chosen target"),
            },
            target_commit: GitOid::parse(&"a".repeat(40)).unwrap(),
            staged_tree: GitOid::parse(&"b".repeat(40)).unwrap(),
        }
    }

    fn request(candidate: &GitReviewCandidate) -> ReviewApprovalRequest {
        ReviewApprovalRequest {
            selection: candidate.selection,
            expected: candidate.id(),
        }
    }

    #[test]
    fn approval_is_atomic_and_replays_after_the_grant_changes() {
        let mut f = Fixture::new();
        let key = OperationKey::parse("approve").unwrap();
        let reviewed = candidate(&mut f);
        let approved_request = request(&reviewed);
        let id = f.ids().operation;
        let mut changed = reviewed.clone();
        changed.selection.target = SnapshotId::of(b"changed target");
        assert!(matches!(
            f.journal
                .approve_checkpoint_review(&key, approved_request, changed.clone(), id, 2_000),
            Err(CommitError::ReviewCandidateMismatch)
        ));
        f.journal
            .conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail_approval BEFORE INSERT ON checkpoint_review_approvals
                BEGIN SELECT RAISE(ABORT, 'fixture refused its approval insert'); END;",
            )
            .unwrap();
        assert!(matches!(
            f.journal.approve_checkpoint_review(
                &key,
                approved_request,
                reviewed.clone(),
                id,
                2_000
            ),
            Err(CommitError::Sqlite(_))
        ));
        f.reopen();
        assert!(
            f.journal
                .replay_checkpoint_review_approval(&key, approved_request)
                .unwrap()
                .is_none()
        );
        let (approval, replayed) = f
            .journal
            .approve_checkpoint_review(&key, approved_request, reviewed.clone(), id, 2_000)
            .unwrap();
        assert!(!replayed);
        assert_eq!(approval.candidate, reviewed);
        assert_eq!(approval.approval, id);
        let retry = f.ids();
        assert!(matches!(
            f.journal
                .submit(&envelope("approve", None, create()), retry),
            Err(CommitError::Domain(DomainError::OperationConflict { .. }))
        ));

        let job = reviewed.selection.token.job;
        let task = f.journal.job(job).unwrap().unwrap().job.primary;
        accepted(&f.submit(
            "replacement",
            Some(job),
            Command::StartAttempt {
                task,
                resource: ResourceRef::Node { node: NODE },
                initial_checkpoint: None,
            },
        ));
        f.reopen();
        f.journal.verify().unwrap();
        assert_eq!(
            f.journal
                .replay_checkpoint_review_approval(&key, approved_request)
                .unwrap(),
            Some(approval.clone())
        );
        assert!(matches!(
            f.journal
                .replay_checkpoint_review_approval(&key, request(&changed)),
            Err(CommitError::Domain(DomainError::OperationConflict { .. }))
        ));
        let next = OperationKey::parse("another-target").unwrap();
        assert!(matches!(
            f.journal.approve_checkpoint_review(
                &next,
                request(&changed),
                changed,
                retry.operation,
                3_000
            ),
            Err(CommitError::ReviewInput { .. })
        ));
        assert_eq!(
            f.journal
                .approve_checkpoint_review(&key, approved_request, reviewed, retry.operation, 3_000)
                .unwrap(),
            (approval, true)
        );
    }
}
