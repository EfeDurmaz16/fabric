//! Owner-local maintenance. The journal fences grants. A drain does not
//! kill a process or claim that a different authority has vacated the host.
use std::sync::Arc;

use fabric_client::api::{DrainAction, DrainBlocker, DrainReport, Reason};
use fabric_core::id::{JobId, NodeId};
use fabric_core::managed::{
    AttemptId, AttemptStatus, Command, Envelope, ManagedState, OperationKey, PlacementKind,
    ResourceRef, SourceBinding, StoredResult,
};
use fabric_journal::Journal;

use super::{Authority, AuthorityError, Call, deliver, open, submit};
use crate::error::NodeError;
use crate::node::Node;
use crate::placement::PlacementAsk;

fn refuse(message: &str) -> NodeError {
    NodeError::Managed {
        reason: Box::new(Reason::BadRequest),
        message: message.to_owned(),
    }
}

fn report(
    journal: Option<&Journal>,
    node: NodeId,
    configured_slots: Option<std::num::NonZeroU16>,
) -> Result<DrainReport, AuthorityError> {
    let mut report = DrainReport {
        node,
        cordoned: false,
        configured_slots,
        blockers: Vec::new(),
        left_out: 0,
        requested: None,
    };
    if let Some(journal) = journal {
        report.cordoned = journal.runner_draining(node)?;
        for (job, attempt, reason) in journal.runner_blockers(node)? {
            if report.blockers.len() < 128 {
                report.blockers.push(DrainBlocker {
                    job,
                    attempt,
                    reason,
                });
            } else {
                report.left_out = report.left_out.saturating_add(1);
            }
        }
    }
    Ok(report)
}

impl Authority {
    pub(crate) async fn runner_draining(&self, node: NodeId) -> Result<bool, AuthorityError> {
        self.read_journal(move |journal| {
            Ok(journal
                .map(|j| j.runner_draining(node))
                .transpose()?
                .unwrap_or(false))
        })
        .await
    }

    pub(crate) async fn runner_available_for(
        &self,
        node: NodeId,
        job: JobId,
    ) -> Result<bool, AuthorityError> {
        if self.runner_limits.is_none() {
            return Ok(!self.runner_draining(node).await?);
        }
        self.read_journal(move |journal| {
            Ok(journal
                .map(|j| j.runner_available_for(node, job))
                .transpose()?
                .unwrap_or(false))
        })
        .await
    }

    /// The probe is advisory. Check the barrier, target capacity and exact
    /// revision again on the writer thread before requesting quiescence.
    async fn evacuate(
        &self,
        node: NodeId,
        to: NodeId,
        job: JobId,
        command: Envelope<Command>,
    ) -> Result<Option<StoredResult>, AuthorityError> {
        self.call(|reply| {
            Call::Derived(Box::new(move |place, holder, _| {
                let result = (|| {
                    let journal = open(holder, job)?;
                    if !journal.runner_draining(node)? || !journal.runner_available_for(to, job)? {
                        return Ok(None);
                    }
                    Ok(Some(submit(place, holder, &command)?.result))
                })();
                deliver(reply, result)
            }))
        })
        .await
    }
}

impl Node {
    pub(crate) async fn managed_drain(
        self: &Arc<Self>,
        node: NodeId,
        action: DrainAction,
    ) -> Result<DrainReport, NodeError> {
        let slots = self.authority.configured_slots(node);
        match action {
            DrainAction::Cordon | DrainAction::Resume => {
                return Ok(self
                    .authority
                    .write_journal(true, move |journal| {
                        journal.set_runner_draining(node, action == DrainAction::Cordon)?;
                        report(Some(journal), node, slots)
                    })
                    .await?);
            }
            DrainAction::Status => {}
            DrainAction::Evacuate { attempt, to } => {
                if node == to {
                    return Err(refuse("a handoff needs a different runner"));
                }
                let id = self
                    .authority
                    .read_journal(move |journal| {
                        let Some(journal) = journal else {
                            return Ok(None);
                        };
                        if !journal.runner_draining(node)? {
                            return Ok(None);
                        }
                        Ok(journal
                            .runner_blockers(node)?
                            .into_iter()
                            .find_map(|(job, id, _)| (attempt == id).then_some(job)))
                    })
                    .await?
                    .ok_or_else(|| refuse("cordon the runner first and use a listed attempt"))?;
                let state = self
                    .authority
                    .job(id)
                    .await?
                    .ok_or(NodeError::UnknownJob(id))?;
                self.request_handoff(&state, node, attempt, to).await?;
                let mut result = self
                    .authority
                    .read_journal(move |journal| report(journal, node, slots))
                    .await?;
                result.requested = Some(id);
                return Ok(result);
            }
        }
        Ok(self
            .authority
            .read_journal(move |journal| report(journal, node, slots))
            .await?)
    }

    async fn request_handoff(
        self: &Arc<Self>,
        state: &ManagedState,
        node: NodeId,
        attempt: AttemptId,
        to: NodeId,
    ) -> Result<(), NodeError> {
        let source = state
            .live_attempt()
            .filter(|a| {
                a.id == attempt
                    && a.status == AttemptStatus::Running
                    && a.resource == (ResourceRef::Node { node })
                    && a.task == state.job.primary
            })
            .ok_or_else(|| refuse("only the current running primary can be handed off"))?;
        let mut job = state.job.clone();
        if matches!(job.source, SourceBinding::Repository { .. })
            || job.policy.placement.pin.is_some()
        {
            return Err(refuse(
                "a local or pinned job must finish or be continued manually",
            ));
        }
        job.intent.harness = state.task_harness(source.task).clone();
        job.policy.placement.pin = Some(to);
        let ask = PlacementAsk {
            task: source.task,
            kind: PlacementKind::PlannedHandoff,
            required_layout: None,
            current: None,
            snapshot: source.initial_checkpoint,
            capsule_lease: None,
            prewarmed_replacement: None,
            tried: Vec::new(),
        };
        if self.place_job(&job, &ask).await.chosen != Some(to) {
            return Err(refuse("target did not pass planned handoff probes"));
        }
        let key = OperationKey::parse(&format!("drain:{attempt}:{}:{to}", job.revision))
            .map_err(|_| refuse("invalid drain operation key"))?;
        let command = Envelope {
            key,
            job: Some(job.id),
            expected: Some(job.revision),
            body: Command::Continue {
                task: source.task,
                fidelity: job.policy.allowed_fidelity,
                pin: Some(to),
            },
        };
        match self.authority.evacuate(node, to, job.id, command).await? {
            Some(StoredResult::Accepted(_)) => Ok(()),
            Some(StoredResult::Rejected(error)) => Err(refuse(&error.to_string())),
            None => Err(refuse(
                "the source resumed or the destination has no available slot",
            )),
        }
    }
}
