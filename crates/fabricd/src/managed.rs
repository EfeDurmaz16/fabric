//! The managed ops of the client API (ADR 0019), served by the authority.
//!
//! Invariant: every managed op goes to the authority's one writer and
//! answers only after the journal committed. A refusal the journal kept
//! under its key is answered as `managed_refused`, the same for a retry;
//! a key reused for another command is `operation_conflict` and wrote
//! nothing. A managed op never reads or writes a standalone job's files,
//! and a standalone op that names a managed job is refused as
//! `managed_job`, never answered as an unknown job.

use std::collections::BTreeMap;
use std::sync::Arc;

use fabric_client::api::{
    ManagedJob, ManagedJobs, ManagedOperation, Reason, Reply, Request, SystemPath,
};
use fabric_core::id::JobId;
use fabric_core::managed::{
    Command, DomainError, Envelope, Intent, JobPolicy, ManagedState, OperationKey, RestartPolicy,
    SourceBinding, StoredResult,
};
use fabric_core::path::AbsPath;
use fabric_journal::{Answer, CommitError};

use crate::authority::AuthorityError;
use crate::error::NodeError;
use crate::harnesses::refuse_secret_kind;
use crate::node::Node;

/// The JSON bytes a list answer may use, half a frame as `job_list` uses.
const LIST_BUDGET: usize = fabric_client::frame::MAX_FRAME / 2;

pub(crate) fn refused(reason: Reason, message: impl Into<String>) -> NodeError {
    NodeError::Managed {
        reason: Box::new(reason),
        message: message.into(),
    }
}

/// The snake-case name of a domain refusal, as `managed_refused` carries it.
pub(crate) fn refusal_code(error: &DomainError) -> &'static str {
    match error {
        DomainError::OperationConflict { .. } => "operation_conflict",
        DomainError::RevisionMismatch { .. } => "revision_mismatch",
        DomainError::StaleGeneration { .. } => "stale_generation",
        DomainError::UnknownTask { .. } => "unknown_task",
        DomainError::UnknownAttempt { .. } => "unknown_attempt",
        DomainError::UnknownJob { .. } => "unknown_job",
        DomainError::UnknownOperation { .. } => "unknown_operation",
        DomainError::AttemptStillLive { .. } => "attempt_still_live",
        DomainError::AttemptEnded { .. } => "attempt_ended",
        DomainError::TaskClosed { .. } => "task_closed",
        DomainError::JobClosed { .. } => "job_closed",
        DomainError::WrongMode { .. } => "wrong_mode",
        DomainError::BadParent { .. } => "bad_parent",
        DomainError::BadEnvelope => "bad_envelope",
        DomainError::OperationState { .. } => "operation_state",
        DomainError::Exhausted => "exhausted",
        DomainError::Broken { .. } => "broken",
        DomainError::ReplacementBlocked { .. } => "replacement_blocked",
        DomainError::BadPolicy { .. } => "bad_policy",
        DomainError::UnsupportedSource { .. } => "unsupported_source",
        DomainError::FidelityRefused { .. } => "fidelity_refused",
        DomainError::NotLive { .. } => "not_live",
        DomainError::NoteTooLong { .. } => "note_too_long",
        DomainError::CredentialLike { .. } => "credential_like",
        DomainError::EffectInFlight { .. } => "effect_in_flight",
        DomainError::UnknownCheckpoint { .. } => "unknown_checkpoint",
        DomainError::CutMismatch { .. } => "cut_mismatch",
        DomainError::NotAcknowledged { .. } => "not_acknowledged",
        DomainError::FailoverToLostNode { .. } => "failover_to_lost_node",
        DomainError::AttemptReachable { .. } => "attempt_reachable",
        DomainError::RecoveryUnsupported { .. } => "recovery_unsupported",
        DomainError::MissingReceipt { .. } => "missing_receipt",
        DomainError::MissingPackage { .. } => "missing_package",
        DomainError::ProgramRequired { .. } => "program_required",
        DomainError::ProgramNotAllowed { .. } => "program_not_allowed",
        DomainError::BadProgram { .. } => "bad_program",
    }
}

impl From<AuthorityError> for NodeError {
    fn from(error: AuthorityError) -> Self {
        let message = error.to_string();
        let reason = match error {
            AuthorityError::Unavailable(_) => Reason::ManagedUnavailable,
            AuthorityError::HandedOver(node) => Reason::ManagedElsewhere { node },
            AuthorityError::Standalone(job) => Reason::StandaloneJob { job },
            AuthorityError::Commit(CommitError::GroupRejected {
                key,
                reason,
                replayed,
            }) => Reason::ManagedRefused {
                refusal: refusal_code(&reason).to_owned(),
                job: None,
                operation_key: key,
                replayed,
            },
            AuthorityError::Commit(CommitError::Domain(DomainError::OperationConflict { key })) => {
                Reason::OperationConflict { operation_key: key }
            }
            AuthorityError::Commit(CommitError::Domain(DomainError::UnknownJob { job })) => {
                Reason::UnknownJob { job }
            }
            AuthorityError::Commit(
                CommitError::ConsumerUnreserved { .. }
                | CommitError::ConsumerInput { .. }
                | CommitError::ReviewCandidateMismatch
                | CommitError::ReviewInput { .. },
            )
            | AuthorityError::OwnJobs { .. } => Reason::BadRequest,
            AuthorityError::Open(_) | AuthorityError::Commit(_) => Reason::Internal,
        };
        refused(reason, message)
    }
}

/// The repository of a managed create as the journal records it.
fn source(repo: &SystemPath) -> Result<SourceBinding, NodeError> {
    let path = repo
        .as_path()
        .to_str()
        .and_then(|text| AbsPath::parse(text).ok())
        .ok_or_else(|| {
            refused(
                Reason::BadRequest,
                format!(
                    "{} is not a normalized UTF-8 absolute path, which a managed job records",
                    repo.as_path().display()
                ),
            )
        })?;
    if !repo.as_path().is_dir() {
        return Err(refused(
            Reason::BadRequest,
            format!(
                "{} is not a directory on this node",
                repo.as_path().display()
            ),
        ));
    }
    Ok(SourceBinding::Repository { path })
}

/// The newest jobs that fit in `budget` bytes together, offered in any
/// order. It holds no job that does not fit.
struct Newest<T> {
    budget: usize,
    /// The bytes of the kept jobs.
    bytes: usize,
    /// Each kept job with its size, by its creation time and id, oldest first.
    /// A tree filled from one end has half-empty nodes, so they hold pointers.
    kept: BTreeMap<(i64, JobId), (usize, Box<T>)>,
    /// The newest job that did not fit. No older one is kept, not even a
    /// smaller one, so a list has no gap.
    gone: Option<(i64, JobId)>,
    left_out: u64,
}

impl<T> Newest<T> {
    fn within(budget: usize) -> Self {
        Newest {
            budget,
            bytes: 0,
            kept: BTreeMap::new(),
            gone: None,
            left_out: 0,
        }
    }

    /// Offers the job at `at`; `make` gives its size and value.
    fn offer(&mut self, at: (i64, JobId), make: impl FnOnce() -> (usize, T)) {
        if self.gone.is_some_and(|gone| at < gone) {
            self.left_out += 1;
            return;
        }
        let (size, value) = make();
        // A size over the budget says no more than that it does not fit.
        let size = size.min(self.budget.saturating_add(1));
        self.bytes += size;
        self.kept.insert(at, (size, Box::new(value)));
        while self.bytes > self.budget
            && let Some((oldest, (size, _))) = self.kept.pop_first()
        {
            self.bytes -= size;
            self.gone = Some(oldest);
            self.left_out += 1;
        }
    }
}

impl Node {
    /// Serves one managed op.
    pub(crate) async fn managed(self: &Arc<Self>, request: Request) -> Result<Reply, NodeError> {
        match request {
            Request::ManagedCreate {
                operation_key,
                repo,
                goal,
                harness,
                ..
            } => {
                // As for a standalone job: a secret in an ACP argument is
                // refused before the append-only journal records it.
                refuse_secret_kind(&harness)?;
                let envelope = Envelope {
                    key: operation_key,
                    job: None,
                    expected: None,
                    body: Command::CreateJob {
                        intent: Intent {
                            goal,
                            harness,
                            acceptance: Vec::new(),
                        },
                        source: source(&repo)?,
                        policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
                    },
                };
                let operation = self.managed_submit(envelope).await?;
                Ok(Reply::ManagedCreate(Box::new(operation)))
            }
            Request::ManagedCancel {
                operation_key,
                job,
                expected_revision,
                reason,
                ..
            } => {
                let envelope = Envelope {
                    key: operation_key,
                    job: Some(job),
                    expected: expected_revision,
                    body: Command::CancelJob { reason },
                };
                let operation = self.managed_submit(envelope).await?;
                Ok(Reply::ManagedCancel(Box::new(operation)))
            }
            Request::ManagedStatus { job } => {
                let mut value = self.managed_job(job).await?;
                self.runner.annotate_activity(self.id, &mut value);
                Ok(Reply::ManagedStatus(Box::new(value)))
            }
            Request::ManagedList => {
                let (node, activity) = (self.id, self.runner.activity());
                let newest = self
                    .authority
                    .read_journal(move |journal| {
                        let mut newest = Newest::within(LIST_BUDGET);
                        if let Some(journal) = journal {
                            let mut json = Vec::new();
                            journal.each_job(|rows| {
                                newest.offer((rows.created_ms, rows.job.id), || {
                                    let mut value =
                                        ManagedJob::new(&rows.job, &rows.tasks, &rows.attempts);
                                    activity.annotate(node, &mut value);
                                    json.clear();
                                    let size = serde_json::to_writer(&mut json, &value)
                                        .map_or(usize::MAX, |()| json.len());
                                    (size, value)
                                });
                            })?;
                        }
                        Ok(newest)
                    })
                    .await?;
                Ok(Reply::ManagedList(ManagedJobs {
                    jobs: newest.kept.into_values().map(|(_, job)| *job).collect(),
                    left_out: newest.left_out,
                }))
            }
            other => Err(refused(
                Reason::Internal,
                format!("{} is not a managed op", other.op()),
            )),
        }
    }

    pub(crate) async fn managed_job(&self, job: JobId) -> Result<ManagedJob, NodeError> {
        match self.authority.job(job).await? {
            Some(state) => Ok(ManagedJob::from(&state)),
            None if self.cfg.state.job(job).ledger().exists() => {
                Err(AuthorityError::Standalone(job).into())
            }
            None => Err(NodeError::UnknownJob(job)),
        }
    }

    pub(crate) async fn managed_submit(
        &self,
        envelope: Envelope<Command>,
    ) -> Result<ManagedOperation, NodeError> {
        let key: OperationKey = envelope.key.clone();
        refuse_facade_key(&key)?;
        let named = envelope.job;
        let answer = self.authority.submit(envelope).await?;
        self.managed_answer(key, named, answer).await
    }

    /// Applies an owner's command whose body is derived from the job's
    /// state, deduplicated by `request` (`Authority::submit_derived`), so
    /// the same request under the same key replays after the job moved.
    pub(crate) async fn managed_submit_derived(
        &self,
        key: OperationKey,
        request: [u8; 32],
        job: JobId,
        derive: impl FnOnce(&ManagedState) -> Result<Envelope<Command>, NodeError> + Send + 'static,
    ) -> Result<ManagedOperation, NodeError> {
        refuse_facade_key(&key)?;
        let answer = self
            .authority
            .submit_derived(key.clone(), request, job, derive)
            .await??;
        self.managed_answer(key, Some(job), answer).await
    }

    pub(crate) async fn managed_answer(
        &self,
        key: OperationKey,
        named: Option<JobId>,
        answer: Answer,
    ) -> Result<ManagedOperation, NodeError> {
        let Answer {
            result, replayed, ..
        } = answer;
        match result {
            StoredResult::Accepted(accepted) => Ok(ManagedOperation {
                operation: accepted.operation,
                operation_key: key,
                replayed,
                job: self.managed_job(accepted.job).await?,
            }),
            StoredResult::Rejected(refusal) => Err(refused(
                Reason::ManagedRefused {
                    refusal: refusal_code(&refusal).to_owned(),
                    job: named,
                    operation_key: key,
                    replayed,
                },
                refusal.to_string(),
            )),
        }
    }

    /// Refuses a standalone op on a job only the authority holds; `None`
    /// when it holds none. A journal whose ids cannot be read refuses
    /// every id, so a standalone job is never made under a managed one's.
    pub(crate) async fn managed_only(&self, job: JobId) -> Option<NodeError> {
        match self.authority.holds(job).await {
            Ok(true) => Some(refused(
                Reason::ManagedJob { job },
                format!(
                    "job {job} is a managed job; `managed_status` shows it, and standalone commands do not act on it"
                ),
            )),
            Ok(false) => None,
            Err(e) => Some(e.into()),
        }
    }
}

/// Refuses an owner's key in the facade's namespace, so an owner's key and
/// an actor's never share a journal row (ADR 0027: two principals never
/// share one key).
pub(crate) fn refuse_facade_key(key: &OperationKey) -> Result<(), NodeError> {
    if key
        .as_str()
        .starts_with(crate::authority::preemption::PREFIX)
    {
        return Err(refused(
            Reason::BadRequest,
            "operation key reserved for managed preemption",
        ));
    }
    if key.as_str().starts_with(crate::facade::FACADE_KEY_PREFIX) {
        return Err(refused(
            Reason::BadRequest,
            format!(
                "operation key {key} starts with {:?}, which the facade's keys use",
                crate::facade::FACADE_KEY_PREFIX
            ),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use fabric_core::harness::HarnessKind;
    use fabric_core::managed::launch::AgentActivity;
    use fabric_core::managed::{AttemptId, GrantToken, NewIds, OperationId, TaskId};

    use super::*;
    use crate::launch::fixture::World;

    type At = (i64, JobId);
    type Job = (At, usize);

    /// The rule of a list, over every job at once: from the newest one
    /// back, up to the first that does not fit.
    fn newest_that_fit(jobs: &[Job], budget: usize) -> (Vec<At>, u64) {
        let mut jobs = jobs.to_vec();
        jobs.sort_unstable();
        let mut start = jobs.len();
        let mut bytes = 0_usize;
        while let Some((_, size)) = start.checked_sub(1).map(|i| jobs[i]) {
            if bytes.saturating_add(size) > budget {
                break;
            }
            bytes += size;
            start -= 1;
        }
        let kept = jobs.split_off(start);
        (kept.into_iter().map(|(at, _)| at).collect(), start as u64)
    }

    /// Every order of `jobs`, by swapping each into the place `from`.
    fn orders(jobs: &mut [Job], from: usize, check: &mut dyn FnMut(&[Job])) {
        if from == jobs.len() {
            return check(jobs);
        }
        for i in from..jobs.len() {
            jobs.swap(from, i);
            orders(jobs, from + 1, check);
            jobs.swap(from, i);
        }
    }

    /// Five jobs, two pairs of them made in the same millisecond, of every
    /// mix of sizes, offered in every order. Newest first, which is how a
    /// list offers them, only one job that is not kept is measured.
    #[test]
    fn the_newest_jobs_that_fit_are_kept_in_whatever_order_they_come() {
        const BUDGET: usize = 6;
        const SIZES: [usize; 5] = [0, 1, 3, BUDGET, usize::MAX];
        for mix in 0..SIZES.len().pow(5) {
            let mut jobs: Vec<Job> = (0..5_u8)
                .map(|n| {
                    let at = (i64::from(n / 2), JobId::from_bytes([n; 16]));
                    let size = SIZES[mix / SIZES.len().pow(n.into()) % SIZES.len()];
                    (at, size)
                })
                .collect();
            let expected = newest_that_fit(&jobs, BUDGET);
            orders(&mut jobs, 0, &mut |jobs| {
                let mut newest = Newest::within(BUDGET);
                let mut sized = 0;
                for &(at, size) in jobs {
                    newest.offer(at, || {
                        sized += 1;
                        (size, at)
                    });
                    let held: usize = newest.kept.values().map(|(size, _)| size).sum();
                    assert!(held <= BUDGET && held == newest.bytes);
                }
                let kept: Vec<At> = newest.kept.into_values().map(|(_, at)| *at).collect();
                if jobs.is_sorted_by(|a, b| a.0 > b.0) {
                    let one_more = usize::from(newest.left_out > 0);
                    assert_eq!(sized, kept.len() + one_more, "{jobs:?}");
                }
                assert_eq!((kept, newest.left_out), expected, "{jobs:?}");
            });
        }
    }

    async fn list(node: &Arc<Node>) -> ManagedJobs {
        match node.managed(Request::ManagedList).await.unwrap() {
            Reply::ManagedList(list) => list,
            other => panic!("not a list: {other:?}"),
        }
    }

    async fn status(node: &Arc<Node>, job: JobId) -> ManagedJob {
        match node.managed(Request::ManagedStatus { job }).await.unwrap() {
            Reply::ManagedStatus(job) => *job,
            other => panic!("not a status: {other:?}"),
        }
    }

    /// Ten jobs with goals of 1 MiB do not fit. The newest that do are each
    /// what `managed_status` shows, what the agent does now included. Each
    /// job has a lower id than the one before it, as after a clock moved.
    #[tokio::test]
    async fn a_list_over_its_budget_shows_the_newest_jobs_as_their_status_does() {
        let (_dir, node) = crate::ops::tests::node();
        let empty = list(&node).await;
        assert_eq!((empty.jobs.len(), empty.left_out), (0, 0));
        assert_eq!(node.authority.threads(), 0, "a read started the authority");
        let made: Vec<JobId> = (0..10_u8)
            .map(|n| JobId::from_bytes([100 - n; 16]))
            .collect();
        for (n, &job) in (0..10_u8).zip(&made) {
            let envelope = Envelope {
                key: OperationKey::parse(&format!("job-{n}")).unwrap(),
                job: None,
                expected: None,
                body: Command::CreateJob {
                    intent: Intent {
                        goal: n.to_string().repeat(1 << 20),
                        harness: HarnessKind::Codex,
                        acceptance: Vec::new(),
                    },
                    source: SourceBinding::Empty,
                    policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
                },
            };
            let ids = NewIds {
                job,
                task: TaskId::from_bytes([n; 16]),
                attempt: AttemptId::from_bytes([n; 16]),
                operation: OperationId::from_bytes([n; 16]),
                at_ms: 1_000 + u64::from(n),
            };
            node.authority
                .with_journal(true, move |journal| Ok(journal.submit(&envelope, ids)?))
                .await
                .unwrap();
        }
        let mut world = World::new();
        world.authority = node.authority.clone();
        let last = made[9];
        let attempt = world.granted(last, node.id).await;
        world.started(last, attempt).await;
        let token = GrantToken {
            job: last,
            attempt,
            generation: world.state(last).await.job.generation,
        };
        let activity = AgentActivity {
            seq: 1,
            ..AgentActivity::default()
        };
        assert!(node.runner.observe_activity(token, activity.clone()));

        let shown = list(&node).await;
        let ids: Vec<JobId> = shown.jobs.iter().map(|job| job.job).collect();
        assert_eq!((ids.as_slice(), shown.left_out), (&made[3..], 3));
        assert_eq!(shown.jobs[6].attempts[0].activity, Some(activity));
        for job in &shown.jobs {
            assert_eq!(*job, status(&node, job.job).await);
        }
    }
}
