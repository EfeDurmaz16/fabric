//! Durable admission for the opt-in Capsule model gateway.
use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId};
use fabric_core::managed::{
    Attempt, AttemptId, AttemptStatus, ManagedState, Observation, OperationId, OutcomePolicy,
    RecoveryPolicy, ResourceRef, Transition, apply_observation, recovery_decision,
};
use rusqlite::{Connection, TransactionBehavior, params};

use crate::project::{load_state, sql_u64, write_transition};
use crate::{Blocker, CommitError, Journal, provider};

impl Journal {
    /// Binds a model gateway digest to one exact attempt without permitting rotation.
    pub fn register_model_gate(
        &mut self,
        job: JobId,
        attempt: AttemptId,
        operation: OperationId,
        node: NodeId,
        digest: [u8; 32],
    ) -> Result<bool, CommitError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(state) = load_state(&tx, job)? else {
            return Ok(false);
        };
        let Some(active) = exact_grant(&state, attempt, operation, node) else {
            return Ok(false);
        };
        if !matches!(
            active.status,
            AttemptStatus::Granted | AttemptStatus::Running
        ) || *state.task_harness(active.task) != HarnessKind::Codex
        {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO runner_model_gates (attempt_id, digest) VALUES (?1, ?2)
             ON CONFLICT DO NOTHING",
            params![attempt.to_bytes(), digest],
        )?;
        let registered = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM runner_model_gates
             WHERE attempt_id = ?1 AND digest = ?2 AND fenced_ms IS NULL)",
            params![attempt.to_bytes(), digest],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(registered)
    }

    /// Reserves an upstream send before it can happen. Replays never grant another send.
    pub fn admit_model_request(
        &mut self,
        digest: [u8; 32],
        request_id: [u8; 16],
    ) -> Result<bool, CommitError> {
        let inserted = self.conn.execute(
            "INSERT INTO runner_model_requests (attempt_id, request_id)
             SELECT a.attempt_id, ?2
             FROM runner_model_gates g JOIN attempts a USING (attempt_id) JOIN jobs j USING (job_id)
             WHERE g.digest = ?1 AND g.fenced_ms IS NULL
               AND a.generation = j.generation AND a.status IN ('granted', 'running')
             ON CONFLICT DO NOTHING",
            params![digest, request_id],
        )?;
        Ok(inserted == 1)
    }

    /// Records completion only on trusted upstream confirmation.
    pub fn complete_model_request(
        &mut self,
        digest: [u8; 32],
        request_id: [u8; 16],
    ) -> Result<bool, CommitError> {
        let changed = self.conn.execute(
            "UPDATE runner_model_requests SET settled = 1 WHERE request_id = ?2
             AND attempt_id = (SELECT attempt_id FROM runner_model_gates WHERE digest = ?1)",
            params![digest, request_id],
        )?;
        Ok(changed == 1)
    }

    /// Closes model admission and fences direct runner writes atomically.
    /// Pending requests and missing checkpoints leave the existing policy intact.
    /// The old VM remains charged until its provider release is verified.
    pub fn record_idle_model_fence(
        &mut self,
        job: JobId,
        attempt: AttemptId,
        operation: OperationId,
        node: NodeId,
        at_ms: u64,
    ) -> Result<Option<Transition>, CommitError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(state) = load_state(&tx, job)? else {
            return Ok(None);
        };
        let Some(active) = exact_grant(&state, attempt, operation, node) else {
            return Ok(None);
        };
        let Some(task) = state.task(active.task) else {
            return Ok(None);
        };
        if state.job.policy.recovery != RecoveryPolicy::RestartFromAcknowledged
            || OutcomePolicy::of_task(task) != OutcomePolicy::Checkpoint
        {
            return Ok(None);
        }
        let blockers: Vec<_> = provider::blockers(&tx, job)?
            .iter()
            .map(Blocker::operation)
            .collect();
        if recovery_decision(&state, attempt, OutcomePolicy::Checkpoint, &blockers).is_err() {
            return Ok(None);
        }
        let changed = tx.execute(
            "UPDATE runner_model_gates SET fenced_ms = COALESCE(fenced_ms, ?2)
             WHERE attempt_id = ?1 AND NOT EXISTS (
               SELECT 1 FROM runner_model_requests WHERE attempt_id = ?1 AND settled = 0
             )",
            params![attempt.to_bytes(), sql_u64(at_ms)?],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let transition = apply_observation(
            &state,
            &Observation::ResourceUnavailable {
                attempt,
                generation: active.generation,
                last_heartbeat_ms: None,
                at_ms,
            },
        )?;
        if !transition.events.is_empty() {
            write_transition(&tx, Some(state), &transition, None, at_ms)?;
        }
        tx.commit()?;
        Ok(Some(transition))
    }

    /// Whether the journal fenced both runner writes and model admission.
    pub fn runner_model_fenced(&self, attempt: AttemptId) -> Result<bool, CommitError> {
        model_fenced(&self.conn, attempt)
    }
}

pub(super) fn model_fenced(conn: &Connection, attempt: AttemptId) -> Result<bool, CommitError> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM runner_model_gates
         WHERE attempt_id = ?1 AND fenced_ms IS NOT NULL)",
        [attempt.to_bytes()],
        |row| row.get(0),
    )?)
}

fn exact_grant(
    state: &ManagedState,
    attempt: AttemptId,
    operation: OperationId,
    node: NodeId,
) -> Option<&Attempt> {
    state.live_attempt().filter(|active| {
        active.id == attempt
            && active.granted_by == operation
            && active.resource == (ResourceRef::Node { node })
            && active.generation == state.job.generation
    })
}
