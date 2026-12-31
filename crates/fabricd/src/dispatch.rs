//! The authority's dispatch (ADR 0026 and docs/managed-jobs.md, "Launch
//! path"): every accepted effect is carried to the node it is for, and
//! every grant to the node it names.
//!
//! Invariant: what to do is read anew from the journal after every
//! commit, and each effect is done at most once per process until the
//! journal moves. A create is placed and its decision recorded with the
//! grant it makes in one batch, so it is never placed twice. An M5
//! command is marked `Dispatched` before its instruction is sent, so a
//! crash after the mark never sends it again; a spawn is settled by the
//! node's answer, a checkpoint, a continue's cut and a cancel by the
//! node's report. Two instructions are safe to send again and are: a
//! cancel's stop that did not reach its node or found it busy (a node
//! takes one stop per attempt, and a restart sends each unsettled stop
//! once more), and a spawn its node answered busy or frozen. A stop its
//! node answers `NotRunning` ends the attempt cancelled, since nothing of
//! it runs there, and a grant with a cancel pending is never launched. A grant is launched by sending its plan again after a
//! restart: the node answers a launch of an attempt it already runs
//! `AlreadyLaunched`, so nothing runs twice and the authority keeps no
//! "launch sent" fact. The same holds for an attempt that silence made
//! `unknown` before it was seen started (`unheard`): once its node answers
//! a ping, that node gets the launch of that attempt again, never another
//! node or another attempt. `Accepted` says it never had it and has it now.
//! Any other answer changes nothing and the attempt stays `unknown`. A
//! launch of a `granted` attempt that the node refuses for any other reason
//! fails its attempt with the harness receipt `Blocked`, so the task is
//! free for another continue. A create with a repository source is the
//! M2 form and is settled by its explicit `StartAttempt`, as before M5;
//! its grant is the CLI's to start.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::task::Poll;
use std::time::Duration;

use tokio::task::{self, JoinSet};
use tokio::time::Instant;

use fabric_core::id::{ChunkId, JobId, NodeId, SnapshotId};
use fabric_core::managed::launch::{
    AfterCut, AutomaticPlacement, DIRECT_CAPSULE_AUTO, DIRECT_CODEX_MODEL, GrantToken,
    InstructAnswer, InstructRefusal, Instruction, LaunchAnswer, LaunchRefusal, TaskLaunch,
    direct_fleet_key,
};
use fabric_core::managed::placement::{
    Candidate, CurrentPlacement, Exclusion, PlacementDecision, PlacementKind, Verdict,
};
use fabric_core::managed::readiness::UsageLimit;
use fabric_core::managed::{
    Attempt, AttemptId, AttemptStatus, CommandKind, EffectRequest, ExitOutcome, ManagedEvent,
    ManagedState, Observation, OperationId, OperationMark, OperationStatus, ReceiptStatus,
    RecoveryPolicy, ResourceRef, SourceBinding, TaskClass, TaskId, TaskReceipt, Transition,
    continue_start,
};

use crate::authority::{Authority, AuthorityError, PendingEffect, Replaceable};
use crate::capsule_pool::Pool;
use crate::error::NodeError;
use crate::launch::{Link, NodeLink, PlanError, plan, token_of};
use crate::node::Node;
use crate::package::build_for_continue;
use crate::placement::PlacementAsk;

pub(crate) mod batch;
mod policy;
#[cfg(test)]
mod stop_tests;
mod unheard;

/// The least pause before silent peers are asked again for a waiting create.
/// Commits that come faster start a pass, which asks them.
const SILENT_PAUSE: Duration = Duration::from_secs(1);

/// How long the loop waits before it tries a launch again whose node
/// could not be reached, when no commit wakes it first.
const RETRY: Duration = Duration::from_secs(2);
/// How soon a placement refused under a load threshold is probed again.
/// The one minute average moves slowly and a cooler host commits nothing.
const LOAD_RETRY: Duration = Duration::from_secs(10);

/// The attempt an instruction is for, with its grant.
type Token = fabric_core::managed::launch::GrantToken;
/// What came of a stop sent beside the loop.
type StopAnswer = Result<(task::Id, Result<InstructAnswer, NodeError>), task::JoinError>;

/// What this process did already, so it does each at most once until
/// the journal moves; a restart starts with none.
#[derive(Debug, Default)]
pub(crate) struct Seen {
    /// Creates whose placement failed; a restart tries them again.
    failed: HashSet<(JobId, OperationId)>,
    /// Continues placed as a planned handoff.
    placed: HashSet<(JobId, OperationId)>,
    /// Grants sent and taken, or refused for good: never sent again.
    launched: HashSet<AttemptId>,
    /// Skip the second scan of this pass after a temporary refusal.
    deferred: HashSet<AttemptId>,
    /// Silent peers found in this pass that may never have had a launch.
    unheard: BTreeSet<NodeId>,
    /// Silent peers that answered a ping since the last pass.
    answered: HashSet<NodeId>,
    /// Cancels whose stop its node took, or answered for good.
    stopped: HashSet<(JobId, OperationId)>,
    /// Cancels whose stop did not reach its node or found it busy.
    unreached: HashSet<(JobId, OperationId)>,
    /// The stops on their way. Dropped with the loop, which ends them.
    stops: JoinSet<Result<InstructAnswer, NodeError>>,
    /// The cancel, the node and the attempt of each stop on its way.
    stopping: HashMap<task::Id, ((JobId, OperationId), NodeId, Token)>,
    /// The answer to a stop that woke the loop.
    answer: Option<StopAnswer>,
    /// Whether this process swept the journal once for the stops a
    /// previous one left unsettled.
    swept: bool,
    /// Spawns their node answered busy or frozen, sent again later.
    respawn: HashSet<(JobId, OperationId)>,
    /// Whether a launch failed at the link and is worth another try.
    retry: bool,
    /// Initial creates refused at capacity in the last pass, in dispatch order.
    capacity_waiters: Vec<(JobId, OperationId)>,
    /// Whether a load threshold may have narrowed a runner that refused a
    /// placement in the last pass.
    cooling: bool,
    /// Delay paid creates until steady capacity has had a chance to clear.
    overflow_wait: OverflowWait,
    /// Earliest fresh probe for each create waiting on a configured pin.
    probe_again: HashMap<(JobId, OperationId), Instant>,
}

/// Dispatches every accepted effect and launches every grant, now and
/// after every later commit, until the authority's thread ends. It waits
/// without a thread of its own while the authority has none, so a node
/// with no managed job starts no authority thread for it.
pub(crate) async fn run(node: Arc<Node>) {
    let Some(mut commits) = node.authority.started().await else {
        return;
    };
    let link: Arc<dyn Link> = Arc::new(NodeLink(Arc::clone(&node)));
    let mut probes = unheard::Probes::new(Arc::clone(&link));
    let mut seen = Seen::default();
    let pool = node.capsule_pool.as_ref();
    node.before_dispatch().await;
    loop {
        commits.borrow_and_update();
        // Sessions registered before this point are visible in the regular
        // probe. A connection racing that probe must still wake a waiter.
        let arrival = node.arrivals.notified();
        if let Some(pool) = pool {
            let released = pool.reap(&node.authority).await;
            if !released.is_empty() {
                seen.probe_again
                    .retain(|(job, _), _| !released.contains(job));
            }
        }
        pass_with_pool(&node.authority, link.as_ref(), &mut seen, pool).await;
        probes.keep(&seen.unheard);
        let next = next_wake(&mut seen, pool.is_some_and(Pool::has_leases));
        tokio::select! {
            biased;
            () = async { if let Some(pool) = pool { pool.wait_for_exit().await; } }, if pool.is_some() => {}
            changed = commits.changed() => if changed.is_err() { return },
            peer = probes.answered() => { seen.answered.insert(peer); }
            () = async { if let Some(at) = next { tokio::time::sleep_until(at).await; } }, if next.is_some() => {}
            () = backfill(&node, arrival, &seen.capacity_waiters), if !seen.capacity_waiters.is_empty() => {}
            Some(answer) = seen.stops.join_next_with_id() => seen.answer = Some(answer),
        }
    }
}

/// The earliest timer the last pass asked for, if any.
fn next_wake(seen: &mut Seen, leases: bool) -> Option<Instant> {
    let retry = std::mem::take(&mut seen.retry) || leases;
    let wake = retry.then(|| Instant::now() + RETRY);
    let cooler = std::mem::take(&mut seen.cooling).then(|| Instant::now() + LOAD_RETRY);
    seen.probe_again
        .values()
        .copied()
        .chain(seen.overflow_wait.wake)
        .chain(wake)
        .chain(cooler)
        .min()
}

/// A paired runner can join after all eligible slots filled, even while
/// the journal stays quiet. Revisit only those creates. A negative probe
/// cannot park one, and a successful grant wakes ordinary launch dispatch.
/// A commit or retry timer preempts this scan. The writer serializes any
/// observation already sent and rechecks the grant in its transaction.
async fn backfill<'a>(
    node: &'a Arc<Node>,
    mut arrival: tokio::sync::futures::Notified<'a>,
    waiting: &[(JobId, OperationId)],
) {
    loop {
        tokio::select! {
            () = arrival => {}
            () = ask_silent_peers(node, waiting) => {}
        }
        arrival = node.arrivals.notified();
        for &(job, operation) in waiting {
            match take_waiter(node, job, operation).await {
                Ok(true) => return,
                Ok(false) => {}
                Err(error) if error.runner_capacity() => {}
                Err(error) => {
                    tracing::warn!(%job, %operation, %error, "could not backfill a queued create");
                }
            }
        }
        // Coalesce reconnect storms. No polling while the queue is quiet.
        tokio::time::sleep(RETRY).await;
    }
}

/// Repeats the placement round of a waiting create without its decision.
/// The round asks the silent peers again, and one that answers counts as an
/// arrival. The pin of the create is left out, since others can wait too.
async fn ask_silent_peers(node: &Arc<Node>, waiting: &[(JobId, OperationId)]) {
    if let Some(&(job, _)) = waiting.first()
        && let Ok(Some(mut state)) = node.authority.job(job).await
        && let Some(ask) = PlacementAsk::initial(&state.job)
    {
        state.job.policy.placement.pin = None;
        while let Some(due) = node.silent_peer_due(&state.job.intent.harness) {
            tokio::time::sleep_until(due.max(Instant::now() + SILENT_PAUSE)).await;
            node.place_job(&state.job, &ask).await;
        }
    }
    std::future::pending::<()>().await;
}

async fn take_waiter(
    node: &Arc<Node>,
    job: JobId,
    operation: OperationId,
) -> Result<bool, AuthorityError> {
    let Some(state) = node.authority.job(job).await? else {
        return Ok(false);
    };
    if state.job.policy.placement.pin.is_some()
        || !state.attempts.is_empty()
        || !state.operation(operation).is_some_and(|op| {
            op.kind == CommandKind::CreateJob && op.status == OperationStatus::Accepted
        })
    {
        return Ok(false);
    }
    let Some(ask) = PlacementAsk::initial(&state.job) else {
        return Ok(false);
    };
    let decision = node.backfill_job(&state.job, &ask).await;
    admit_backfill(&node.authority, job, operation, ask.task, decision).await
}

async fn admit_backfill(
    authority: &Authority,
    job: JobId,
    operation: OperationId,
    task: TaskId,
    decision: PlacementDecision,
) -> Result<bool, AuthorityError> {
    if decision.chosen.is_none() {
        return Ok(false);
    }
    // A connected-only round can miss the original runner. If admission
    // filters every new peer, leave the create untouched for a later arrival.
    let placed = match authority
        .observe_requiring_grant(
            job,
            Observation::Placed {
                operation,
                task,
                decision,
            },
        )
        .await
    {
        Ok(placed) => placed,
        Err(error) if error.no_runner_grant() => return Ok(false),
        Err(error) => return Err(error),
    };
    tracing::info!(%job, %operation, chosen = ?recorded_choice(&placed).map(|id| id.to_string()), "backfilled waiting create");
    Ok(true)
}

/// One pass over the journal: grants are launched first, so an
/// instruction for an attempt finds it on its node, then each accepted
/// effect is dispatched, then each continue whose cut has come is
/// placed, and the grants those made are launched.
#[cfg(test)]
async fn pass(authority: &Authority, link: &dyn Link, seen: &mut Seen) {
    pass_with_pool(authority, link, seen, None).await;
    while let Some(answer) = seen.stops.join_next_with_id().await {
        stop_answered(authority, seen, answer).await;
    }
}

async fn pass_with_pool(
    authority: &Authority,
    link: &dyn Link,
    seen: &mut Seen,
    pool: Option<&Pool>,
) {
    seen.deferred.clear();
    seen.unheard.clear();
    launch_grants(authority, link, seen).await;
    resend(authority, link, seen).await;
    match authority.pending().await {
        Ok(effects) => {
            seen.capacity_waiters.clear();
            seen.begin_pass(&effects);
            // Once SQLite rejects a pinned create at capacity, a later create
            // for that same pin cannot use a fallback. Do not ask every peer
            // again in this pass. Releasing capacity commits to the journal
            // and wakes a new pass, even if it happens during this one.
            let mut full_pins = HashSet::new();
            let mut slots = batch::Slots::default();
            for effect in effects {
                let outcome = match effect.kind {
                    CommandKind::CreateJob | CommandKind::Recover => {
                        let key = (effect.job, effect.operation);
                        if effect
                            .create_pin
                            .is_some_and(|pin| full_pins.contains(&pin))
                            || seen.failed.contains(&key)
                            || seen.waits(key)
                        {
                            continue;
                        }
                        seen.probe_again.remove(&key);
                        let placed = if effect.kind == CommandKind::Recover {
                            place_failover(authority, link, &effect, pool).await
                        } else {
                            place_create(
                                authority,
                                link,
                                &effect,
                                pool,
                                &mut seen.overflow_wait,
                                &mut slots,
                            )
                            .await
                        };
                        if matches!(&placed, Ok(PlacementProgress::PendingWorker)) {
                            seen.probe_again.insert(key, Instant::now() + RETRY);
                            continue;
                        }
                        if matches!(&placed, Ok(PlacementProgress::NoMachine)) {
                            seen.probe_again.insert(key, Instant::now() + LOAD_RETRY);
                            continue;
                        }
                        if let Err(error) = &placed {
                            if error.runner_probe_deferred() {
                                seen.probe_again.insert(key, Instant::now() + RETRY);
                                tracing::info!(job = %effect.job, operation = %effect.operation,
                                    "managed placement deferred for a fresh configured runner probe");
                                continue;
                            }
                            if error.runner_capacity() {
                                seen.cooling |= authority.narrowed_by_load(error);
                                // Never coalesce a pool actuator: it also owns lease upkeep.
                                if let AuthorityError::Commit(
                                    fabric_journal::CommitError::RunnerCapacity { node, .. },
                                ) = error
                                    && effect.create_pin == Some(*node)
                                    && !pool.is_some_and(|pool| pool.contains(*node))
                                {
                                    full_pins.insert(*node);
                                }
                                // The operation remains accepted. A later commit wakes dispatch.

                                // An idle peer may arrive before any other journal write.
                                if effect.kind == CommandKind::CreateJob {
                                    seen.capacity_waiters.push(key);
                                }
                                tracing::info!(job = %effect.job, operation = %effect.operation,
                                    "managed placement deferred at runner capacity");
                                continue;
                            }
                            seen.failed.insert((effect.job, effect.operation));
                        }
                        if let Ok(placement) = &placed {
                            launch_local(authority, link, seen, effect.job, placement).await;
                        }
                        placed.map(|_| ())
                    }
                    CommandKind::Checkpoint
                    | CommandKind::Continue
                    | CommandKind::CancelJob
                    | CommandKind::CancelTask
                    | CommandKind::RegisterTask => {
                        dispatch_effect(authority, link, seen, &effect).await
                    }
                    _ => Ok(()),
                };
                if let Err(e) = outcome {
                    tracing::warn!(job = %effect.job, operation = %effect.operation, kind = effect.kind.name(), error = %e, "an effect was not dispatched");
                }
            }
        }
        Err(e) => {
            seen.back_off_pending_read();
            tracing::warn!(error = %e, "the pending effects could not be read");
        }
    }
    place_cut_continues(authority, link, seen).await;
    launch_grants(authority, link, seen).await;
    // An answer is good for one pass. A peer still waited for is asked anew.
    seen.answered.clear();
}

impl Seen {
    /// Whether it is too early to ask the machines for this create again.
    fn waits(&self, key: (JobId, OperationId)) -> bool {
        self.probe_again
            .get(&key)
            .is_some_and(|next| Instant::now() < *next)
    }

    fn back_off_pending_read(&mut self) {
        // A failed read did not consume due probes. Avoid a hot loop on their old deadlines.
        let next = Instant::now() + RETRY;
        if let Some(at) = &mut self.overflow_wait.wake {
            *at = (*at).max(next);
        }
        for retry_at in self.probe_again.values_mut() {
            *retry_at = (*retry_at).max(next);
        }
    }

    fn begin_pass(&mut self, effects: &[PendingEffect]) {
        self.overflow_wait.wake = None;
        self.overflow_wait.waiting.clear();
        if !self.probe_again.is_empty() || !self.overflow_wait.deadlines.is_empty() {
            let pending: HashSet<_> = effects
                .iter()
                .map(|effect| (effect.job, effect.operation))
                .collect();
            self.probe_again
                .retain(|effect, _| pending.contains(effect));
            self.overflow_wait
                .deadlines
                .retain(|effect, _| pending.contains(effect));
        }
    }
}

#[derive(Debug, Default)]
struct OverflowWait {
    deadlines: HashMap<(JobId, OperationId), Instant>,
    waiting: Vec<(JobId, OperationId)>,
    wake: Option<Instant>,
}

#[test]
fn explicit_policy_does_not_contribute_to_or_expire_on_pool_bursts() {
    let mut wait = OverflowWait::default();
    let now = Instant::now();
    let key = |n| (JobId::from_bytes([n; 16]), OperationId::from_bytes([n; 16]));
    let grace = Duration::from_secs(10);
    assert!(wait.defer(key(1), grace, None, now));
    assert!(wait.defer(key(2), grace, Some(2), now));
    assert_eq!(wait.wake, Some(now + grace));
    assert!(wait.defer(key(3), grace, Some(2), now));
    assert_eq!(wait.deadlines[&key(2)], now);
    assert_eq!(wait.deadlines[&key(1)], now + grace);
}

impl OverflowWait {
    // Count only eligible jobs denied a steady grant in this pass. On a
    // burst, wake dispatch immediately and try again in journal order.
    // A restart can extend a grace period but cannot renew a paid lease.
    fn defer(
        &mut self,
        key: (JobId, OperationId),
        grace: Duration,
        burst: Option<usize>,
        now: Instant,
    ) -> bool {
        let deadline = *self.deadlines.entry(key).or_insert(now + grace);
        if deadline <= now {
            return false;
        }
        if burst.is_some() {
            self.waiting.push(key);
        }
        if let Some(limit) = burst
            && self.waiting.len() >= limit
        {
            if self.waiting.len() == limit {
                for &waiting in &self.waiting {
                    self.deadlines.insert(waiting, now);
                }
                self.wake = Some(now);
            } else {
                self.deadlines.insert(key, now);
            }
        } else {
            self.wake = Some(self.wake.map_or(deadline, |at| at.min(deadline)));
        }
        true
    }

    fn after_reservation(
        &mut self,
        effect: &PendingEffect,
        pool: &Pool,
        automatic: bool,
    ) -> PlacementProgress {
        if automatic
            && pool.requires_forecast()
            && pool.assigned(effect.job, effect.operation).is_none()
        {
            // A refreshed estimate need not change the journal. A steady
            // slot that opens first should still wake us immediately.
            let at = Instant::now() + RETRY;
            self.wake = Some(self.wake.map_or(at, |wake| wake.min(at)));
            return PlacementProgress::WaitingForSteady;
        }
        PlacementProgress::PendingWorker
    }
}

enum PlacementProgress {
    Settled,
    Granted(NodeId, AttemptId),
    WaitingForSteady,
    PendingWorker,
    /// No other machine can take a lost job yet; it is asked for again.
    NoMachine,
}

fn committed_placement(
    job: JobId,
    slots: &mut batch::Slots,
    transition: &Transition,
) -> PlacementProgress {
    slots.committed(transition);
    tracing::info!(%job, chosen = ?recorded_choice(transition).map(|n| n.to_string()), "placed");
    transition
        .events
        .iter()
        .find_map(|event| match event {
            ManagedEvent::AttemptGranted {
                attempt,
                resource: ResourceRef::Node { node },
                ..
            } => Some(PlacementProgress::Granted(*node, *attempt)),
            _ => None,
        })
        .unwrap_or(PlacementProgress::Settled)
}

/// A worker may come online asynchronously. An answered probe that
/// failed a requirement is not a request to create a replacement.
fn needs_capsule_worker(decision: &PlacementDecision, node: NodeId) -> bool {
    decision.chosen.is_none()
        && decision
            .candidates
            .iter()
            .find(|candidate| candidate.node == node)
            .is_none_or(|candidate| {
                matches!(&candidate.verdict, Verdict::Excluded { reasons }
                if !reasons.is_empty() && reasons.iter().all(|reason|
                    matches!(reason, Exclusion::NoAnswer { .. } | Exclusion::Stale { .. })))
            })
}

/// Recognize only the exact owner CLI key, never a facade namespace.
fn manifest_fleet_key(key: &str) -> bool {
    let Some((digest, index)) = key
        .strip_prefix("managed-fleet-v1:")
        .and_then(|s| s.split_once(':'))
    else {
        return false;
    };
    digest
        .parse::<ChunkId>()
        .is_ok_and(|id| id.to_string() == digest)
        && index
            .parse::<usize>()
            .is_ok_and(|n| n < 1000 && n.to_string() == index)
}

/// Recheck at dispatch too. An operator can remove a route between
/// admission and a restart. Never fall back to an ordinary unleased peer.
pub(crate) fn check_fleet_route(
    key: &str,
    policy: &fabric_core::managed::JobPolicy,
    intent: &fabric_core::managed::Intent,
    source: &fabric_core::managed::SourceBinding,
    pool: Option<&Pool>,
) -> Result<(), &'static str> {
    if intent
        .acceptance
        .iter()
        .any(|entry| entry.starts_with(DIRECT_CAPSULE_AUTO))
    {
        let auto = AutomaticPlacement::from_create(key, policy, intent, source)
            .ok_or("automatic placement requires an owner Codex snapshot, one model, one primary and replay consent")?;
        if intent
            .acceptance
            .first()
            .and_then(|entry| entry.strip_prefix(DIRECT_CODEX_MODEL))
            .is_none_or(|name| fabric_harness::ModelName::parse(name).is_err())
        {
            return Err("automatic placement requires a valid Codex model");
        }
        return pool.filter(|p| p.permits_primary_overflow(auto.primary, policy.placement.disk_bytes))
            .map(|_| ())
            .ok_or("automatic placement requires the approved primary in a compatible Capsule overflow pool");
    }
    if policy.recovery != RecoveryPolicy::RestartFromAcknowledged
        || !(manifest_fleet_key(key) || direct_fleet_key(key))
    {
        return Ok(());
    }
    // A missing pin alone must never turn a fixed route into overflow.
    if policy.placement.pin.is_none() && direct_fleet_key(key) {
        return Err("direct fleet recovery requires a pinned Capsule primary");
    }
    let configured = pool.is_some_and(|p| match policy.placement.pin {
        Some(node) => p.has_primary(node),
        None => {
            policy.placement.platform.is_none() && p.permits_overflow(policy.placement.disk_bytes)
        }
    });
    if configured
        && intent.harness == fabric_core::harness::HarnessKind::Codex
        && matches!(source, fabric_core::managed::SourceBinding::Snapshot { .. })
        && policy.secrets.is_empty()
        && policy.export_allowlist.is_empty()
    {
        return Ok(());
    }
    Err(
        "fleet recovery requires a configured Capsule primary or compatible overflow pool and a Codex snapshot without secrets or export exceptions",
    )
}

fn check_pending_route(state: &ManagedState, pool: Option<&Pool>) -> Result<(), AuthorityError> {
    let job = &state.job;
    if let Some(op) = state
        .operations
        .iter()
        .find(|op| op.kind == CommandKind::CreateJob)
    {
        check_fleet_route(op.key.as_str(), &job.policy, &job.intent, &job.source, pool)
            .map_err(|reason| AuthorityError::Unavailable(reason.into()))?;
    }
    Ok(())
}

/// Ordinary fleet entries default to Block. Only an explicitly replayable
/// entry can lease a configured primary and its single replacement.
fn capsule_branch(state: &ManagedState) -> bool {
    state.job.policy.recovery == RecoveryPolicy::RestartFromAcknowledged
        && state.job.policy.secrets.is_empty()
        && state.job.policy.export_allowlist.is_empty()
        && state.operations.iter().any(|operation| {
            operation.kind == CommandKind::CreateJob
                && (operation
                    .key
                    .as_str()
                    .strip_prefix("managed-branch-v1:")
                    .and_then(|key| key.strip_suffix(":b"))
                    .is_some_and(|digest| digest.parse::<ChunkId>().is_ok())
                    || ((manifest_fleet_key(operation.key.as_str())
                        || direct_fleet_key(operation.key.as_str()))
                        && state.job.policy.placement.pin.is_some()
                        && matches!(
                            state.job.source,
                            fabric_core::managed::SourceBinding::Snapshot { .. }
                        )
                        && state.job.intent.harness == fabric_core::harness::HarnessKind::Codex))
        })
}

/// Overflow is a separate owner-only opt-in. Facade keys are prefixed
/// with the authenticated principal, so a remote caller cannot opt in.
/// A route has a declared Codex and disk profile; stricter placement
/// contracts stay on the ordinary pool until advertised by the operator.
fn overflow_job(state: &ManagedState) -> bool {
    let job = &state.job;
    job.policy.placement.pin.is_none()
        && job.policy.placement.platform.is_none()
        && job.policy.recovery == RecoveryPolicy::RestartFromAcknowledged
        && job.policy.secrets.is_empty()
        && job.policy.export_allowlist.is_empty()
        && matches!(
            job.source,
            fabric_core::managed::SourceBinding::Snapshot { .. }
        )
        && job.intent.harness == fabric_core::harness::HarnessKind::Codex
        && state.operations.iter().any(|operation| {
            operation.kind == CommandKind::CreateJob
                && (manifest_fleet_key(operation.key.as_str())
                    || operation
                        .key
                        .as_str()
                        .strip_prefix("capsule-overflow-v1:")
                        .is_some_and(|key| !key.is_empty()))
        })
}

/// Speculative checkpoint transfer only follows the same route as failover.
pub(crate) fn prefetch_replacement(
    state: &ManagedState,
    source: &Attempt,
    pool: &Pool,
) -> Option<NodeId> {
    let ResourceRef::Node { node } = source.resource;
    let pin = state.job.policy.placement.pin;
    let pinned = pin == Some(node) && capsule_branch(state);
    let overflow = overflow_job(state)
        && *state.task_harness(source.task) == fabric_core::harness::HarnessKind::Codex
        && pool.overflow_primary(node)
        && pool.permits_overflow(state.job.policy.placement.disk_bytes);
    if !(pinned || overflow) || !pool.owns(node, source.job, source.granted_by) {
        return None;
    }
    pool.replacement(node, node)
        .filter(|&target| pool.is_prewarmed(target))
}

/// A pool identity outside the configured resource policy can never become
/// usable by waiting or by paying to start its worker.
async fn park_route(
    authority: &Authority,
    effect: &PendingEffect,
    ask: &PlacementAsk,
    node: NodeId,
    reason: Exclusion,
) -> Result<PlacementProgress, AuthorityError> {
    let decision = PlacementDecision {
        kind: ask.kind,
        decided_at_ms: crate::clock::now_ms(),
        candidates: vec![Candidate {
            node,
            verdict: Verdict::Excluded {
                reasons: vec![reason],
            },
        }],
        chosen: None,
    };
    authority
        .observe_authority(
            effect.job,
            Observation::Placed {
                operation: effect.operation,
                task: ask.task,
                decision,
            },
        )
        .await?;
    Ok(PlacementProgress::Settled)
}

fn record_overflow_exclusions(
    authority: &Authority,
    primaries: &[NodeId],
    job: &fabric_core::managed::ManagedJob,
    decision: &mut PlacementDecision,
) {
    // Preserve static exclusions even for offline identities. A final
    // ordinary admission still waits if a steady runner is merely full.
    for &node in primaries {
        if let Some(reason) = authority.empty_exclusion(node, job) {
            if let Some(candidate) = decision.candidates.iter_mut().find(|c| c.node == node) {
                if let Verdict::Excluded { reasons } = &mut candidate.verdict {
                    reasons.push(reason);
                }
            } else {
                decision.candidates.push(Candidate {
                    node,
                    verdict: Verdict::Excluded {
                        reasons: vec![reason],
                    },
                });
            }
        }
    }
}

async fn probe_create(
    link: &dyn Link,
    job: &fabric_core::managed::ManagedJob,
    ask: &PlacementAsk,
    slots: &mut batch::Slots,
) -> PlacementDecision {
    crate::faults::hit(crate::faults::Point::BeforePlacement).await;
    if job.policy.placement.pin.is_none() && ask.capsule_lease.is_none() {
        link.place_in_batch(job, ask, slots).await
    } else {
        *slots = batch::Slots::default();
        link.place(job, ask).await
    }
}

async fn defer_create(
    authority: &Authority,
    pool: &Pool,
    automatic: Option<AutomaticPlacement>,
    job: &fabric_core::managed::ManagedJob,
    decision: &PlacementDecision,
    wait: &mut OverflowWait,
    effect: &PendingEffect,
) -> Result<bool, AuthorityError> {
    let primaries = automatic.as_ref().map_or_else(
        || pool.overflow_primaries(),
        |auto| std::slice::from_ref(&auto.primary),
    );
    if primaries
        .iter()
        .any(|&node| authority.empty_exclusion(node, job).is_none())
    {
        let key = (effect.job, effect.operation);
        let grace = if wait.deadlines.contains_key(&key) {
            Duration::ZERO
        } else {
            policy::grace(
                authority,
                pool,
                automatic,
                job.intent.acceptance.first(),
                decision,
            )
            .await?
        };
        let burst = if automatic.is_some_and(|a| a.policy.is_some()) {
            None
        } else {
            pool.burst_at()
        };
        if wait.defer(key, grace, burst, Instant::now()) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Places `effect`'s create once and records the decision.
async fn place_create(
    authority: &Authority,
    link: &dyn Link,
    effect: &PendingEffect,
    pool: Option<&Pool>,
    wait: &mut OverflowWait,
    slots: &mut batch::Slots,
) -> Result<PlacementProgress, AuthorityError> {
    let Some(state) = authority.job(effect.job).await? else {
        return Ok(PlacementProgress::Settled);
    };
    check_pending_route(&state, pool)?;
    let Some(mut ask) = PlacementAsk::initial(&state.job) else {
        return Ok(PlacementProgress::Settled);
    };
    let task = ask.task;
    let automatic = state.automatic_placement();
    let overflow = pool.filter(|pool| {
        automatic.is_some()
            || (pool.permits_overflow(state.job.policy.placement.disk_bytes)
                && overflow_job(&state))
    });
    let assigned = overflow.and_then(|pool| pool.assigned(effect.job, effect.operation));
    let cloud = pool
        .zip(state.job.policy.placement.pin)
        .filter(|(pool, pin)| pool.has_primary(*pin) && capsule_branch(&state))
        .or_else(|| overflow.zip(assigned));
    let mut job = &state.job;
    let mut pinned;
    if let Some((_, pin)) = cloud {
        if let Some(reason) = authority.empty_exclusion(pin, job) {
            return park_route(authority, effect, &ask, pin, reason).await;
        }
        if !authority.runner_available_for(pin, effect.job).await? {
            return Ok(PlacementProgress::PendingWorker);
        }
    }
    if let Some((pool, pin)) = cloud
        && pool.ensure_for(pin, &state, effect.operation)
    {
        if !pool.owns(pin, effect.job, effect.operation) {
            return Ok(PlacementProgress::PendingWorker);
        }
        pinned = job.clone();
        pinned.policy.placement.pin = Some(pin);
        job = &pinned;
        ask.capsule_lease = Some((pin, effect.operation));
    }
    let mut decision = probe_create(link, job, &ask, slots).await;
    if let Some((pin, _)) = ask.capsule_lease
        && needs_capsule_worker(&decision, pin)
    {
        return Ok(PlacementProgress::PendingWorker);
    }
    if let Some(pool) = overflow.filter(|_| assigned.is_none()) {
        // Only the writer can determine if the steady choice survived
        // admission. Do not commit a park before trying the owner's pool.
        if decision.chosen.is_some() {
            let result = authority
                .observe_requiring_grant(
                    effect.job,
                    Observation::Placed {
                        operation: effect.operation,
                        task,
                        decision: decision.clone(),
                    },
                )
                .await;
            match result {
                Ok(placed) => {
                    return Ok(committed_placement(effect.job, slots, &placed));
                }
                Err(error) if error.no_runner_grant() || error.runner_capacity() => {}
                Err(error) => return Err(error),
            }
        }
        if pool.batch_spent(&state) {
            tracing::warn!(job = %effect.job, "Capsule batch start limit exhausted, only steady capacity remains");
        } else {
            if defer_create(authority, pool, automatic, job, &decision, wait, effect).await? {
                return Ok(PlacementProgress::WaitingForSteady);
            }
            if pool.reserve_overflow(authority, effect, &state).await? {
                return Ok(wait.after_reservation(effect, pool, automatic.is_some()));
            }
        }
        let primaries = automatic.as_ref().map_or_else(
            || pool.overflow_primaries(),
            |auto| std::slice::from_ref(&auto.primary),
        );
        record_overflow_exclusions(authority, primaries, job, &mut decision);
    }
    let placed = authority
        .observe_authority(
            effect.job,
            Observation::Placed {
                operation: effect.operation,
                task,
                decision,
            },
        )
        .await?;
    Ok(committed_placement(effect.job, slots, &placed))
}

/// Finds the replacement this job can actually use under the owner route.
pub(crate) fn capsule_replacement(
    pool: &Pool,
    state: &ManagedState,
    task: TaskId,
    lost: NodeId,
) -> Option<NodeId> {
    // The automatic grant never approves a second Capsule node, even a warm spare.
    if state.automatic_placement().is_some() {
        return None;
    }
    let policy = &state.job.policy.placement;
    let dynamic = overflow_job(state)
        && *state.task_harness(task) == fabric_core::harness::HarnessKind::Codex
        && pool.overflow_primary(lost)
        && pool.permits_overflow(policy.disk_bytes);
    if !dynamic && !capsule_branch(state) {
        return None;
    }
    let primary = policy.pin.or_else(|| dynamic.then_some(lost))?;
    pool.replacement(primary, lost)
}

/// An early fence can grant a configured warm spare while the old VM
/// is still charged to its lease. Cold replacements still require release.
async fn replacement_allowed(
    pool: &Pool,
    authority: &Authority,
    state: &ManagedState,
    task: TaskId,
    lost: NodeId,
    replacement: NodeId,
) -> Result<bool, AuthorityError> {
    if pool.released(lost, state.job.id) {
        return Ok(true);
    }
    if !pool.prestop_model_fence() || !pool.is_prewarmed(replacement) {
        return Ok(false);
    }
    let Some(old) = state.attempts.iter().find(|attempt| {
        attempt.task == task
            && attempt.generation == state.job.generation
            && attempt.resource == (ResourceRef::Node { node: lost })
            && matches!(attempt.status, AttemptStatus::Superseded { by: None })
    }) else {
        return Ok(false);
    };
    authority.runner_model_fenced(old.id).await
}

/// Places `effect`'s recover once as a failover (ADR 0028) and records the
/// decision: the M5 placement with the superseded attempt's node named as
/// the current placement, not healthy, so it is excluded whatever it
/// answers, and the acknowledged checkpoint as the snapshot to start
/// from. The domain grants from that checkpoint, or the job parks with
/// every exclusion recorded; the grant is then launched like any other.
async fn place_failover(
    authority: &Authority,
    link: &dyn Link,
    effect: &PendingEffect,
    pool: Option<&Pool>,
) -> Result<PlacementProgress, AuthorityError> {
    let preflight = Instant::now();
    let Some(state) = authority.job(effect.job).await? else {
        return Ok(PlacementProgress::Settled);
    };
    check_pending_route(&state, pool)?;
    let Some(EffectRequest::Recover { task, from, lost }) =
        state.request(effect.operation).cloned()
    else {
        return Ok(PlacementProgress::Settled);
    };
    let tried = limited_nodes(authority, effect.job, task).await?;
    let replaced = state
        .attempts
        .iter()
        .filter(|a| a.task == task)
        .max_by_key(|a| a.generation)
        .map(|a| a.id);
    let kind = replacement_kind(authority, replaced).await?;
    let mut ask = failover_ask(kind, task, lost, from, tried);
    // The original approval includes the steady pool. After a burst wait for
    // durable release before probing it. With no Capsule lease or spare in
    // this ask, placement excludes every pool identity, including warm ones.
    if state
        .automatic_placement()
        .is_some_and(|auto| lost == auto.primary)
        && !pool.is_some_and(|pool| pool.released(lost, effect.job))
    {
        return Ok(PlacementProgress::PendingWorker);
    }
    let mut job = state.job.clone();
    job.intent.harness = state.task_harness(task).clone();
    if let Some((pool, replacement)) =
        pool.and_then(|pool| capsule_replacement(pool, &state, task, lost).map(|node| (pool, node)))
    {
        if let Some(reason) = authority.empty_exclusion(replacement, &state.job) {
            return park_route(authority, effect, &ask, replacement, reason).await;
        }
        if !authority
            .runner_available_for(replacement, effect.job)
            .await?
            || !replacement_allowed(pool, authority, &state, task, lost, replacement).await?
        {
            return Ok(PlacementProgress::PendingWorker);
        }
        job.policy.placement.pin = Some(replacement);
        if pool.is_prewarmed(replacement) {
            ask.prewarmed_replacement = Some(replacement);
        } else if pool.ensure_for(replacement, &state, effect.operation) {
            if !pool.owns(replacement, effect.job, effect.operation) {
                return Ok(PlacementProgress::PendingWorker);
            }
            ask.capsule_lease = Some((replacement, effect.operation));
        }
    }
    let preflight_us = preflight.elapsed().as_micros();
    let probe = Instant::now();
    let decision = link.place(&job, &ask).await;
    let probe_us = probe.elapsed().as_micros();
    if let Some(node) = ask
        .prewarmed_replacement
        .or(ask.capsule_lease.map(|(node, _)| node))
        && needs_capsule_worker(&decision, node)
    {
        return Ok(PlacementProgress::PendingWorker);
    }
    if decision.chosen.is_none() && state.job.policy.recovery == RecoveryPolicy::RestartFromSource {
        let ended = authority
            .job(effect.job)
            .await?
            .is_none_or(|now| now.job.state != fabric_core::managed::JobState::Active);
        if ended {
            // Cancelled while it waited: stop asking for a machine.
            return Ok(PlacementProgress::Settled);
        }
        // Parking would end the only recovery this job gets. It waits, and
        // starts again on the first other machine that can run it.
        return Ok(PlacementProgress::NoMachine);
    }
    let commit = Instant::now();
    let placed = authority
        .observe_authority(
            effect.job,
            Observation::Placed {
                operation: effect.operation,
                task,
                decision,
            },
        )
        .await?;
    tracing::info!(
        job = %effect.job,
        operation = %effect.operation,
        lost = %lost,
        chosen = ?recorded_choice(&placed).map(|n| n.to_string()),
        preflight_us,
        probe_us,
        commit_us = commit.elapsed().as_micros(),
        "failover placed"
    );
    Ok(PlacementProgress::Settled)
}

/// Why `attempt` is replaced: its machine was lost, or the machine that
/// managed it was, and then its own may take it again (ADR 0037).
async fn replacement_kind(
    authority: &Authority,
    attempt: Option<AttemptId>,
) -> Result<PlacementKind, AuthorityError> {
    let Some(attempt) = attempt else {
        return Ok(PlacementKind::Failover);
    };
    let handed_over = authority
        .read_journal(move |journal| match journal {
            Some(journal) => Ok(journal.handed_over(attempt)?),
            None => Ok(false),
        })
        .await?;
    Ok(if handed_over {
        PlacementKind::TakenOver
    } else {
        PlacementKind::Failover
    })
}

fn failover_ask(
    kind: PlacementKind,
    task: TaskId,
    lost: NodeId,
    from: SnapshotId,
    tried: Vec<NodeId>,
) -> PlacementAsk {
    PlacementAsk {
        task,
        kind,
        required_layout: None,
        current: Some(CurrentPlacement {
            node: lost,
            healthy: kind == PlacementKind::TakenOver,
        }),
        snapshot: Some(from),
        capsule_lease: None,
        prewarmed_replacement: None,
        tried,
    }
}

/// Which of `waiting` a machine other than the lost one could take now. It
/// grants nothing: the restart that follows is placed on its own.
pub(crate) async fn replaceable(node: Arc<Node>, waiting: Vec<Replaceable>) -> HashSet<AttemptId> {
    let link = NodeLink(Arc::clone(&node));
    replaceable_over(&node.authority, &link, waiting).await
}

async fn replaceable_over(
    authority: &Authority,
    link: &dyn Link,
    waiting: Vec<Replaceable>,
) -> HashSet<AttemptId> {
    let mut ready = HashSet::new();
    for lost in waiting {
        let state = match authority.job(lost.job).await {
            Ok(Some(state)) => state,
            Ok(None) => continue,
            Err(error) => {
                tracing::warn!(job = %lost.job, %error, "could not look for another machine");
                continue;
            }
        };
        match takeable(authority, link, &state, &lost).await {
            Ok(true) => {
                ready.insert(lost.attempt);
            }
            Ok(false) => {}
            Err(error) => {
                tracing::warn!(job = %lost.job, %error, "could not look for another machine");
            }
        }
    }
    ready
}

/// Whether a machine other than the lost one, and than those where this
/// task already met a usage limit, could take it now.
async fn takeable(
    authority: &Authority,
    link: &dyn Link,
    state: &ManagedState,
    lost: &Replaceable,
) -> Result<bool, AuthorityError> {
    let tried = limited_nodes(authority, lost.job, lost.task).await?;
    let mut job = state.job.clone();
    job.intent.harness = state.task_harness(lost.task).clone();
    let kind = replacement_kind(authority, Some(lost.attempt)).await?;
    let ask = failover_ask(kind, lost.task, lost.lost, lost.from, tried);
    Ok(link.place(&job, &ask).await.chosen.is_some())
}

/// The nodes where an attempt of `task` ended at a usage limit, as the
/// receipts in the journal say.
async fn limited_nodes(
    authority: &Authority,
    job: JobId,
    task: TaskId,
) -> Result<Vec<NodeId>, AuthorityError> {
    authority
        .read_journal(move |journal| {
            let Some(journal) = journal else {
                return Ok(Vec::new());
            };
            let Some(state) = journal.job(job)? else {
                return Ok(Vec::new());
            };
            let mut nodes = Vec::new();
            for attempt in state.attempts.iter().filter(|a| a.task == task) {
                if met_usage_limit(&journal.receipts(job, attempt.id)?, task) {
                    let ResourceRef::Node { node } = attempt.resource;
                    nodes.push(node);
                }
            }
            Ok(nodes)
        })
        .await
}

fn met_usage_limit(receipts: &[TaskReceipt], task: TaskId) -> bool {
    receipts.iter().any(|receipt| {
        receipt.task == task
            && matches!(&receipt.status, ReceiptStatus::Blocked { reason }
                if UsageLimit::parse(reason).is_some())
    })
}

/// Before a failed attempt is recorded: a job that may start again from its
/// source, and whose agent met a usage limit on `from`, leaves that machine
/// when another one can take it. Its grant is then superseded, so the fence
/// refuses the failed result. Nothing changes when no other machine can:
/// the failure is recorded, with the limit in its receipt.
pub(crate) async fn leave_limited(
    authority: &Authority,
    link: &dyn Link,
    token: GrantToken,
    from: NodeId,
) -> Result<(), AuthorityError> {
    let Some(state) = authority.job(token.job).await? else {
        return Ok(());
    };
    let SourceBinding::Snapshot { snapshot: source } = state.job.source else {
        return Ok(());
    };
    let Some(attempt) = state.attempt(token.attempt) else {
        return Ok(());
    };
    // A burst worker's replacement waits for the release of its machine,
    // which a usage limit does not bring about.
    if state.job.policy.recovery != RecoveryPolicy::RestartFromSource
        || state.automatic_placement().is_some()
        || attempt.task != state.job.primary
    {
        return Ok(());
    }
    let task = attempt.task;
    let limited = authority
        .read_journal(move |journal| match journal {
            Some(journal) => Ok(met_usage_limit(
                &journal.receipts(token.job, token.attempt)?,
                task,
            )),
            None => Ok(false),
        })
        .await?;
    let lost = Replaceable {
        job: token.job,
        attempt: token.attempt,
        task,
        lost: from,
        from: state.acknowledged().first().map_or(source, |a| a.snapshot),
    };
    if limited && takeable(authority, link, &state, &lost).await? {
        let left = authority.leave_limited(token, from).await?;
        tracing::info!(job = %token.job, attempt = %token.attempt, node = %from, left, "an agent met its usage limit; the job may run on another machine");
    }
    Ok(())
}

/// The committed choice may differ from the first ranked probe.
fn recorded_choice(transition: &Transition) -> Option<NodeId> {
    transition.events.iter().find_map(|event| match event {
        ManagedEvent::PlacementDecided { decision, .. } => decision.chosen,
        _ => None,
    })
}

/// The live attempt of `task`: granted, running or of unknown fate.
fn live_of(state: &ManagedState, task: TaskId) -> Option<&Attempt> {
    state
        .attempts
        .iter()
        .find(|a| a.task == task && a.status.may_run())
}

/// Places a continue of `task` from the task's restart point
/// (`continue_start`): a planned handoff from its last cut, or, when the
/// task's newest attempt was superseded, a failover with that attempt's
/// node excluded, as a recover is. The domain grants from the same point.
/// A continue with no restart point is failed here, as the domain refused it.
async fn place_handoff(
    authority: &Authority,
    link: &dyn Link,
    state: &ManagedState,
    operation: OperationId,
    task: TaskId,
) -> Result<(), AuthorityError> {
    if state
        .operation(operation)
        .is_some_and(|op| op.status == OperationStatus::Dispatched)
        && matches!(
            state.request(operation),
            Some(EffectRequest::ContinueWithHarness { .. })
        )
        && let Some(source) = state
            .attempts
            .iter()
            .rev()
            .find(|attempt| attempt.task == task)
        && !state.portable_cut(operation).is_some_and(|cut| {
            cut.attempt == source.id
                && cut.package.is_some()
                && source.status
                    == AttemptStatus::Checkpointed {
                        snapshot: cut.snapshot,
                    }
        })
    {
        return block_switch(
            authority,
            state.job.id,
            operation,
            source.id,
            "the source ended without releasing the prepared portable cut",
        )
        .await;
    }
    let start = match continue_start(state, task) {
        Ok(start) => start,
        Err(e) => {
            tracing::warn!(job = %state.job.id, %operation, error = %e, "a continue has no restart point; it fails");
            authority
                .mark_authority(state.job.id, operation, OperationMark::Dispatched)
                .await?;
            authority
                .mark_authority(state.job.id, operation, OperationMark::Failed)
                .await?;
            return Ok(());
        }
    };
    if matches!(
        state.request(operation),
        Some(EffectRequest::ContinueWithHarness { .. })
    ) && state.portable_cut(operation).is_none()
        && let Some(previous) = state
            .attempts
            .iter()
            .rev()
            .find(|attempt| attempt.task == task)
        && !can_build_package(authority, state.job.id, previous.id, start.from).await?
    {
        return block_switch(
            authority,
            state.job.id,
            operation,
            previous.id,
            "the restart point does not have a portable work package",
        )
        .await;
    }
    let ask = PlacementAsk {
        task,
        kind: if start.lost.is_some() {
            PlacementKind::Failover
        } else {
            PlacementKind::PlannedHandoff
        },
        required_layout: None,
        current: start.lost.map(|node| CurrentPlacement {
            node,
            healthy: false,
        }),
        snapshot: start.from,
        capsule_lease: None,
        prewarmed_replacement: None,
        tried: Vec::new(),
    };
    let job = continuation_job(state, operation, task);
    let decision = link.place(&job, &ask).await;
    let placed = authority
        .observe_authority(
            state.job.id,
            Observation::Placed {
                operation,
                task,
                decision,
            },
        )
        .await?;
    tracing::info!(job = %state.job.id, chosen = ?recorded_choice(&placed).map(|n| n.to_string()), "continue placed");
    Ok(())
}

fn continuation_job(
    state: &ManagedState,
    operation: OperationId,
    task: TaskId,
) -> fabric_core::managed::ManagedJob {
    let mut job = state.job.clone();
    let (pin, harness) = match state.request(operation) {
        Some(EffectRequest::ContinueWithHarness {
            pin,
            target_harness,
            ..
        }) => (*pin, target_harness),
        Some(EffectRequest::Continue { pin, .. }) => (*pin, state.task_harness(task)),
        _ => (None, state.task_harness(task)),
    };
    job.intent.harness = harness.clone();
    job.policy.placement.pin = pin.or(job.policy.placement.pin);
    job
}

async fn can_build_package(
    authority: &Authority,
    job: JobId,
    attempt: AttemptId,
    snapshot: Option<SnapshotId>,
) -> Result<bool, AuthorityError> {
    authority
        .read_journal(move |journal| {
            let Some(journal) = journal else {
                return Ok(false);
            };
            let Some(state) = journal.job(job)? else {
                return Ok(false);
            };
            match build_for_continue(journal, &state, attempt, snapshot) {
                Ok(_) => Ok(true),
                Err(crate::package::BuildError::Journal(error)) => Err(error.into()),
                Err(error) => {
                    tracing::warn!(%attempt, %error, "continuation work package could not be built");
                    Ok(false)
                }
            }
        })
        .await
}

async fn block_switch(
    authority: &Authority,
    job: JobId,
    operation: OperationId,
    attempt: AttemptId,
    reason: &str,
) -> Result<(), AuthorityError> {
    authority
        .observe_authority(
            job,
            Observation::HarnessSwitchBlocked {
                operation,
                attempt,
                reason: reason.to_owned(),
            },
        )
        .await?;
    Ok(())
}

/// Preflight an explicit live switch while its existing session can still run.
async fn switch_blocker(
    authority: &Authority,
    link: &dyn Link,
    state: &ManagedState,
    operation: OperationId,
    attempt: &Attempt,
) -> Result<Option<&'static str>, AuthorityError> {
    if attempt.status != AttemptStatus::Running {
        return Ok(Some("the source attempt is not confirmed running"));
    }
    let Some(snapshot) = state
        .acknowledged()
        .into_iter()
        .find(|ack| ack.attempt == attempt.id && ack.generation == attempt.generation)
        .map(|ack| ack.snapshot)
    else {
        return Ok(Some(
            "take a managed checkpoint and wait for acknowledgement before switching",
        ));
    };
    if !can_build_package(authority, state.job.id, attempt.id, Some(snapshot)).await? {
        return Ok(Some(
            "the acknowledged checkpoint does not have a portable work package",
        ));
    }
    let ask = PlacementAsk {
        task: attempt.task,
        kind: PlacementKind::PlannedHandoff,
        required_layout: None,
        current: None,
        snapshot: Some(snapshot),
        capsule_lease: None,
        prewarmed_replacement: None,
        tried: Vec::new(),
    };
    let job = continuation_job(state, operation, attempt.task);
    Ok(link
        .place(&job, &ask)
        .await
        .chosen
        .is_none()
        .then_some("no eligible node advertises the target harness"))
}

/// Every continue that is dispatched, whose attempt has ended at its cut
/// and that granted nothing yet, placed once per process.
async fn place_cut_continues(authority: &Authority, link: &dyn Link, seen: &mut Seen) {
    // Preemption still needs all beneficiaries when a cut is pending.
    let jobs = match authority
        .read_journal(|journal| {
            if let Some(journal) = journal
                && journal.has_unplaced_continues()?
            {
                return crate::authority::job_states(journal, journal.jobs()?);
            }
            Ok(Vec::new())
        })
        .await
    {
        Ok(jobs) => jobs,
        Err(e) => {
            tracing::warn!(error = %e, "the jobs could not be read");
            return;
        }
    };
    for state in &jobs {
        for op in &state.operations {
            if op.kind != CommandKind::Continue
                || op.status != OperationStatus::Dispatched
                || state.attempts.iter().any(|a| a.granted_by == op.id)
                || seen.placed.contains(&(state.job.id, op.id))
            {
                continue;
            }
            let Some((task, _)) = state.request(op.id).and_then(EffectRequest::continuation) else {
                continue;
            };
            if live_of(state, task).is_some()
                || crate::authority::preemption::waiting(state, op, &jobs)
            {
                continue;
            }
            if let Err(e) = place_handoff(authority, link, state, op.id, task).await {
                if e.runner_capacity() {
                    seen.cooling |= authority.narrowed_by_load(&e);
                    continue;
                }
                tracing::warn!(job = %state.job.id, operation = %op.id, error = %e, "a continue was not placed");
            }
            seen.placed.insert((state.job.id, op.id));
        }
    }
}

/// The attempt an accepted effect is for and what it is told; `None`
/// when the attempt has ended since, or for a continue with none live.
fn instruction_for(
    state: &ManagedState,
    operation: OperationId,
    request: &EffectRequest,
) -> Option<(AttemptId, Instruction)> {
    let stop = |reason: &String| Instruction::Stop {
        reason: reason.clone(),
    };
    match request {
        EffectRequest::Checkpoint { attempt } => state
            .attempt(*attempt)
            .filter(|a| a.status.may_run())
            .map(|a| {
                (
                    a.id,
                    Instruction::Checkpoint {
                        then: AfterCut::Resume,
                    },
                )
            }),
        EffectRequest::Continue { task, .. } => live_of(state, *task).map(|a| {
            (
                a.id,
                Instruction::Checkpoint {
                    then: if state.operation(operation).is_some_and(|op| {
                        op.key
                            .as_str()
                            .starts_with(crate::authority::preemption::PREFIX)
                    }) {
                        AfterCut::PrepareNative
                    } else {
                        AfterCut::End
                    },
                },
            )
        }),
        EffectRequest::ContinueWithHarness { task, .. } => live_of(state, *task).map(|a| {
            (
                a.id,
                Instruction::Checkpoint {
                    then: AfterCut::PreparePortable { operation },
                },
            )
        }),
        EffectRequest::CancelJob { reason } => state.live_attempt().map(|a| (a.id, stop(reason))),
        EffectRequest::CancelTask { task, reason } => {
            live_of(state, *task).map(|a| (a.id, stop(reason)))
        }
        // A recover is placed, never instructed: its old attempt's grant
        // is already taken (`place_failover`).
        EffectRequest::Recover { .. } => None,
        EffectRequest::Spawn { task } => {
            let child = state.task(*task)?;
            let program = child.program.clone()?;
            let parent = child.parent?;
            state
                .attempts
                .iter()
                .find(|a| {
                    a.task == parent
                        && matches!(a.status, AttemptStatus::Granted | AttemptStatus::Running)
                })
                .map(|a| {
                    (
                        a.id,
                        Instruction::Spawn(TaskLaunch {
                            task: child.id,
                            class: child.class,
                            program,
                        }),
                    )
                })
        }
    }
}

/// Dispatches one accepted M5 command: marks it `Dispatched`, then sends
/// its instruction to the node of the attempt it is for. A continue with
/// no live attempt is placed instead; an effect whose attempt has ended
/// since fails. A refusal fails the command; a node that could not be
/// reached leaves it `Unknown`, since the node may have taken it.
async fn dispatch_effect(
    authority: &Authority,
    link: &dyn Link,
    seen: &mut Seen,
    effect: &PendingEffect,
) -> Result<(), AuthorityError> {
    // A node hears of a stop first, then of what came after it.
    if seen.stopping.values().any(|(key, ..)| key.0 == effect.job) {
        return Ok(());
    }
    let Some(state) = authority.job(effect.job).await? else {
        return Ok(());
    };
    let Some(request) = state.request(effect.operation).cloned() else {
        return Ok(());
    };
    let obsolete = effect.kind == CommandKind::Continue
        && crate::authority::preemption::stale(authority, &state, effect).await?;
    let Some((attempt, instruction)) =
        instruction_for(&state, effect.operation, &request).filter(|_| !obsolete)
    else {
        if !obsolete && let Some((task, _)) = request.continuation() {
            seen.placed.insert((effect.job, effect.operation));
            return place_handoff(authority, link, &state, effect.operation, task).await;
        }
        authority
            .mark_authority(effect.job, effect.operation, OperationMark::Dispatched)
            .await?;
        authority
            .mark_authority(effect.job, effect.operation, OperationMark::Failed)
            .await?;
        return Ok(());
    };
    let (Some(token), Some(found)) = (token_of(&state, attempt), state.attempt(attempt)) else {
        return Ok(());
    };
    if matches!(request, EffectRequest::ContinueWithHarness { .. }) {
        if !matches!(
            instruction,
            Instruction::Checkpoint { then: AfterCut::PreparePortable { operation } }
                if operation == effect.operation
        ) {
            return block_switch(
                authority,
                effect.job,
                effect.operation,
                attempt,
                "the runner must hold the exact portable checkpoint before releasing a live source",
            )
            .await;
        }
        if let Some(reason) =
            switch_blocker(authority, link, &state, effect.operation, found).await?
        {
            return block_switch(authority, effect.job, effect.operation, attempt, reason).await;
        }
    }
    let ResourceRef::Node { node: target } = found.resource;
    authority
        .mark_authority(effect.job, effect.operation, OperationMark::Dispatched)
        .await?;
    instruct(
        authority,
        link,
        seen,
        (effect.job, effect.operation),
        &request,
        (target, token),
        instruction,
    )
    .await
}

/// Sends `instruction` for the dispatched operation `key` and acts on the
/// answer. A stop is sent beside the loop, so a node that does not answer
/// holds up no other job, and `stop_answered` takes its answer.
async fn instruct(
    authority: &Authority,
    link: &dyn Link,
    seen: &mut Seen,
    key: (JobId, OperationId),
    request: &EffectRequest,
    (target, token): (NodeId, Token),
    instruction: Instruction,
) -> Result<(), AuthorityError> {
    let spawn = matches!(request, EffectRequest::Spawn { .. });
    let sent = link.instruct(target, token, instruction);
    if matches!(
        request,
        EffectRequest::CancelJob { .. } | EffectRequest::CancelTask { .. }
    ) {
        seen.unreached.remove(&key);
        let task = seen.stops.spawn(sent).id();
        seen.stopping.insert(task, (key, target, token));
        return Ok(());
    }
    answered(authority, seen, key, (spawn, false), token, sent.await).await
}

/// Acts on the answer to a stop. A send that panicked did not reach the node.
async fn stop_answered(authority: &Authority, seen: &mut Seen, answer: StopAnswer) {
    let (task, answer) = match answer {
        Ok((task, answer)) => (task, Ok(answer)),
        Err(panicked) => (panicked.id(), Err(panicked.to_string())),
    };
    let Some((key, peer, token)) = seen.stopping.remove(&task) else {
        return;
    };
    let answer = answer.unwrap_or_else(|reason| Err(NodeError::Unreachable { peer, reason }));
    if let Err(e) = answered(authority, seen, key, (false, true), token, answer).await {
        tracing::warn!(job = %key.0, operation = %key.1, error = %e, "the answer to a stop was not recorded");
    }
}

/// Acts on what its node answered to the instruction of `key`. A spawn is
/// settled by the answer, except a node that is preparing the
/// root or quiescing (`Busy`, `Frozen`): it is sent again later. A stop
/// is settled by the attempt's end; one that did not reach its node, or
/// that its node answered `Busy`, is sent again, which is safe since a
/// node takes one stop per attempt; one its node answers `NotRunning`
/// ends the attempt cancelled here, since nothing of it runs there. Any
/// other refusal fails the command, and a checkpoint that did not reach
/// its node is `Unknown`, since the node may have taken it.
async fn answered(
    authority: &Authority,
    seen: &mut Seen,
    key: (JobId, OperationId),
    (spawn, stop): (bool, bool),
    token: Token,
    answer: Result<InstructAnswer, NodeError>,
) -> Result<(), AuthorityError> {
    let (job, operation) = key;
    let mark = match answer {
        Ok(InstructAnswer::Accepted) => {
            seen.respawn.remove(&key);
            seen.unreached.remove(&key);
            if stop {
                seen.stopped.insert(key);
            }
            spawn.then_some(OperationMark::Succeeded)
        }
        Ok(InstructAnswer::Refused {
            reason: InstructRefusal::NotRunning,
        }) if stop => {
            seen.stopped.insert(key);
            seen.unreached.remove(&key);
            tracing::info!(%job, %operation, attempt = %token.attempt, "the node runs nothing of the attempt; it ends cancelled");
            let ended = authority
                .observe_authority(
                    job,
                    Observation::Exited {
                        attempt: token.attempt,
                        generation: token.generation,
                        outcome: ExitOutcome::Cancelled,
                    },
                )
                .await;
            if let Err(e) = ended {
                // The attempt ended by another way since; its end settled
                // the cancel.
                tracing::info!(%job, %operation, error = %e, "the attempt was not ended here");
            }
            None
        }
        Ok(InstructAnswer::Refused {
            reason: InstructRefusal::Busy { .. },
        }) if stop => {
            seen.unreached.insert(key);
            seen.retry = true;
            None
        }
        Ok(InstructAnswer::Refused {
            reason: InstructRefusal::Busy { .. } | InstructRefusal::Frozen,
        }) if spawn => {
            seen.respawn.insert(key);
            seen.retry = true;
            None
        }
        Ok(InstructAnswer::Refused { reason }) => {
            tracing::info!(%job, %operation, %reason, "the node refused the instruction");
            seen.respawn.remove(&key);
            seen.unreached.remove(&key);
            if stop {
                seen.stopped.insert(key);
            }
            Some(OperationMark::Failed)
        }
        Err(e) if stop => {
            tracing::warn!(%job, %operation, error = %e, "the stop did not reach its node; it is sent again");
            seen.unreached.insert(key);
            seen.retry = true;
            None
        }
        Err(e) => {
            tracing::warn!(%job, %operation, error = %e, "the instruction did not reach its node");
            seen.respawn.remove(&key);
            Some(OperationMark::Unknown)
        }
    };
    if let Some(mark) = mark {
        authority.mark_authority(job, operation, mark).await?;
    }
    Ok(())
}

/// Sends again every stop of a cancel in flight that did not reach its
/// node or found it busy, every unsettled stop once after a restart (the
/// first pass of a process), and every spawn its node answered busy or
/// frozen; a spawn whose attempt has ended since fails, so its task rides
/// in the next launch. A pass with none of these reads nothing.
async fn resend(authority: &Authority, link: &dyn Link, seen: &mut Seen) {
    let woken = seen.answer.is_some();
    while let Some(answer) = seen
        .answer
        .take()
        .or_else(|| seen.stops.try_join_next_with_id())
    {
        stop_answered(authority, seen, answer).await;
    }
    if woken {
        // What failed waits for a commit or `RETRY`, not for an answer.
        seen.retry |= !seen.unreached.is_empty() || !seen.respawn.is_empty();
        return;
    }
    // Nothing to send again reads nothing: a pass after the first one
    // costs no journal read unless a stop or a spawn waits.
    let sweep = !std::mem::replace(&mut seen.swept, true);
    if !sweep && seen.unreached.is_empty() && seen.respawn.is_empty() {
        return;
    }
    let jobs = match authority.list().await {
        Ok(jobs) => jobs,
        Err(e) => {
            tracing::warn!(error = %e, "the jobs could not be read");
            return;
        }
    };
    for state in jobs {
        for op in &state.operations {
            let key = (state.job.id, op.id);
            if !matches!(
                op.status,
                OperationStatus::Dispatched | OperationStatus::Unknown
            ) {
                // Settled since: nothing waits on it any more.
                seen.unreached.remove(&key);
                seen.respawn.remove(&key);
                continue;
            }
            let again = match op.kind {
                CommandKind::CancelJob | CommandKind::CancelTask => {
                    matches!(
                        op.status,
                        OperationStatus::Dispatched | OperationStatus::Unknown
                    ) && !seen.stopped.contains(&key)
                        && (sweep || seen.unreached.contains(&key))
                }
                CommandKind::RegisterTask => {
                    op.status == OperationStatus::Dispatched && seen.respawn.contains(&key)
                }
                _ => false,
            };
            if !again {
                continue;
            }
            let Some(request) = state.request(op.id) else {
                continue;
            };
            let target =
                instruction_for(&state, op.id, request).and_then(|(attempt, instruction)| {
                    let token = token_of(&state, attempt)?;
                    let ResourceRef::Node { node } = state.attempt(attempt)?.resource;
                    Some((node, token, instruction))
                });
            let outcome = match target {
                Some((node, token, instruction)) => {
                    instruct(
                        authority,
                        link,
                        seen,
                        key,
                        request,
                        (node, token),
                        instruction,
                    )
                    .await
                }
                None if op.kind == CommandKind::RegisterTask => {
                    seen.respawn.remove(&key);
                    authority
                        .mark_authority(state.job.id, op.id, OperationMark::Failed)
                        .await
                        .map(|_| ())
                }
                None => {
                    seen.unreached.remove(&key);
                    Ok(())
                }
            };
            if let Err(e) = outcome {
                tracing::warn!(job = %state.job.id, operation = %op.id, error = %e, "an instruction was not sent again");
            }
        }
    }
}

/// Whether a cancel of the job, or of `task`, is accepted and not settled.
fn cancel_pending(state: &ManagedState, task: TaskId) -> bool {
    state.operations.iter().any(|op| {
        matches!(
            op.status,
            OperationStatus::Accepted | OperationStatus::Dispatched | OperationStatus::Unknown
        ) && match state.request(op.id) {
            Some(EffectRequest::CancelJob { .. }) => true,
            Some(EffectRequest::CancelTask { task: of, .. }) => *of == task,
            _ => false,
        }
    })
}

/// A job has at most one live attempt. A pending cancel leaves its grant
/// to the stop path, which can end the attempt without launching it.
fn launchable(state: &ManagedState) -> Option<&Attempt> {
    dispatched(state).filter(|a| a.status == AttemptStatus::Granted)
}

/// An attempt silence made `unknown` before anything was heard of it: its
/// node may never have had the launch. Only that node can tell, and it
/// does when it gets the same launch again.
fn unheard(state: &ManagedState) -> Option<&Attempt> {
    dispatched(state).filter(|a| {
        a.status == AttemptStatus::Unknown
            && a.unavailable_since_ms.is_some()
            && state
                .operation(a.granted_by)
                .is_some_and(|op| op.status != OperationStatus::Succeeded)
    })
}

/// The live attempt, when its launch is the dispatch's to send.
fn dispatched(state: &ManagedState) -> Option<&Attempt> {
    state.live_attempt().filter(|a| {
        a.generation == state.job.generation
            && !cancel_pending(state, a.task)
            && state.operation(a.granted_by).is_some_and(|op| {
                matches!(
                    op.kind,
                    CommandKind::CreateJob | CommandKind::Continue | CommandKind::Recover
                )
            })
    })
}

const MAX_LAUNCH_PEERS: usize = 8;

/// One FIFO per peer, so a backlog on one link takes just one slot.
/// Refill on each completion and drain all sends before instructions or
/// another scan. No launch task can outlive the pass that owns its grant.
async fn launch_grants(authority: &Authority, link: &dyn Link, seen: &mut Seen) {
    let jobs = match authority
        .read_journal(|journal| {
            let Some(journal) = journal else {
                return Ok(Vec::new());
            };
            crate::authority::job_states(journal, journal.jobs_with_grants()?)
        })
        .await
    {
        Ok(jobs) => jobs,
        Err(e) => {
            tracing::warn!(error = %e, "the jobs could not be read");
            return;
        }
    };
    let mut queues = HashMap::new();
    let mut ready = VecDeque::new();
    for state in &jobs {
        let Some(grant) = launchable(state).or_else(|| unheard(state)) else {
            continue;
        };
        if seen.launched.contains(&grant.id) {
            continue;
        }
        let ResourceRef::Node { node } = grant.resource;
        let silent = grant.status == AttemptStatus::Unknown;
        // A node that is off would hold the pass until the send times out.
        if silent && !seen.answered.contains(&node) {
            seen.unheard.insert(node);
            continue;
        }
        if seen.deferred.contains(&grant.id) {
            continue;
        }
        queues
            .entry(node)
            .or_insert_with(|| {
                ready.push_back(node);
                VecDeque::new()
            })
            .push_back((state, grant.id, silent));
    }

    let mut running = Vec::new();
    loop {
        while running.len() < MAX_LAUNCH_PEERS
            && let Some(node) = ready.pop_front()
        {
            let Some((state, attempt, silent)) =
                queues.get_mut(&node).and_then(VecDeque::pop_front)
            else {
                continue;
            };
            if silent && !seen.answered.contains(&node) {
                // It went silent again behind an earlier send of this pass.
                seen.unheard.insert(node);
                ready.push_back(node);
                continue;
            }
            running.push(Box::pin(async move {
                let result = launch_one(authority, link, state.job.id, attempt).await;
                (node, state, attempt, result)
            }));
        }
        if running.is_empty() {
            break;
        }
        // Poll only the bounded set. The link and job snapshots are borrowed
        // from this pass, and only this loop updates the deduplication sets.
        let (node, state, attempt, result) = std::future::poll_fn(|cx| {
            for (index, send) in running.iter_mut().enumerate() {
                if let Poll::Ready(done) = send.as_mut().poll(cx) {
                    drop(running.swap_remove(index));
                    return Poll::Ready(done);
                }
            }
            Poll::Pending
        })
        .await;
        if result.is_err() {
            seen.answered.remove(&node);
        }
        if queues.get(&node).is_some_and(|queue| !queue.is_empty()) {
            ready.push_back(node);
        }
        finish_launch(authority, seen, state.job.id, attempt, result).await;
    }
}

/// Start local work while later creates are still being placed.
/// Keep network waits in the bounded per-peer queues.
async fn launch_local(
    authority: &Authority,
    link: &dyn Link,
    seen: &mut Seen,
    job: JobId,
    placement: &PlacementProgress,
) {
    if let PlacementProgress::Granted(node, attempt) = *placement
        && link.is_local(node)
        && !seen.launched.contains(&attempt)
        && !seen.deferred.contains(&attempt)
    {
        let result = launch_one(authority, link, job, attempt).await;
        finish_launch(authority, seen, job, attempt, result).await;
    }
}

async fn finish_launch(
    authority: &Authority,
    seen: &mut Seen,
    job: JobId,
    attempt: AttemptId,
    result: Result<LaunchProgress, AuthorityError>,
) {
    let outcome = match result {
        Ok(LaunchProgress::Skipped) => return,
        Ok(LaunchProgress::Deferred) => {
            seen.deferred.insert(attempt);
            seen.retry = true;
            return;
        }
        Ok(LaunchProgress::Launched) => {
            seen.launched.insert(attempt);
            return;
        }
        Ok(LaunchProgress::Refused(reason)) => match authority.job(job).await {
            Ok(Some(state)) => fail_attempt(authority, &state, attempt, reason).await,
            Ok(None) => return,
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    };
    if let Err(e) = outcome {
        tracing::warn!(%job, %attempt, error = %e, "a grant was not launched");
        seen.deferred.insert(attempt);
        seen.retry = true;
    } else {
        seen.launched.insert(attempt);
    }
}

enum LaunchProgress {
    Skipped,
    Deferred,
    Launched,
    Refused(String),
}

/// A blocked plan fails the attempt. An obsolete grant needs no launch.
pub(crate) enum CurrentLaunch {
    Obsolete,
    Blocked(String),
    Send(Box<crate::launch::LaunchPlan>),
    /// The attempt is `unknown`: its node may have it already.
    Ask(Box<crate::launch::LaunchPlan>),
}

pub(crate) fn current_launch(
    journal: &fabric_journal::Journal,
    job: JobId,
    attempt: AttemptId,
    own: NodeId,
) -> Result<CurrentLaunch, AuthorityError> {
    let Some(state) = journal.job(job)? else {
        return Ok(CurrentLaunch::Blocked(
            "the job left the journal".to_owned(),
        ));
    };
    // Cancellation or a newer generation may have committed while
    // this grant was queued behind another send to its peer.
    let Some(grant) = launchable(&state)
        .or_else(|| unheard(&state))
        .filter(|grant| grant.id == attempt)
    else {
        return Ok(CurrentLaunch::Obsolete);
    };
    // What the last manager had this machine run counts as silent here and
    // is replaced (`track_live`), so it is neither started nor asked for.
    if grant.resource == (ResourceRef::Node { node: own }) && journal.handed_over(attempt)? {
        return Ok(CurrentLaunch::Obsolete);
    }
    if grant.status == AttemptStatus::Unknown {
        // A stopped or fenced VM never comes back, whatever its node says.
        if journal.runner_stop_confirmed(attempt)? || journal.runner_model_fenced(attempt)? {
            return Ok(CurrentLaunch::Obsolete);
        }
        return match plan(journal, &state, attempt) {
            Ok(plan) => Ok(CurrentLaunch::Ask(Box::new(plan))),
            // Not sent, so nothing is learned and the attempt stays as it is.
            Err(PlanError::Blocked(_)) => Ok(CurrentLaunch::Obsolete),
            Err(PlanError::Authority(e)) => Err(e),
        };
    }
    match plan(journal, &state, attempt) {
        Ok(plan) => Ok(CurrentLaunch::Send(Box::new(plan))),
        Err(PlanError::Blocked(reason)) => Ok(CurrentLaunch::Blocked(reason)),
        Err(PlanError::Authority(e)) => Err(e),
    }
}

/// Plans and sends one grant's launch, and acts on the answer.
async fn launch_one(
    authority: &Authority,
    link: &dyn Link,
    job: JobId,
    attempt: AttemptId,
) -> Result<LaunchProgress, AuthorityError> {
    crate::faults::hit(crate::faults::Point::BeforeLaunch).await;
    let planning = Instant::now();
    let plan = match authority.plan_launch(job, attempt).await? {
        CurrentLaunch::Send(plan) => plan,
        CurrentLaunch::Ask(plan) => return ask(authority, link, *plan).await,
        CurrentLaunch::Obsolete => return Ok(LaunchProgress::Skipped),
        CurrentLaunch::Blocked(reason) => return Ok(LaunchProgress::Refused(reason)),
    };
    let target = plan.node;
    let token = plan.request.token;
    let planning_us = planning.elapsed().as_micros();
    let send = Instant::now();
    match link.launch(target, plan.request).await {
        Ok(LaunchAnswer::Accepted) => {
            tracing::info!(
                %job,
                %attempt,
                node = %target,
                planning_us,
                launch_rpc_us = send.elapsed().as_micros(),
                "launched"
            );
            crate::faults::hit(crate::faults::Point::AfterLaunchAccepted).await;
            Ok(LaunchProgress::Launched)
        }
        Ok(LaunchAnswer::Refused {
            reason: LaunchRefusal::AlreadyLaunched | LaunchRefusal::Superseded { .. },
        }) => Ok(LaunchProgress::Launched),
        Ok(LaunchAnswer::Refused {
            reason: LaunchRefusal::AtCapacity,
        }) => {
            // No marker was taken. Recheck the live grant on the next pass.
            authority.refused_capacity(target, token).await?;
            Ok(LaunchProgress::Deferred)
        }
        // This machine was replaced while it was away. The jobs are not its
        // to fail; it stopped managing them when it took this in.
        Ok(LaunchAnswer::Refused {
            reason: LaunchRefusal::Retired { by },
        }) if link.managed_by(&by).await => Ok(LaunchProgress::Skipped),
        Ok(LaunchAnswer::Refused { reason }) => {
            tracing::info!(%job, %attempt, node = %target, %reason, "the node refused the launch");
            Ok(LaunchProgress::Refused(reason.to_string()))
        }
        Err(e) => Err(AuthorityError::Unavailable(format!(
            "the launch did not reach {target}: {e}"
        ))),
    }
}

/// Sends the launch of an `unknown` attempt to its own node again and
/// writes nothing, whatever the answer: a node that takes it heartbeats,
/// and that brings the attempt back. A refusal never fails the attempt:
/// not every refusal says that nothing of it ran.
async fn ask(
    authority: &Authority,
    link: &dyn Link,
    plan: crate::launch::LaunchPlan,
) -> Result<LaunchProgress, AuthorityError> {
    let (target, token) = (plan.node, plan.request.token);
    let GrantToken { job, attempt, .. } = token;
    let answer = link.launch(target, plan.request).await;
    authority
        .asked(attempt, matches!(answer, Ok(LaunchAnswer::Accepted)))
        .await?;
    match answer {
        Ok(LaunchAnswer::Accepted) => {
            tracing::info!(%job, %attempt, node = %target, "the node never had the launch and took it now");
            Ok(LaunchProgress::Launched)
        }
        Ok(LaunchAnswer::Refused {
            reason: LaunchRefusal::AtCapacity | LaunchRefusal::Internal { .. },
        }) => Ok(LaunchProgress::Deferred),
        Ok(LaunchAnswer::Refused { reason }) => {
            tracing::info!(%job, %attempt, node = %target, %reason, "the attempt stays unknown");
            Ok(LaunchProgress::Launched)
        }
        Err(e) => Err(AuthorityError::Unavailable(format!(
            "{target} went silent again: {e}"
        ))),
    }
}

/// Fails a grant that cannot start: the harness receipt `Blocked` with
/// `reason`, then `Exited { Failed }`, so the attempt ends, a continue
/// that made it fails and the task is free.
async fn fail_attempt(
    authority: &Authority,
    state: &ManagedState,
    attempt: AttemptId,
    reason: String,
) -> Result<(), AuthorityError> {
    let Some(found) = state.attempt(attempt) else {
        return Ok(());
    };
    let (job, generation) = (state.job.id, found.generation);
    authority
        .observe_authority(
            job,
            Observation::Receipts {
                attempt,
                generation,
                receipts: vec![TaskReceipt {
                    task: found.task,
                    class: TaskClass::Harness,
                    status: ReceiptStatus::Blocked { reason },
                    exit: None,
                    interrupted: false,
                    workspace: None,
                }],
            },
        )
        .await?;
    authority
        .observe_authority(
            job,
            Observation::Exited {
                attempt,
                generation,
                outcome: ExitOutcome::Failed { code: None },
            },
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use fabric_core::managed::launch::{GrantToken, Report, ReportAnswer};
    use fabric_core::managed::{AllowedFidelity, Command, JobState, TaskState};

    use super::*;
    use crate::launch::fixture::{Asked, FakeLink, OTHER, OWN, REMOTE, World};

    #[tokio::test]
    async fn fair_dispatch_rotates_on_grant_across_a_restart_and_an_owner_burst() {
        let mut world = World::new();
        let mut burst = Vec::new();
        for i in 0..12 {
            burst.push(world.created(&format!("batch-{i}")).await);
        }
        // These are the stored keys after the facade authenticates its token.
        // Colons in a caller's key never turn one actor into two queues.
        let b1 = world.created("facade:b:facade:a:key").await;
        let b2 = world.created("facade:b:h:digest").await;
        let c1 = world.created("facade:c:one").await;
        let c2 = world.created("facade:c:two").await;
        let link = FakeLink::new();
        *link.place_on.lock().unwrap() = Some(REMOTE);
        world = world.reopen_fair();
        let mut seen = Seen::default();
        let expected = [burst[0], b1, c1, burst[1], b2, c2, burst[2]];
        for (i, job) in expected.into_iter().enumerate() {
            pass(&world.authority, &link, &mut seen).await;
            // More commits and capacity refusals cannot spend the next turn.
            pass(&world.authority, &link, &mut seen).await;
            assert_eq!(link.started(), i + 1);
            let state = world.state(job).await;
            assert_eq!(state.attempts.len(), 1, "wrong grant at turn {i}");
            let attempt = &state.attempts[0];
            world.started(job, attempt.id).await;
            report(
                &world,
                job,
                REMOTE,
                Observation::Exited {
                    attempt: attempt.id,
                    generation: attempt.generation,
                    outcome: ExitOutcome::Failed { code: Some(1) },
                },
            )
            .await;
            if i == 0 || i == 3 {
                world = world.reopen_fair();
                seen = Seen::default();
            }
        }
    }

    #[tokio::test]
    async fn fair_dispatch_default_retains_journal_order() {
        let world = World::new();
        for key in ["owner1", "owner2", "facade:b:one", "facade:b:two"] {
            world.created(key).await;
        }
        let expected: Vec<_> = world
            .authority
            .list()
            .await
            .unwrap()
            .into_iter()
            .map(|state| state.job.id)
            .collect();
        let pending: Vec<_> = world
            .authority
            .pending()
            .await
            .unwrap()
            .into_iter()
            .map(|effect| effect.job)
            .collect();
        assert_eq!(pending, expected);
    }

    #[tokio::test]
    async fn backfill_cannot_park_a_waiter_when_the_full_runner_disconnects() {
        use fabric_journal::{ResourceLimits, Workload};

        let world = World::new();
        let busy = world.created("busy").await;
        let job = world.created("waiter").await;
        let compute = Workload {
            cpu_millis: 1000,
            memory_mib: 512,
            gpus: 0,
        };
        let small = Workload {
            cpu_millis: 500,
            ..compute
        };
        world
            .authority
            .write_journal(false, move |journal| {
                journal.set_resource_limits(Some(Arc::new(ResourceLimits {
                    runners: HashMap::from([
                        (REMOTE, (compute, u64::MAX)),
                        (OWN, (small, u64::MAX)),
                        (OTHER, (compute, u64::MAX)),
                    ]),
                    default: compute,
                    profiles: HashMap::new(),
                })));
                Ok(())
            })
            .await
            .unwrap();
        world.granted(busy, REMOTE).await;
        let before = world.state(job).await;
        let operation = before.operations[0].id;
        let task = before.job.primary;
        let decision = |node| {
            let mut round = World::decision(PlacementKind::Initial, node);
            round.candidates.push(Candidate {
                node,
                verdict: Verdict::Eligible { rank: Vec::new() },
            });
            if node != REMOTE {
                round.candidates.push(Candidate {
                    node: REMOTE,
                    verdict: Verdict::Excluded {
                        reasons: vec![Exclusion::NoAnswer { within_ms: 5000 }],
                    },
                });
            }
            round
        };
        // First probe sees a suitable but full runner. It then disconnects.
        let full = world
            .authority
            .observe_authority(
                job,
                Observation::Placed {
                    operation,
                    task,
                    decision: decision(REMOTE),
                },
            )
            .await
            .unwrap_err();
        assert!(full.runner_capacity());

        // A new peer passes the advert filters, but its CPU budget is too small.
        assert!(
            !admit_backfill(&world.authority, job, operation, task, decision(OWN))
                .await
                .unwrap()
        );
        let waiting = world.state(job).await;
        assert_eq!(waiting.job.revision, before.job.revision);
        assert_eq!(waiting.operations[0].status, OperationStatus::Accepted);
        assert!(waiting.attempts.is_empty());

        assert!(
            admit_backfill(&world.authority, job, operation, task, decision(OTHER))
                .await
                .unwrap()
        );
        let placed = world.state(job).await;
        assert_eq!(placed.attempts.len(), 1);
        assert_eq!(
            placed.attempts[0].resource,
            ResourceRef::Node { node: OTHER }
        );
    }

    #[tokio::test]
    async fn full_pin_probes_once_per_pass_without_suppressing_flexible_work() {
        let world = World::new();
        let held = world.created("held").await;
        world.granted(held, REMOTE).await;
        world
            .authority
            .with_journal(false, |journal| {
                journal.set_runner_limits(Some(Arc::new(HashMap::from([(
                    REMOTE,
                    std::num::NonZeroU16::MIN,
                )]))));
                Ok(())
            })
            .await
            .unwrap();
        for key in ["first", "second", "third"] {
            world.created_on(key, Some(REMOTE)).await;
        }
        world.created("flexible").await;
        let link = FakeLink::new();
        *link.place_on.lock().unwrap() = Some(REMOTE);
        let mut seen = Seen::default();
        for _ in 0..2 {
            pass(&world.authority, &link, &mut seen).await;
            let mut probes = std::mem::take(&mut *link.placed_pins.lock().unwrap());
            probes.sort_unstable();
            assert_eq!(probes, [None, Some(REMOTE)]);
        }
    }

    #[tokio::test]
    async fn only_local_replayable_fleet_snapshots_can_request_leases() {
        use fabric_core::managed::{OperationKey, SourceBinding};
        let world = World::new();
        let digest = ChunkId::of(b"fleet");
        let key = format!("managed-fleet-v1:{digest}:999");
        let mut state = world.state(world.created(&key).await).await;
        state.job.intent.harness = fabric_core::harness::HarnessKind::Codex;
        state.job.source = SourceBinding::Snapshot {
            snapshot: SnapshotId::from_bytes([1; 32]),
        };
        state.job.policy.placement.pin = Some(REMOTE);
        assert!(!capsule_branch(&state));
        state.job.policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
        assert!(capsule_branch(&state));
        assert!(check_pending_route(&state, None).is_err());
        for bad in [
            format!("facade:owner:{key}"),
            format!("managed-fleet-v1:{digest}:1000"),
            format!("managed-fleet-v1:{digest}:01"),
            format!("{key}:1"),
            "managed-fleet-v1:bad:0".into(),
        ] {
            state.operations[0].key = OperationKey::parse(&bad).unwrap();
            assert!(!capsule_branch(&state));
        }
        state.operations[0].key = OperationKey::parse(&key).unwrap();
        state.job.policy.placement.pin = None;
        assert!(!capsule_branch(&state));
        state.job.policy.placement.pin = Some(REMOTE);
        state.job.source = SourceBinding::Empty;
        assert!(!capsule_branch(&state));
    }

    #[tokio::test]
    async fn capsule_requires_an_opted_in_owner_branch_b() {
        use fabric_core::managed::OperationKey;

        let world = World::new();
        let digest = ChunkId::of(b"capsule-owner-branch-test");
        let key = format!("managed-branch-v1:{digest}:b");
        let job = world.created(&key).await;
        let mut state = world.state(job).await;
        assert!(!capsule_branch(&state));

        state.job.policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
        assert!(capsule_branch(&state));

        state.operations[0].key = OperationKey::parse(&format!("facade:agent:{key}")).unwrap();
        assert!(!capsule_branch(&state));
        state.operations[0].key =
            OperationKey::parse(&format!("managed-branch-v1:{digest}:a")).unwrap();
        assert!(!capsule_branch(&state));

        state.operations[0].key = OperationKey::parse(&key).unwrap();
        state
            .job
            .policy
            .export_allowlist
            .push(fabric_core::path::RelPath::parse("fixture").unwrap());
        assert!(!capsule_branch(&state));
    }

    /// `observation`, reported by `from` as its node would.
    async fn report(
        world: &World,
        job: JobId,
        from: fabric_core::id::NodeId,
        observation: Observation,
    ) {
        let (attempt, generation) = Report::reported(&observation).unwrap();
        let token = GrantToken {
            job,
            attempt,
            generation,
        };
        let answer =
            crate::report::accept(&world.authority, Some(from), Report { token, observation })
                .await;
        assert!(
            matches!(answer, ReportAnswer::Recorded { .. }),
            "{answer:?}"
        );
    }

    fn continue_of(task: TaskId) -> Command {
        Command::Continue {
            task,
            fidelity: AllowedFidelity::DEFAULT,
            pin: None,
        }
    }

    #[tokio::test]
    async fn unrelated_dispatch_wakes_cannot_advance_a_deferred_probe() {
        let world = World::new();
        let link = FakeLink::new();
        let job = world.created("wait-for-probe").await;
        let operation = world.state(job).await.operations[0].id;
        let key = (job, operation);
        let mut seen = Seen::default();
        seen.probe_again
            .insert(key, Instant::now() + Duration::from_mins(1));

        pass(&world.authority, &link, &mut seen).await;
        pass(&world.authority, &link, &mut seen).await;
        assert!(link.asked.lock().unwrap().is_empty());

        seen.probe_again.insert(key, Instant::now());
        pass(&world.authority, &link, &mut seen).await;
        let asked = link.asked.lock().unwrap();
        assert_eq!(
            asked
                .iter()
                .filter(|ask| matches!(ask, Asked::Place(_)))
                .count(),
            1
        );
        assert!(!seen.probe_again.contains_key(&key));
    }

    /// A granted attempt on a peer is launched there once per process,
    /// with the job's intent and policy and the open tasks that have a
    /// program; the peer's `Started` settles the grant.
    #[tokio::test]
    async fn a_granted_remote_attempt_is_launched_once_per_process() {
        let world = World::new();
        let link = FakeLink::new();
        let job = world.created("create").await;
        let test = world
            .register(job, "test", TaskClass::Test, &["cargo", "test"])
            .await;
        let attempt = world.granted(job, REMOTE).await;
        let mut seen = Seen::default();
        pass(&world.authority, &link, &mut seen).await;
        pass(&world.authority, &link, &mut seen).await;
        let launches = link.launches();
        assert_eq!(launches.len(), 1, "{launches:?}");
        let (node, request) = &launches[0];
        assert_eq!(*node, REMOTE);
        let state = world.state(job).await;
        assert_eq!(request.token, token_of(&state, attempt).unwrap());
        assert_eq!(request.task, state.job.primary);
        assert_eq!(request.intent, state.job.intent);
        assert_eq!(request.policy, state.job.policy);
        assert_eq!(request.tasks.len(), 1);
        assert_eq!(request.tasks[0].task, test);
        assert_eq!(request.tasks[0].program.argv, ["cargo", "test"]);
        assert_eq!(request.continuation, None);
        assert_eq!(request.package, None);
        assert_eq!(request.initial_checkpoint, None);
        assert_eq!(state.operations[0].status, OperationStatus::Dispatched);
        report(
            &world,
            job,
            REMOTE,
            Observation::Started {
                attempt,
                generation: request.token.generation,
            },
        )
        .await;
        let state = world.state(job).await;
        assert_eq!(
            state.attempt(attempt).unwrap().status,
            AttemptStatus::Running
        );
        assert_eq!(state.operations[0].status, OperationStatus::Succeeded);
    }

    /// A node that already runs the attempt answers `AlreadyLaunched`;
    /// the authority records nothing for it.
    #[tokio::test]
    async fn an_already_launched_answer_is_not_a_failure() {
        let world = World::new();
        let link = FakeLink::new();
        *link.launch_answer.lock().unwrap() = LaunchAnswer::Refused {
            reason: LaunchRefusal::AlreadyLaunched,
        };
        let job = world.created("create").await;
        let attempt = world.granted(job, REMOTE).await;
        let before = world.state(job).await.job.revision;
        pass(&world.authority, &link, &mut Seen::default()).await;
        assert_eq!(link.launches().len(), 1);
        let state = world.state(job).await;
        assert_eq!(state.job.revision, before, "an AlreadyLaunched wrote");
        assert_eq!(
            state.attempt(attempt).unwrap().status,
            AttemptStatus::Granted
        );
    }

    #[tokio::test]
    async fn local_capacity_retries_the_same_grant_then_stops_sending() {
        let world = World::new();
        let link = FakeLink::new();
        let mut seen = Seen::default();
        let job = world.created("create").await;
        let attempt = world.granted(job, REMOTE).await;
        *link.launch_answer.lock().unwrap() = LaunchAnswer::Refused {
            reason: LaunchRefusal::AtCapacity,
        };
        pass(&world.authority, &link, &mut seen).await;
        assert!(seen.retry);
        assert_eq!(
            world.state(job).await.attempt(attempt).unwrap().status,
            AttemptStatus::Granted
        );
        *link.launch_answer.lock().unwrap() = LaunchAnswer::Accepted;
        pass(&world.authority, &link, &mut seen).await;
        pass(&world.authority, &link, &mut seen).await;
        let launches = link.launches();
        assert_eq!(launches.len(), 2);
        assert_eq!(launches[0].1.token, launches[1].1.token);
    }

    /// Any other refusal fails the attempt with the harness receipt
    /// `Blocked`, and the task is free for a continue.
    #[tokio::test]
    async fn a_refused_launch_fails_the_attempt_and_frees_the_task() {
        let world = World::new();
        let link = FakeLink::new();
        *link.launch_answer.lock().unwrap() = LaunchAnswer::Refused {
            reason: LaunchRefusal::HarnessMissing {
                harness: fabric_core::harness::HarnessKind::Codex,
            },
        };
        let job = world.created("create").await;
        let attempt = world.granted(job, REMOTE).await;
        pass(&world.authority, &link, &mut Seen::default()).await;
        let state = world.state(job).await;
        assert_eq!(
            state.attempt(attempt).unwrap().status,
            AttemptStatus::Failed
        );
        assert_eq!(
            state.task(state.job.primary).unwrap().state,
            TaskState::Open
        );
        assert!(state.live_attempt().is_none());
        let receipts = world
            .authority
            .with_journal(false, move |j| Ok(j.receipts(job, attempt)?))
            .await
            .unwrap();
        assert!(
            matches!(
                &receipts[..],
                [TaskReceipt { status: ReceiptStatus::Blocked { reason }, class: TaskClass::Harness, .. }]
                    if reason.contains("not installed")
            ),
            "{receipts:?}"
        );
        world
            .submit(job, "continue", continue_of(state.job.primary))
            .await
            .unwrap();
    }

    /// A continue of a running attempt asks its node for the cut and the
    /// end; once the cut is reported the continue is placed as a planned
    /// handoff and its grant launched with the continuation and the
    /// package, from the node that cut it. Its attempt ending before
    /// `Continued` fails the continue.
    #[tokio::test]
    async fn a_continue_with_a_live_attempt_asks_for_its_cut_then_places_from_it() {
        let world = World::new();
        let link = FakeLink::new();
        *link.place_on.lock().unwrap() = Some(OTHER);
        let job = world.created("create").await;
        let first = world.granted(job, REMOTE).await;
        world.started(job, first).await;
        let primary = world.state(job).await.job.primary;
        let cont = world
            .submit(job, "continue", continue_of(primary))
            .await
            .unwrap();
        let mut seen = Seen::default();
        pass(&world.authority, &link, &mut seen).await;
        let state = world.state(job).await;
        assert_eq!(
            state.operation(cont).unwrap().status,
            OperationStatus::Dispatched
        );
        assert_eq!(
            link.instructions(),
            vec![(
                REMOTE,
                token_of(&state, first).unwrap(),
                Instruction::Checkpoint {
                    then: AfterCut::End
                }
            )]
        );
        assert!(!link.asked().iter().any(|a| matches!(a, Asked::Place(_))));
        let snapshot = world.cut(job, first, REMOTE).await;
        pass(&world.authority, &link, &mut seen).await;
        assert!(
            link.asked()
                .contains(&Asked::Place(PlacementKind::PlannedHandoff))
        );
        let state = world.state(job).await;
        let second = state.attempts.last().unwrap().clone();
        assert_eq!(second.granted_by, cont);
        assert_eq!(second.initial_checkpoint, Some(snapshot));
        let launches = link.launches();
        let (node, request) = launches.last().unwrap();
        assert_eq!(*node, OTHER);
        assert_eq!(request.token.attempt, second.id);
        assert_eq!(request.initial_checkpoint, Some(snapshot));
        assert_eq!(request.snapshot_at, Some(REMOTE));
        assert_eq!(request.continuation.unwrap().from, first);
        let package = request.package.as_ref().unwrap();
        assert_eq!(package.workspace.bundle_head, snapshot);
        report(
            &world,
            job,
            OTHER,
            Observation::Exited {
                attempt: second.id,
                generation: second.generation,
                outcome: ExitOutcome::Failed { code: None },
            },
        )
        .await;
        assert_eq!(
            world.state(job).await.operation(cont).unwrap().status,
            OperationStatus::Failed
        );
    }

    /// A continue's pin is what the handoff is placed with, in place of
    /// the job's own: the operator names the node the work moves to.
    #[tokio::test]
    async fn a_continue_s_pin_places_the_handoff_where_it_names() {
        let world = World::new();
        let link = FakeLink::new();
        *link.place_on.lock().unwrap() = Some(OTHER);
        let job = world.created("create").await;
        let first = world.granted(job, REMOTE).await;
        world.started(job, first).await;
        let primary = world.state(job).await.job.primary;
        world
            .submit(
                job,
                "continue",
                Command::Continue {
                    task: primary,
                    fidelity: AllowedFidelity::DEFAULT,
                    pin: Some(OTHER),
                },
            )
            .await
            .unwrap();
        let mut seen = Seen::default();
        pass(&world.authority, &link, &mut seen).await;
        world.cut(job, first, REMOTE).await;
        pass(&world.authority, &link, &mut seen).await;
        assert_eq!(*link.placed_pins.lock().unwrap(), vec![Some(OTHER)]);
    }

    /// A checkpoint of a running attempt is a `Checkpoint { Resume }` to
    /// its node, settled by its cut; a cancel is a `Stop` to the node of
    /// the live attempt, settled by the attempt's cancelled exit.
    #[tokio::test]
    async fn a_checkpoint_and_a_cancel_are_instructed_to_the_live_node() {
        let world = World::new();
        let link = FakeLink::new();
        let job = world.created("create").await;
        let first = world.granted(job, REMOTE).await;
        world.started(job, first).await;
        let check = world
            .submit(job, "checkpoint", Command::Checkpoint { attempt: first })
            .await
            .unwrap();
        let mut seen = Seen::default();
        pass(&world.authority, &link, &mut seen).await;
        let state = world.state(job).await;
        let token = token_of(&state, first).unwrap();
        assert_eq!(
            link.instructions(),
            vec![(
                REMOTE,
                token,
                Instruction::Checkpoint {
                    then: AfterCut::Resume
                }
            )]
        );
        assert_eq!(
            state.operation(check).unwrap().status,
            OperationStatus::Dispatched
        );
        world.cut(job, first, REMOTE).await;
        let state = world.state(job).await;
        assert_eq!(
            state.operation(check).unwrap().status,
            OperationStatus::Succeeded
        );
        assert_eq!(state.attempt(first).unwrap().status, AttemptStatus::Running);

        let cancel = world
            .submit(
                job,
                "cancel",
                Command::CancelJob {
                    reason: "operator".into(),
                },
            )
            .await
            .unwrap();
        pass(&world.authority, &link, &mut seen).await;
        assert_eq!(
            link.instructions().last().unwrap(),
            &(
                REMOTE,
                token,
                Instruction::Stop {
                    reason: "operator".into()
                }
            )
        );
        assert_eq!(
            world.state(job).await.operation(cancel).unwrap().status,
            OperationStatus::Dispatched
        );
        report(
            &world,
            job,
            REMOTE,
            Observation::Exited {
                attempt: first,
                generation: token.generation,
                outcome: ExitOutcome::Cancelled,
            },
        )
        .await;
        let state = world.state(job).await;
        assert_eq!(state.job.state, JobState::Cancelled);
        assert_eq!(
            state.operation(cancel).unwrap().status,
            OperationStatus::Succeeded
        );
    }

    /// A program registered while its parent's attempt runs is a `Spawn`
    /// to that attempt's node, succeeded when the node takes it and failed
    /// when it refuses for good; one refused while the node prepares the
    /// root or quiesces (`Busy`, `Frozen`) is sent again on a later pass.
    #[tokio::test]
    async fn a_spawn_is_instructed_and_settled_by_the_answer() {
        let world = World::new();
        let link = FakeLink::new();
        let job = world.created("create").await;
        let first = world.granted(job, REMOTE).await;
        world.started(job, first).await;
        let mut seen = Seen::default();
        let build = world
            .register(job, "build", TaskClass::Build, &["cargo", "build"])
            .await;
        pass(&world.authority, &link, &mut seen).await;
        let state = world.state(job).await;
        let (node, token, instruction) = link.instructions().last().unwrap().clone();
        assert_eq!((node, token), (REMOTE, token_of(&state, first).unwrap()));
        assert!(matches!(
            instruction,
            Instruction::Spawn(TaskLaunch { task, class: TaskClass::Build, ref program })
                if task == build && program.argv == ["cargo", "build"]
        ));
        let spawned = |state: &ManagedState, task: TaskId| {
            state
                .requests
                .iter()
                .find(|(_, r)| *r == EffectRequest::Spawn { task })
                .map(|(op, _)| state.operation(*op).unwrap().status.clone())
        };
        assert_eq!(spawned(&state, build), Some(OperationStatus::Succeeded));
        *link.instruct_answer.lock().unwrap() = InstructAnswer::Refused {
            reason: InstructRefusal::Frozen,
        };
        let test = world
            .register(job, "test", TaskClass::Test, &["cargo", "test"])
            .await;
        pass(&world.authority, &link, &mut seen).await;
        let state = world.state(job).await;
        assert_eq!(spawned(&state, test), Some(OperationStatus::Dispatched));
        assert!(seen.retry, "a frozen spawn asks for another pass");
        *link.instruct_answer.lock().unwrap() = InstructAnswer::Accepted;
        pass(&world.authority, &link, &mut seen).await;
        let state = world.state(job).await;
        assert_eq!(spawned(&state, test), Some(OperationStatus::Succeeded));
        assert_eq!(
            link.instructions().len(),
            3,
            "the frozen spawn was sent again once"
        );
        *link.instruct_answer.lock().unwrap() = InstructAnswer::Refused {
            reason: InstructRefusal::Internal {
                reason: "no".into(),
            },
        };
        let refused = world
            .register(job, "lint", TaskClass::Test, &["cargo", "clippy"])
            .await;
        pass(&world.authority, &link, &mut seen).await;
        let state = world.state(job).await;
        assert_eq!(spawned(&state, refused), Some(OperationStatus::Failed));
        assert_eq!(state.task(refused).unwrap().state, TaskState::Open);
    }

    /// A cancel whose stop did not reach the node stays dispatched and its
    /// stop is sent again on the next pass, so the attempt does not run on
    /// while the heartbeat keeps saying `Live`.
    #[tokio::test]
    async fn a_stop_that_did_not_reach_its_node_is_sent_again() {
        let world = World::new();
        let link = FakeLink::new();
        let job = world.created("create").await;
        let first = world.granted(job, REMOTE).await;
        world.started(job, first).await;
        let mut seen = Seen::default();
        pass(&world.authority, &link, &mut seen).await;
        *link.instruct_failures.lock().unwrap() = 1;
        let cancel = world
            .submit(
                job,
                "cancel",
                Command::CancelJob {
                    reason: "operator".into(),
                },
            )
            .await
            .unwrap();
        pass(&world.authority, &link, &mut seen).await;
        assert_eq!(
            world.state(job).await.operation(cancel).unwrap().status,
            OperationStatus::Dispatched
        );
        assert!(seen.retry, "an unreached stop asks for another pass");
        pass(&world.authority, &link, &mut seen).await;
        pass(&world.authority, &link, &mut seen).await;
        let stops = link
            .instructions()
            .into_iter()
            .filter(|(_, _, i)| matches!(i, Instruction::Stop { .. }))
            .count();
        assert_eq!(stops, 2, "sent again once, then taken");
    }

    /// A stop its node answers `NotRunning` (the node restarted, or the
    /// launch never reached it) ends the attempt cancelled, which cancels
    /// A recover is placed by the M5 placement as a failover, with the
    /// superseded attempt's node named as the current placement, not
    /// healthy, and its grant is launched like any other: from the
    /// acknowledged checkpoint, held by this authority (ADR 0028).
    pub(super) async fn recover_from_remote(
        world: &World,
        job: JobId,
    ) -> (OperationId, SnapshotId) {
        let first = world.granted(job, REMOTE).await;
        world.started(job, first).await;
        let state = world.state(job).await;
        let generation = state.attempt(first).unwrap().generation;
        let snapshot = fabric_core::id::SnapshotId::of(b"acknowledged");
        let cut = fabric_core::managed::CutDigest::from_bytes([4; 32]);
        world
            .authority
            .observe_authority(
                job,
                Observation::Captured {
                    attempt: first,
                    generation,
                    snapshot,
                    cut,
                },
            )
            .await
            .unwrap();
        world
            .authority
            .acknowledge(
                job,
                fabric_core::managed::CheckpointAck {
                    attempt: first,
                    generation,
                    snapshot,
                    cut,
                    manifests: 1,
                    chunks: 1,
                    bytes: 1,
                    fetched_from: REMOTE,
                },
            )
            .await
            .unwrap();
        world
            .authority
            .observe_authority(
                job,
                Observation::ResourceUnavailable {
                    attempt: first,
                    generation,
                    last_heartbeat_ms: None,
                    at_ms: 1,
                },
            )
            .await
            .unwrap();
        let recover = world
            .submit(
                job,
                "recover",
                Command::Recover {
                    attempt: first,
                    from: snapshot,
                    reason: "silent".into(),
                },
            )
            .await
            .unwrap();
        (recover, snapshot)
    }

    #[tokio::test]
    async fn a_recover_is_placed_as_a_failover_and_launched_like_any_grant() {
        let world = World::new();
        let link = FakeLink::new();
        let job = world.created("create").await;
        let (recover, snapshot) = recover_from_remote(&world, job).await;
        *link.place_on.lock().unwrap() = Some(OTHER);
        let mut seen = Seen::default();
        pass(&world.authority, &link, &mut seen).await;
        let asked = link.asked.lock().unwrap().clone();
        assert!(
            asked.contains(&Asked::Place(PlacementKind::Failover)),
            "{asked:?}"
        );
        let state = world.state(job).await;
        let next = state.attempts.last().unwrap();
        assert_eq!(next.granted_by, recover);
        assert_eq!(next.resource, ResourceRef::Node { node: OTHER });
        assert_eq!(next.initial_checkpoint, Some(snapshot));
        let launched = asked.iter().find_map(|a| match a {
            Asked::Launch(node, request) if request.token.attempt == next.id => {
                Some((*node, request.clone()))
            }
            _ => None,
        });
        let (node, request) = launched.expect("the recover's grant was launched");
        assert_eq!(node, OTHER);
        assert_eq!(request.initial_checkpoint, Some(snapshot));
        assert_eq!(
            request.snapshot_at,
            Some(OWN),
            "the authority holds the bytes"
        );
    }

    /// Review finding on PR #39: a continue after a supersede was placed
    /// as a planned handoff from the task's last cut, captured only and
    /// held by the lost node alone. It is placed as a failover with that
    /// node excluded, from the acknowledged checkpoint this authority
    /// holds.
    #[tokio::test]
    #[allow(
        clippy::too_many_lines,
        reason = "the loss, the supersede and the continue read best as one scenario"
    )]
    async fn a_continue_after_a_supersede_is_placed_as_a_failover_from_the_acknowledged_checkpoint()
    {
        let world = World::new();
        let link = FakeLink::new();
        let job = world.created("create").await;
        let first = world.granted(job, REMOTE).await;
        world.started(job, first).await;
        let generation = world.state(job).await.attempt(first).unwrap().generation;
        let snapshot = fabric_core::id::SnapshotId::of(b"acknowledged");
        let cut = fabric_core::managed::CutDigest::from_bytes([4; 32]);
        world
            .authority
            .observe_authority(
                job,
                Observation::Captured {
                    attempt: first,
                    generation,
                    snapshot,
                    cut,
                },
            )
            .await
            .unwrap();
        world
            .authority
            .acknowledge(
                job,
                fabric_core::managed::CheckpointAck {
                    attempt: first,
                    generation,
                    snapshot,
                    cut,
                    manifests: 1,
                    chunks: 1,
                    bytes: 1,
                    fetched_from: REMOTE,
                },
            )
            .await
            .unwrap();
        world
            .authority
            .observe_authority(
                job,
                Observation::ResourceUnavailable {
                    attempt: first,
                    generation,
                    last_heartbeat_ms: None,
                    at_ms: 1,
                },
            )
            .await
            .unwrap();
        world
            .submit(
                job,
                "supersede",
                Command::Supersede {
                    attempt: first,
                    reason: "silent".into(),
                },
            )
            .await
            .unwrap();
        let primary = world.state(job).await.job.primary;
        let cont = world
            .submit(
                job,
                "continue",
                Command::Continue {
                    task: primary,
                    fidelity: fabric_core::managed::AllowedFidelity::DEFAULT,
                    pin: None,
                },
            )
            .await
            .unwrap();
        *link.place_on.lock().unwrap() = Some(OTHER);
        let mut seen = Seen::default();
        pass(&world.authority, &link, &mut seen).await;
        let asked = link.asked.lock().unwrap().clone();
        assert!(
            asked.contains(&Asked::Place(PlacementKind::Failover)),
            "{asked:?}"
        );
        let state = world.state(job).await;
        let next = state.attempts.last().unwrap();
        assert_eq!(next.granted_by, cont);
        assert_eq!(next.resource, ResourceRef::Node { node: OTHER });
        assert_eq!(next.initial_checkpoint, Some(snapshot));
        let launched = asked.iter().find_map(|a| match a {
            Asked::Launch(node, request) if request.token.attempt == next.id => {
                Some((*node, request.clone()))
            }
            _ => None,
        });
        let (node, request) = launched.expect("the continue's grant was launched");
        assert_eq!(node, OTHER);
        assert_eq!(
            request.snapshot_at,
            Some(OWN),
            "the authority holds the bytes"
        );
    }

    /// the job; a grant with a cancel pending is never launched.
    #[tokio::test]
    async fn a_stop_its_node_does_not_run_ends_the_attempt_and_the_job() {
        let world = World::new();
        let link = FakeLink::new();
        let job = world.created("create").await;
        let first = world.granted(job, REMOTE).await;
        world.started(job, first).await;
        *link.instruct_answer.lock().unwrap() = InstructAnswer::Refused {
            reason: InstructRefusal::NotRunning,
        };
        let cancel = world
            .submit(
                job,
                "cancel",
                Command::CancelJob {
                    reason: "operator".into(),
                },
            )
            .await
            .unwrap();
        let mut seen = Seen::default();
        pass(&world.authority, &link, &mut seen).await;
        let state = world.state(job).await;
        assert_eq!(
            state.attempt(first).unwrap().status,
            AttemptStatus::Cancelled
        );
        assert_eq!(state.job.state, JobState::Cancelled);
        assert_eq!(
            state.operation(cancel).unwrap().status,
            OperationStatus::Succeeded
        );

        // A grant not launched yet when the cancel comes is not launched.
        let world = World::new();
        let job = world.created("create").await;
        let granted = world.granted(job, REMOTE).await;
        world
            .submit(
                job,
                "cancel",
                Command::CancelJob {
                    reason: "operator".into(),
                },
            )
            .await
            .unwrap();
        let link = FakeLink::new();
        *link.instruct_answer.lock().unwrap() = InstructAnswer::Refused {
            reason: InstructRefusal::NotRunning,
        };
        pass(&world.authority, &link, &mut Seen::default()).await;
        let state = world.state(job).await;
        assert!(link.launches().is_empty(), "a cancelled grant was launched");
        assert_eq!(
            state.attempt(granted).unwrap().status,
            AttemptStatus::Cancelled
        );
        assert_eq!(state.job.state, JobState::Cancelled);
    }
}

/// A kill at a point of the launch, simulated by a dispatch that starts
/// again with nothing remembered: what the journal holds is what a
/// restarted node acts on.
#[cfg(test)]
mod crash_tests {
    use super::*;
    use crate::launch::fixture::{FakeLink, REMOTE, World};

    /// The node accepted a launch and the authority died before anything
    /// else (`after_launch_accepted`): the restarted dispatch sends the
    /// launch again, the node answers `AlreadyLaunched`, and the attempt
    /// runs once, with nothing written for the second send.
    #[tokio::test]
    async fn a_launch_killed_after_the_node_accepted_is_not_launched_twice() {
        let world = World::new();
        let link = FakeLink::new();
        let job = world.created("create").await;
        let attempt = world.granted(job, REMOTE).await;
        pass(&world.authority, &link, &mut Seen::default()).await;
        let revision = world.state(job).await.job.revision;
        pass(&world.authority, &link, &mut Seen::default()).await;
        assert_eq!(link.launches().len(), 2, "the restart did not send again");
        assert_eq!(link.started(), 1, "the attempt was launched twice");
        let state = world.state(job).await;
        assert_eq!(state.job.revision, revision);
        assert_eq!(
            state.attempt(attempt).unwrap().status,
            AttemptStatus::Granted
        );
    }
}

#[cfg(test)]
mod overflow_tests;

#[cfg(test)]
mod restart_tests;

#[cfg(test)]
mod concurrency_tests;

#[cfg(test)]
mod unheard_tests;
