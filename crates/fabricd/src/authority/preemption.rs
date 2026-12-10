//! Owner-directed yield of a single runner slot. A normal Continue
//! preserves the existing cut, recovery and fencing rules. Its reserved
//! key identifies the pending create across an authority restart.

use std::collections::HashSet;
use std::sync::Arc;

use fabric_client::api::{ManagedOperation, PlacementPlan, Reason};
use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId};
use fabric_core::managed::{
    AllowedFidelity, AttemptId, AttemptStatus, Command, CommandKind, Envelope, JobState,
    ManagedState, OperationKey, OperationProgress, OperationStatus, ResourceRef, SourceBinding,
};

use super::{Authority, AuthorityError, Journal, PendingEffect, RunnerLimits, request_digest};
use crate::error::NodeError;
use crate::node::Node;

pub(crate) const PREFIX: &str = "preempt-v1:";

fn refuse(message: &str) -> NodeError {
    NodeError::Managed {
        reason: Box::new(Reason::BadRequest),
        message: message.into(),
    }
}

fn queued(state: &ManagedState) -> bool {
    state.job.state == JobState::Active
        && state.attempts.is_empty()
        && state
            .operations
            .iter()
            .any(|op| op.kind == CommandKind::CreateJob && op.status == OperationStatus::Accepted)
}

impl Node {
    pub(crate) async fn preempt(
        self: &Arc<Self>,
        job: JobId,
        attempt: AttemptId,
        urgent: JobId,
        replay_safe: bool,
    ) -> Result<ManagedOperation, NodeError> {
        if !replay_safe || job == urgent {
            return Err(refuse(
                "choose different jobs and confirm the interrupted work is safe to resume",
            ));
        }
        let key = OperationKey::parse(&format!("{PREFIX}{job}:{attempt}:{urgent}"))
            .map_err(|_| refuse("invalid preemption key"))?;
        let digest = request_digest(&[
            b"preempt-v1",
            &job.to_bytes(),
            &attempt.to_bytes(),
            &urgent.to_bytes(),
        ]);
        let policy = self.authority.runner_limits.clone();
        // The probe is advisory. Both jobs and the exact running grant are
        // checked again on the writer thread, after request replay detection.
        let plan = self.placement_plan(urgent).await?;
        let pooled = plan.recommended.is_some_and(|node| {
            self.capsule_pool
                .as_ref()
                .is_some_and(|pool| pool.contains(node))
        });
        let stored = key.clone();
        let answer = self
            .authority
            .submit_checked(key.clone(), digest, job, move |state, journal| {
                if pooled {
                    return Err(refuse(
                        "a leased Capsule runner cannot be shared between jobs",
                    ));
                }
                continuation(state, journal, &plan, policy.as_deref(), attempt, stored)
            })
            .await??;
        self.managed_answer(key, Some(job), answer).await
    }
}

fn continuation(
    state: &ManagedState,
    journal: &Journal,
    plan: &PlacementPlan,
    policy: Option<&RunnerLimits>,
    attempt: AttemptId,
    stored: OperationKey,
) -> Result<Envelope<Command>, NodeError> {
    let urgent = plan.job;
    let Some(live) = state.live_attempt().filter(|a| {
        a.id == attempt && a.status == AttemptStatus::Running && a.task == state.job.primary
    }) else {
        return Err(refuse("the named primary attempt is not running"));
    };
    let ResourceRef::Node { node } = live.resource;
    if policy
        .and_then(|p| p.slots_for(node))
        .map(std::num::NonZeroU16::get)
        != Some(1)
    {
        return Err(refuse(
            "preemption needs a runner configured with exactly one slot",
        ));
    }
    let next = journal
        .job(urgent)
        .map_err(super::AuthorityError::from)?
        .ok_or_else(|| refuse("unknown urgent job"))?;
    if !queued(&next)
        || next.job.revision != plan.revision
        || next.job.policy.placement.pin != Some(node)
        || plan.recommended != Some(node)
    {
        return Err(refuse(
            "urgent job must be queued, eligible and pinned to this runner",
        ));
    }
    if !journal
        .can_yield_runner(node, state, &next)
        .map_err(super::AuthorityError::from)?
    {
        return Err(refuse(
            "the runner is draining, claimed by another attempt or too small for either job",
        ));
    }
    if state.job.state != JobState::Active
        || state.tasks.len() != 1
        || !matches!(
            state.task_harness(live.task),
            HarnessKind::Codex | HarnessKind::ClaudeCode
        )
        || !state.job.policy.allowed_fidelity.native_session
        || state
            .job
            .policy
            .placement
            .pin
            .is_some_and(|pin| pin != node)
        || !state.job.policy.secrets.is_empty()
        || !state.job.policy.export_allowlist.is_empty()
        || !matches!(
            state.job.source,
            SourceBinding::Empty | SourceBinding::Snapshot { .. }
        )
        || !journal
            .provider_operations(state.job.id)
            .map_err(super::AuthorityError::from)?
            .is_empty()
    {
        return Err(refuse(
            "yield needs a native resumable primary with no child, secret, export or provider operation",
        ));
    }
    Ok(Envelope {
        key: stored,
        job: Some(state.job.id),
        expected: Some(state.job.revision),
        body: Command::Continue {
            task: live.task,
            pin: Some(node),
            fidelity: AllowedFidelity {
                native_session: true,
                new_native_session_with_package: false,
                workspace_only: false,
            },
        },
    })
}

/// Only treat a continuation for this specific job and source attempt as a yield.
fn beneficiary(state: &ManagedState, op: &OperationProgress) -> Option<JobId> {
    if state.job.state != JobState::Active
        || op.kind != CommandKind::Continue
        || !matches!(
            op.status,
            OperationStatus::Accepted | OperationStatus::Dispatched
        )
    {
        return None;
    }
    let body = op.key.as_str().strip_prefix(PREFIX)?;
    let (job, rest) = body.split_once(':')?;
    let (attempt, urgent) = rest.split_once(':')?;
    if job.parse::<JobId>().ok()? != state.job.id
        || attempt.parse::<AttemptId>().ok()? != state.attempts.last()?.id
    {
        return None;
    }
    urgent.parse().ok()
}

/// Recheck the specific attempt and beneficiary before dispatch. An
/// operator may have cancelled the request for capacity since admission.
pub(crate) async fn stale(
    authority: &Authority,
    state: &ManagedState,
    effect: &PendingEffect,
) -> Result<bool, AuthorityError> {
    let Some(op) = state
        .operation(effect.operation)
        .filter(|op| op.kind == CommandKind::Continue && op.key.as_str().starts_with(PREFIX))
    else {
        return Ok(false);
    };
    let Some(urgent) = beneficiary(state, op) else {
        return Ok(true);
    };
    let Some(live) = state
        .live_attempt()
        .filter(|a| a.status == AttemptStatus::Running)
    else {
        return Ok(true);
    };
    let ResourceRef::Node { node } = live.resource;
    let job = state.job.id;
    let revision = state.job.revision;
    // A cordon or an outstanding claim can appear after the initial
    // probe. Recheck in one writer turn before sending the hold.
    authority
        .read_journal(move |journal| {
            let Some(journal) = journal else {
                return Ok(true);
            };
            let (Some(source), Some(next)) = (journal.job(job)?, journal.job(urgent)?) else {
                return Ok(true);
            };
            Ok(source.job.revision != revision
                || !queued(&next)
                || !journal.can_yield_runner(node, &source, &next)?)
        })
        .await
}

/// Hold competing pinned creates while the cut, urgent work and regrant
/// are pending. Unpinned placement and recovery keep their existing rules.
#[derive(Default)]
pub(super) struct Priority {
    runners: HashSet<NodeId>,
    urgent: HashSet<JobId>,
}

impl Priority {
    pub(super) fn observe(&mut self, state: &ManagedState, op: &OperationProgress) {
        if let Some(urgent) = beneficiary(state, op)
            && let Some(source) = state.attempts.last()
        {
            let ResourceRef::Node { node } = source.resource;
            self.runners.insert(node);
            self.urgent.insert(urgent);
        }
    }

    pub(super) fn apply(&self, jobs: &[ManagedState], pending: &mut Vec<PendingEffect>) {
        if self.urgent.is_empty() {
            return;
        }
        let held: HashSet<_> = jobs
            .iter()
            .filter(|state| {
                state
                    .job
                    .policy
                    .placement
                    .pin
                    .is_some_and(|pin| self.runners.contains(&pin))
                    && !self.urgent.contains(&state.job.id)
            })
            .map(|state| state.job.id)
            .collect();
        pending
            .retain(|effect| effect.kind != CommandKind::CreateJob || !held.contains(&effect.job));
        pending.sort_by_key(|effect| {
            !(effect.kind == CommandKind::CreateJob && self.urgent.contains(&effect.job))
        });
    }
}

/// A cut can commit between dispatch's pending-create pass and its
/// handoff pass. Give the queued beneficiary its turn before regrant.
/// Once granted the ordinary capacity guard prevents overlap.
pub(crate) fn waiting(state: &ManagedState, op: &OperationProgress, jobs: &[ManagedState]) -> bool {
    beneficiary(state, op).is_some_and(|id| {
        jobs.iter()
            .any(|j| j.job.id == id && (queued(j) || j.live_attempt().is_some()))
    })
}
