//! The managed authority (ADR 0020): the one writer of the managed
//! journal, `<state>/managed/journal.sqlite`, inside the daemon.
//!
//! Invariant: one thread owns the journal and applies calls one at a time
//! from a bounded queue, so commands are serialized without a lock and no
//! other code in the daemon opens the file. The journal is made by the
//! first `CreateJob`, never by a start; a state directory without one
//! behaves as before managed jobs existed: the start pays one `stat` and
//! starts no thread. The thread starts with the daemon when a journal
//! exists, and otherwise with the first managed command, so a daemon that
//! never runs a managed job has neither the thread nor its queue. Until
//! then a read (a job, the list, whether an id is managed) answers from
//! the start's look, which found no journal, and a command that starts
//! the thread does so under the same lock, so no read misses a job a
//! command made. When a journal exists, the thread opens it, runs
//! `verify` and restart recovery before it answers any call, off the
//! daemon's start path: a dispatched operation becomes unknown and
//! nothing is replayed or granted. A journal that fails `verify` stops
//! the authority, never the daemon: every managed call is refused with
//! the reason and standalone jobs run as before. A managed job never
//! takes an id a standalone job has, and a managed command never acts on
//! a standalone job.
//!
//! The ids the journal holds are also published outside the queue, read
//! once the file opens and before `verify` and recovery run, so a
//! standalone lookup of an id this node does not know (a peer's first
//! push of a job, for one) never waits behind recovery or a list. The
//! ids stay published when `verify` then fails; only a journal that does
//! not open leaves them unknown, and a lookup then fails closed.

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use fabric_core::id::{JobId, NodeId, SnapshotId};
use fabric_core::managed::launch::{Heartbeat, HeartbeatAnswer};
use fabric_core::managed::{
    AttemptId, AttemptStatus, CheckpointAck, Command, CommandKind, CoveredPath, DomainError,
    Envelope, FenceVerdict, GrantToken, HEARTBEAT_INTERVAL_MS, ManagedEvent, ManagedState, NewIds,
    Observation, OperationId, OperationKey, OperationMark, OperationStatus, OutcomePolicy,
    RecoveryBlock, RecoveryPolicy, ResourceRef, StoredResult, Succession, TaskId, Transition,
    fence, recovery_decision,
};
use fabric_journal::{
    Answer, Blocker, CheckpointConsumerPlan, CheckpointConsumerState, CheckpointSelection,
    CommitError, FILE_NAME, Journal, KeyedRequest, Liveness, OpenError,
};
use fabric_store::stage_inputs::CheckpointConsumerSource;
use tokio::sync::{mpsc, oneshot, watch};
use ulid::Ulid;

use crate::authority_config::RunnerLimits;
use crate::changes::Changes;
use crate::clock::{mono_ms, now_ms};
use crate::paths::StateDir;

mod drain;
mod fair;
mod open_jobs;
pub(crate) mod preemption;
mod presence;

pub(crate) use presence::Overdue;
use presence::Presence;

/// How many calls may wait for the authority before a caller waits to queue one.
const QUEUE: usize = 64;

/// How many fresh job ids the authority draws before it gives up on one
/// no standalone job has; a ULID collision is already out of reach.
const ID_DRAWS: usize = 8;

/// The directory of the managed journal inside a state directory.
pub(crate) fn managed_dir(state: &StateDir) -> PathBuf {
    state.root().join("managed")
}

/// How many managed jobs a stopped node could still run once it starts.
///
/// # Errors
///
/// When the journal does not read; a caller must not take that for none.
pub fn unfinished_jobs(state: &StateDir) -> Result<u64, fabric_journal::CommitError> {
    let path = managed_dir(state).join(fabric_journal::FILE_NAME);
    if !path.is_file() {
        return Ok(0);
    }
    fabric_journal::Journal::count_unfinished(&path)
}

/// The managed journal's path inside a state directory.
#[cfg(test)]
pub(crate) fn journal_path(state: &StateDir) -> PathBuf {
    managed_dir(state).join(FILE_NAME)
}

/// Why the authority did not do what it was asked.
#[derive(Debug, thiserror::Error)]
pub(crate) enum AuthorityError {
    /// The authority stopped on a journal it could not trust, or is gone.
    #[error("the managed authority is stopped: {0}")]
    Unavailable(String),
    /// The id names a standalone job; a managed command never acts on one (ADR 0020).
    #[error("job {0} is a standalone job; managed commands do not act on it")]
    Standalone(JobId),
    /// The journal could not be made.
    #[error(transparent)]
    Open(#[from] OpenError),
    /// The journal refused or failed the change.
    #[error(transparent)]
    Commit(#[from] CommitError),
    /// Another machine manages these jobs now; this one only reads them
    /// (ADR 0037).
    #[error("{0} manages these jobs now, this machine only keeps the list as it was")]
    HandedOver(NodeId),
    /// A machine manages one list, and the jobs of this one did not finish.
    #[error("this machine has unfinished jobs of its own ({unfinished})")]
    OwnJobs {
        /// How many.
        unfinished: u64,
    },
}

impl AuthorityError {
    /// The domain's refusal, when that is what this is.
    #[cfg(test)]
    pub(crate) fn domain(&self) -> Option<&DomainError> {
        match self {
            AuthorityError::Commit(CommitError::Domain(e)) => Some(e),
            _ => None,
        }
    }

    /// The configured pin's transient probe left the placement pending.
    pub(crate) fn runner_probe_deferred(&self) -> bool {
        matches!(self, Self::Commit(CommitError::RunnerProbeDeferred { .. }))
    }

    pub(crate) fn no_runner_grant(&self) -> bool {
        matches!(self, Self::Commit(CommitError::NoRunnerGrant))
    }

    /// The journal declined to reserve capacity and committed nothing.
    pub(crate) fn runner_capacity(&self) -> bool {
        matches!(
            self,
            Self::Commit(
                CommitError::RunnerCapacity { .. }
                    | CommitError::RunnerDraining { .. }
                    | CommitError::RunnerResources { .. }
            )
        )
    }
}

type Reply<T> = oneshot::Sender<Result<T, AuthorityError>>;

/// What the fence said for a covered write: the verdict, or why it could
/// not be run.
type Fenced = Result<Result<(), FenceVerdict>, AuthorityError>;

/// The write behind a fence, run on the authority's thread with what the
/// fence said; it returns the caller's answer unsent.
type Write = Box<dyn FnOnce(Fenced) -> Deliver + Send>;

/// A caller's answer, made and held until the thread has moved the commit
/// counter: the thread calls it last, so a caller that saw its answer
/// sees the counter moved.
type Deliver = Box<dyn FnOnce() + Send>;

/// The [`Deliver`] that sends `value` on `reply`.
fn deliver<T: Send + 'static>(reply: oneshot::Sender<T>, value: T) -> Deliver {
    Box::new(move || {
        // A caller that stopped waiting has nothing to hear.
        let _ = reply.send(value);
    })
}

#[derive(Clone, Copy)]
enum LossProof {
    ProviderStop,
    IdleModelGate,
}

#[derive(Clone, Copy)]
struct LossEvidence {
    job: JobId,
    attempt: AttemptId,
    operation: OperationId,
    node: NodeId,
}

/// What work does with the journal it gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Use {
    /// Also when another machine manages the jobs.
    Read,
    /// The commit counter moves, so watchers and dispatch look again.
    Write,
    /// A write that changes nothing they look at.
    WriteQuietly,
}

enum Call {
    Submit(Envelope<Command>, Reply<Answer>),
    SubmitGroup(Vec<Envelope<Command>>, Reply<Vec<Answer>>),
    PrepareConsumer(
        OperationKey,
        CheckpointConsumerPlan,
        [CheckpointSelection; 2],
        Reply<ConsumerPreparation>,
    ),
    AdmitConsumer(
        OperationKey,
        CheckpointConsumerPlan,
        CheckpointConsumerSource,
        NewIds,
        Reply<Answer>,
    ),
    Observe(JobId, Observation, bool, Reply<Transition>),
    Mark(JobId, OperationId, OperationMark, Reply<Transition>),
    /// An executor's report behind the fence (ADR 0028).
    Report(
        GrantToken,
        Option<NodeId>,
        Observation,
        Reply<Result<Transition, FenceVerdict>>,
    ),
    /// A covered write other than a journal operation: the fence, then the
    /// write itself, on the authority's thread, so nothing commits between
    /// the two. The closure gets the fence's answer and does the write for
    /// `Ok(Ok(()))`, and returns the caller's answer, sent after the
    /// counter moved.
    Fenced(GrantToken, CoveredPath, Option<NodeId>, Write),
    /// The authority's acceptance of a checkpoint it fetched and verified.
    Acknowledge(JobId, CheckpointAck, Reply<Transition>),
    PlanLaunch(JobId, AttemptId, Reply<crate::dispatch::CurrentLaunch>),
    RefusedCapacity(NodeId, GrantToken, Reply<()>),
    /// A runner answered, or failed to answer, a launch sent again to an
    /// `unknown` attempt; `true` when it took the attempt just now.
    Asked(AttemptId, bool, Reply<()>),
    /// A heartbeat from an executor node: never a journal write by itself.
    Heartbeat(NodeId, Heartbeat, Reply<HeartbeatAnswer>),
    /// One tick of the authority's clock: overdue attempts become
    /// unavailable, and the recovery policy runs for each.
    Tick(u64, Option<Gate>, Reply<Ticked>),
    RecoverAfterProof(LossEvidence, LossProof, Reply<bool>),
    LeaveLimited(GrantToken, NodeId, Reply<bool>),
    Job(JobId, Reply<Option<ManagedState>>),
    List(Reply<Vec<ManagedState>>),
    Pending(bool, Reply<Vec<PendingEffect>>),
    /// Work on the open journal by the facade and the inspect read (owner
    /// B, M5): the closure returns its caller's answer, sent after the
    /// counter moved. `create` makes the
    /// journal when there is none yet, as a first `CreateJob` does, for a
    /// token minted before any job.
    With {
        create: bool,
        how: Use,
        work: JournalWork,
    },
    /// A command whose body is derived from the job's state, deduplicated
    /// by the caller's request (`Authority::submit_derived`).
    Derived(DerivedWork),
    /// Another machine manages a list of jobs now, which may be this
    /// journal's (`Authority::hand_over`).
    HandOver(Succession, Reply<Word>),
    /// This machine manages the jobs of a copy it keeps
    /// (`Authority::take_over`).
    TakeOver(Vec<u8>, Succession, Reply<Option<PathBuf>>),
    /// A read of the journal that also runs when there is none yet
    /// (`Authority::read_journal`): `gc` reads its live set and its
    /// residuals in one such call, so both are of one state (ADR 0030).
    Read(ReadWork),
}

/// An owner replay, or the validated inputs and identity for source assembly.
pub(crate) enum ConsumerPreparation {
    Replay(Answer),
    Assemble([fabric_core::managed::AcceptedCheckpointPair; 2], NewIds),
}

/// An accepted operation whose effect the node has not asked for yet: a
/// grant to launch, a create to place, or an M5 command to dispatch. The
/// request an M5 command was asked with is in the job's state
/// (`ManagedState::request`). Read anew from the journal every time, so a
/// restart and a running daemon see the same list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PendingEffect {
    /// The job.
    pub job: JobId,
    /// The operation.
    pub operation: OperationId,
    /// Its kind.
    pub kind: CommandKind,
    /// Hard target for initial placement only. Recovery may use a replacement.
    pub create_pin: Option<NodeId>,
}

/// Work the facade or a read runs inside the authority's thread; it
/// returns its caller's answer unsent.
type JournalWork = Box<dyn FnOnce(Result<&mut Journal, AuthorityError>) -> Deliver + Send>;

type DerivedWork = Box<dyn FnOnce(&Place, &mut Holder, &mut Presence) -> Deliver + Send>;

/// A read for [`Authority::read_journal`]: the journal, `None` when there
/// is none, or why the authority stopped.
type ReadWork = Box<dyn FnOnce(Result<Option<&Journal>, AuthorityError>) + Send>;

/// The digest of a caller's request for [`Authority::submit_derived`]:
/// blake3 under its own domain over each part, length first, so two
/// requests that differ in any part differ here.
pub(crate) fn request_digest(parts: &[&[u8]]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"fabric.managed.request.v1\0");
    for part in parts {
        hasher.update(&(part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    *hasher.finalize().as_bytes()
}

/// The managed ids as the standalone paths read them, without the queue.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ids {
    /// The thread has not read the journal's ids yet.
    Loading,
    /// Every id the journal holds; empty when there is no journal.
    Known(HashSet<JobId>),
    /// The journal did not open, so its ids are unknown.
    Unreadable(String),
}

/// The handle the daemon's tasks call the authority through.
#[derive(Debug, Clone)]
pub(crate) struct Authority {
    pub(crate) routing: Option<Arc<fabric_core::managed::place::Routing>>,
    fair_dispatch: bool,
    writer: Arc<Mutex<Writer>>,
    runner_limits: Option<Arc<RunnerLimits>>,
    /// The commit counter once the thread runs, `None` before: what the
    /// node's dispatch waits on without starting the thread itself.
    started: Arc<watch::Sender<Option<watch::Receiver<u64>>>>,
    /// How many threads this authority started, for the tests.
    #[cfg(test)]
    spawned: Arc<std::sync::atomic::AtomicUsize>,
    /// Where its command and observation spans go (ADR 0031).
    trace: crate::otel::Tracer,
    /// Which jobs changed, for the followers that wait.
    changes: Changes,
}

/// The authority's thread, or where it would work.
#[derive(Debug)]
enum Writer {
    /// No journal at start and no managed command since: no thread, no
    /// queue and no published ids, since there are none. Holds the state
    /// directory the thread will work in and the node.
    Idle(StateDir, NodeId),
    /// The thread runs.
    Running {
        /// The queue it takes calls from. Declared before `thread`, so the
        /// last handle's drop closes the queue, which ends the thread,
        /// before it joins it.
        calls: mpsc::Sender<Call>,
        /// The ids it publishes outside the queue.
        ids: watch::Receiver<Ids>,
        /// How many calls have changed the journal; a watcher of the
        /// facade waits on it (M5).
        commits: watch::Receiver<u64>,
        /// The thread, joined when the last handle drops, so a dropped
        /// authority has closed its journal: `SQLite` unlinks the WAL and
        /// shm beside the journal on the last close, and a caller that
        /// looks at the state directory after the drop must not race it.
        _thread: JoinOnDrop,
    },
}

/// A thread joined when dropped.
#[derive(Debug)]
struct JoinOnDrop(Option<std::thread::JoinHandle<()>>);

impl Drop for JoinOnDrop {
    fn drop(&mut self) {
        if let Some(thread) = self.0.take() {
            // A panic in the thread already failed the call it served.
            let _ = thread.join();
        }
    }
}

impl Authority {
    /// [`Authority::start_traced`] with no spans, for the tests.
    #[cfg(test)]
    pub(crate) fn start(state: &StateDir, node: NodeId) -> std::io::Result<Authority> {
        Authority::start_traced(state, node, crate::otel::Tracer::off(), None)
    }

    /// The authority for `state`, on node `node`, its spans going to
    /// `trace`. Returns at once: with a journal, its thread starts now and
    /// recovers it before any call; without one, no thread starts until a
    /// managed command. The thread holds `trace` too, for what the
    /// authority records on its own (a tick's observations, its `Recover`,
    /// a returned attempt), so it is given before the thread can start.
    /// The authority's own automatic `Recover` takes the grant; the
    /// dispatch places its failover with the M5 placement
    /// (`dispatch::pass`).
    pub(crate) fn start_traced(
        state: &StateDir,
        node: NodeId,
        trace: crate::otel::Tracer,
        runner_limits: Option<Arc<RunnerLimits>>,
    ) -> std::io::Result<Authority> {
        // A journal whose presence cannot be read is left to the thread,
        // which fails closed on it.
        let journal = !matches!(managed_dir(state).join(FILE_NAME).try_exists(), Ok(false));
        let authority = Authority {
            routing: None,
            fair_dispatch: false,
            writer: Arc::new(Mutex::new(Writer::Idle(state.clone(), node))),
            runner_limits,
            started: Arc::new(watch::channel(None).0),
            #[cfg(test)]
            spawned: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            trace,
            changes: Changes::new(now_ms()),
        };
        if journal {
            authority.running()?;
        }
        Ok(authority)
    }

    /// Select the owner-configured order for new placements.
    pub(crate) fn with_fair_dispatch(mut self, enabled: bool) -> Self {
        self.fair_dispatch = enabled;
        self
    }

    /// Another machine manages a list of jobs from now on. When it is the
    /// list of this node's journal, this node stops managing it (ADR 0037).
    pub(crate) async fn hand_over(&self, now: Succession) -> Result<(), AuthorityError> {
        if self.idle() {
            return Ok(());
        }
        self.call(|reply| Call::HandOver(now, reply)).await?;
        Ok(())
    }

    /// Makes `copy` the journal of this node, managed under `next`.
    /// Returns where the journal it had before is kept.
    pub(crate) async fn take_over(
        &self,
        copy: Vec<u8>,
        next: Succession,
    ) -> Result<Option<PathBuf>, AuthorityError> {
        self.call(|reply| Call::TakeOver(copy, next, reply)).await
    }

    /// How many threads this authority started.
    #[cfg(test)]
    pub(crate) fn threads(&self) -> usize {
        self.spawned.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// The thread's queue and ids, starting the thread when none runs.
    fn running(&self) -> std::io::Result<(mpsc::Sender<Call>, watch::Receiver<Ids>)> {
        let mut writer = crate::node::lock(&self.writer);
        let place = match &*writer {
            Writer::Running { calls, ids, .. } => return Ok((calls.clone(), ids.clone())),
            Writer::Idle(state, node) => Place {
                dir: managed_dir(state),
                jobs: state.jobs(),
                managers: crate::managers::dir(state.root()),
                node: *node,
                runner_limits: self.runner_limits.clone(),
                trace: self.trace.clone(),
            },
        };
        let (calls, queue) = mpsc::channel(QUEUE);
        let (publish, ids) = watch::channel(Ids::Loading);
        let (committed, commits) = watch::channel(0_u64);
        let changes = self.changes.clone();
        let thread = std::thread::Builder::new()
            .name("fabric-authority".into())
            .spawn(move || serve(&place, queue, &publish, &committed, &changes))?;
        #[cfg(test)]
        self.spawned
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.started.send_replace(Some(commits.clone()));
        *writer = Writer::Running {
            calls: calls.clone(),
            ids: ids.clone(),
            commits,
            _thread: JoinOnDrop(Some(thread)),
        };
        Ok((calls, ids))
    }

    /// A counter of the calls that changed the journal, for a facade watch
    /// that waits for the next event (M5): it starts the thread when none
    /// runs, so a watch on an empty authority waits on a live counter.
    pub(crate) fn commits(&self) -> Result<watch::Receiver<u64>, AuthorityError> {
        self.running()
            .map_err(|e| AuthorityError::Unavailable(format!("its thread did not start: {e}")))?;
        match &*crate::node::lock(&self.writer) {
            Writer::Running { commits, .. } => Ok(commits.clone()),
            Writer::Idle(..) => Err(AuthorityError::Unavailable(
                "its thread did not start".into(),
            )),
        }
    }

    /// Which jobs changed, for a client that waits for the next change.
    /// Waiting starts no thread.
    pub(crate) fn changes(&self) -> &Changes {
        &self.changes
    }

    /// The commit counter, once the thread runs: waits without starting
    /// it, so a node with no managed job starts no thread for its
    /// dispatch. `None` when the authority is dropped before it starts.
    pub(crate) async fn started(&self) -> Option<watch::Receiver<u64>> {
        let mut started = self.started.subscribe();
        started.wait_for(Option::is_some).await.ok()?.clone()
    }

    /// Runs `work` on the journal inside the authority's thread, after
    /// the calls before it (M5, owner B: the facade's token rows and
    /// reads, the inspect read). With `create`, a journal is made when
    /// there is none, as a first `CreateJob` makes it; without it, an
    /// absent journal is `UnknownJob` for the job the work names, or
    /// unavailable for work that names none.
    pub(crate) async fn with_journal<T: Send + 'static>(
        &self,
        create: bool,
        work: impl FnOnce(&mut Journal) -> Result<T, AuthorityError> + Send + 'static,
    ) -> Result<T, AuthorityError> {
        self.journal_call(create, Use::Read, work).await
    }

    /// As [`Authority::with_journal`], for work that writes (a token
    /// minted or revoked): the commit counter moves after it, so a watch
    /// sees the write.
    pub(crate) async fn write_journal<T: Send + 'static>(
        &self,
        create: bool,
        work: impl FnOnce(&mut Journal) -> Result<T, AuthorityError> + Send + 'static,
    ) -> Result<T, AuthorityError> {
        self.journal_call(create, Use::Write, work).await
    }

    /// As [`Authority::write_journal`], for a write that no watch and no
    /// dispatch waits for.
    pub(crate) async fn write_quietly<T: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Journal) -> Result<T, AuthorityError> + Send + 'static,
    ) -> Result<T, AuthorityError> {
        self.journal_call(false, Use::WriteQuietly, work).await
    }

    /// Runs `work` on the journal inside the authority's thread, after
    /// the calls before it, as one read: everything it reads is of one
    /// state of the journal. With no journal it runs with `None` and
    /// starts no thread. It never writes.
    pub(crate) async fn read_journal<T: Send + 'static>(
        &self,
        work: impl FnOnce(Option<&Journal>) -> Result<T, AuthorityError> + Send + 'static,
    ) -> Result<T, AuthorityError> {
        if self.idle() {
            return work(None);
        }
        self.call(|reply: Reply<T>| {
            Call::Read(Box::new(move |journal| {
                let _ = reply.send(journal.and_then(work));
            }))
        })
        .await
    }

    /// The journal as the bridge client records into it (ADR 0030): each
    /// call the client makes is one turn of the authority's thread, so
    /// the thread serves every other call while a worker acts, and the
    /// journal keeps its one writer.
    pub(crate) fn recorder(&self) -> Recording {
        Recording(self.clone())
    }

    async fn journal_call<T: Send + 'static>(
        &self,
        create: bool,
        how: Use,
        work: impl FnOnce(&mut Journal) -> Result<T, AuthorityError> + Send + 'static,
    ) -> Result<T, AuthorityError> {
        self.call(|reply: Reply<T>| Call::With {
            create,
            how,
            work: Box::new(move |journal| deliver(reply, journal.and_then(work))),
        })
        .await
    }

    /// Whether no thread runs: no journal at start and no command since,
    /// so the authority holds no job. Read under the lock a command
    /// starts the thread under.
    pub(crate) fn idle(&self) -> bool {
        matches!(*crate::node::lock(&self.writer), Writer::Idle(..))
    }

    /// Whether the journal holds `job`, without waiting behind the queue:
    /// only the open of the journal's file is waited for. An error when
    /// the journal did not open, so the caller fails closed.
    pub(crate) async fn holds(&self, job: JobId) -> Result<bool, AuthorityError> {
        let mut ids = match &*crate::node::lock(&self.writer) {
            Writer::Idle(..) => return Ok(false),
            Writer::Running { ids, .. } => ids.clone(),
        };
        let ids = ids
            .wait_for(|ids| !matches!(ids, Ids::Loading))
            .await
            .map_err(|_| AuthorityError::Unavailable("its thread ended".into()))?;
        match &*ids {
            Ids::Known(set) => Ok(set.contains(&job)),
            Ids::Unreadable(reason) => Err(AuthorityError::Unavailable(reason.clone())),
            Ids::Loading => Err(AuthorityError::Unavailable(
                "the journal's ids are not read yet".into(),
            )),
        }
    }

    async fn call<T>(&self, make: impl FnOnce(Reply<T>) -> Call) -> Result<T, AuthorityError> {
        let (calls, _) = self
            .running()
            .map_err(|e| AuthorityError::Unavailable(format!("its thread did not start: {e}")))?;
        let (reply, answer) = oneshot::channel();
        calls
            .send(make(reply))
            .await
            .map_err(|_| AuthorityError::Unavailable("its thread ended".into()))?;
        answer
            .await
            .map_err(|_| AuthorityError::Unavailable("its thread ended".into()))?
    }

    pub(crate) async fn prepare_consumer(
        &self,
        key: OperationKey,
        plan: CheckpointConsumerPlan,
        inputs: [CheckpointSelection; 2],
    ) -> Result<ConsumerPreparation, AuthorityError> {
        if self.idle() {
            return Err(CommitError::ConsumerUnreserved { key }.into());
        }
        self.call(|reply| Call::PrepareConsumer(key, plan, inputs, reply))
            .await
    }

    pub(crate) async fn admit_consumer(
        &self,
        key: OperationKey,
        plan: CheckpointConsumerPlan,
        source: CheckpointConsumerSource,
        ids: NewIds,
    ) -> Result<Answer, AuthorityError> {
        self.call(|reply| Call::AdmitConsumer(key, plan, source, ids, reply))
            .await
    }

    /// Applies a command once (ADR 0019): the same key and command get
    /// the same answer, before and after a restart.
    pub(crate) async fn submit(
        &self,
        envelope: Envelope<Command>,
    ) -> Result<Answer, AuthorityError> {
        let span = self
            .trace
            .on()
            .then(|| crate::otel::hooks::command_begin(&envelope));
        let answer = self.call(|reply| Call::Submit(envelope, reply)).await;
        if let Some(mut span) = span {
            crate::otel::hooks::command_end(&mut span, answer.as_ref());
            self.trace.emit(span);
        }
        answer
    }

    /// A single writer turn for an explicitly assembled group. Ordinary
    /// submissions never coalesce with it or wait for a batching timer.
    pub(crate) async fn submit_group(
        &self,
        group: Vec<Envelope<Command>>,
    ) -> Result<Vec<Answer>, AuthorityError> {
        let spans = self.trace.on().then(|| {
            group
                .iter()
                .map(crate::otel::hooks::command_begin)
                .collect::<Vec<_>>()
        });
        let result = self.call(|reply| Call::SubmitGroup(group, reply)).await;
        if let Some(spans) = spans {
            for (i, mut span) in spans.into_iter().enumerate() {
                crate::otel::hooks::command_end(
                    &mut span,
                    result.as_ref().map(|answers| &answers[i]),
                );
                self.trace.emit(span);
            }
        }
        result
    }

    /// Applies a command whose body `derive` makes from `job`'s state (a
    /// checkpoint names the live attempt, a continue its task) once per
    /// request: `request` is the digest of what the caller asked
    /// ([`request_digest`]), and it, not the derived body, decides
    /// sameness under `key`. The same request again answers the stored
    /// answer as a replay without deriving, however the job moved since;
    /// another request under the key is `OperationConflict`. The check,
    /// the derivation and the commit run as one call on the authority's
    /// thread, so nothing interleaves.
    pub(crate) async fn submit_derived<E: Send + 'static>(
        &self,
        key: OperationKey,
        request: [u8; 32],
        job: JobId,
        derive: impl FnOnce(&ManagedState) -> Result<Envelope<Command>, E> + Send + 'static,
    ) -> Result<Result<Answer, E>, AuthorityError> {
        self.submit_checked(key, request, job, move |state, _| derive(state))
            .await
    }

    /// Like `submit_derived`, with related reads on the same single writer turn.
    async fn submit_checked<E: Send + 'static>(
        &self,
        key: OperationKey,
        request: [u8; 32],
        job: JobId,
        derive: impl FnOnce(&ManagedState, &Journal) -> Result<Envelope<Command>, E> + Send + 'static,
    ) -> Result<Result<Answer, E>, AuthorityError> {
        let span = self
            .trace
            .on()
            .then(|| crate::otel::hooks::derived_begin(&key, job));
        let answer = self
            .call(|reply: Reply<Result<Answer, E>>| {
                Call::Derived(Box::new(move |place, holder, presence| {
                    let answer = derived(place, holder, presence, &key, &request, job, derive);
                    deliver(reply, answer)
                }))
            })
            .await;
        if let Some(mut span) = span {
            // A derivation the caller refused wrote nothing: no span.
            match &answer {
                Ok(Ok(answer)) => {
                    crate::otel::hooks::command_end(&mut span, Ok(answer));
                    self.trace.emit(span);
                }
                Ok(Err(_)) => {}
                Err(error) => {
                    crate::otel::hooks::command_end(&mut span, Err(error));
                    self.trace.emit(span);
                }
            }
        }
        answer
    }

    /// Whether a load threshold may have caused this slot refusal, so a
    /// cooler probe could pass with no commit in between.
    pub(crate) fn narrowed_by_load(&self, error: &AuthorityError) -> bool {
        matches!(
            error,
            AuthorityError::Commit(CommitError::RunnerCapacity { .. })
        ) && self
            .runner_limits
            .as_ref()
            .is_some_and(|limits| limits.adaptive())
    }

    /// Static slot ceiling before any adaptive load adjustment.
    pub(crate) fn configured_slots(&self, node: NodeId) -> Option<std::num::NonZeroU16> {
        self.runner_limits.as_ref()?.slots_for(node)
    }

    /// This policy is immutable for the lifetime of the writer.
    pub(crate) fn empty_exclusion(
        &self,
        node: NodeId,
        job: &fabric_core::managed::ManagedJob,
    ) -> Option<fabric_core::managed::placement::Exclusion> {
        if self.routing.as_ref().is_some_and(|r| r.excludes(node)) {
            return Some(fabric_core::managed::placement::Exclusion::UnknownPrice);
        }
        self.runner_limits
            .as_ref()?
            .resources
            .as_ref()?
            .empty_exclusion(node, job)
    }

    /// Records the authority's own observation of an attempt or an
    /// operation, or what an executor on this node reports: no runner
    /// presents a grant, so no fence runs (ADR 0028).
    pub(crate) async fn observe_authority(
        &self,
        job: JobId,
        observation: Observation,
    ) -> Result<Transition, AuthorityError> {
        self.observe_checked(job, observation, false).await
    }

    pub(crate) async fn observe_requiring_grant(
        &self,
        job: JobId,
        observation: Observation,
    ) -> Result<Transition, AuthorityError> {
        self.observe_checked(job, observation, true).await
    }

    async fn observe_checked(
        &self,
        job: JobId,
        observation: Observation,
        require_grant: bool,
    ) -> Result<Transition, AuthorityError> {
        let span = self
            .trace
            .on()
            .then(|| crate::otel::hooks::observation_begin(job, &observation));
        let recorded = self
            .call(|reply| Call::Observe(job, observation, require_grant, reply))
            .await;
        if let Some(mut span) = span {
            crate::otel::hooks::observation_end(&mut span, recorded.as_ref());
            self.trace.emit(span);
        }
        recorded
    }

    /// Marks an operation on the authority's own behalf, `Dispatched`
    /// right before its effect is asked for, then its outcome when the
    /// answer settles it (the dispatch). No fence runs: no runner
    /// presents a grant.
    pub(crate) async fn mark_authority(
        &self,
        job: JobId,
        operation: OperationId,
        mark: OperationMark,
    ) -> Result<Transition, AuthorityError> {
        self.call(|reply| Call::Mark(job, operation, mark, reply))
            .await
    }

    /// Records an executor's report behind the fence: `token` is the grant
    /// it acts under and `from` the peer it came from, `None` for a report
    /// made on this node, which the fence reads as this node (ADR 0028). A
    /// report from the node an `unknown` attempt was granted to is
    /// presence: the attempt is observed reachable first. With no managed
    /// journal the verdict is `UnknownJob`, as a heartbeat gets.
    pub(crate) async fn report(
        &self,
        token: GrantToken,
        from: Option<NodeId>,
        observation: Observation,
    ) -> Result<Result<Transition, FenceVerdict>, AuthorityError> {
        if self.idle() {
            return Ok(Err(FenceVerdict::UnknownJob));
        }
        let span = self
            .trace
            .on()
            .then(|| crate::otel::hooks::observation_begin(token.job, &observation));
        let recorded = self
            .call(|reply| Call::Report(token, from, observation, reply))
            .await;
        if let Some(mut span) = span {
            crate::otel::hooks::report_end(&mut span, from, recorded.as_ref().map(Result::as_ref));
            self.trace.emit(span);
        }
        recorded
    }

    /// A covered write other than a journal operation (a ledger append, a
    /// bundle publish, a facade outcome), behind the fence (ADR 0028):
    /// `write` runs on the authority's thread right after the fence
    /// answered `Live`, before any other call, so no `Recover`, tick or
    /// command can commit between the check and the write it guards. A
    /// refusal is recorded, returned, and `write` never runs. `from` is
    /// the peer the write came from, `None` for a write made on this node.
    /// With no managed journal the verdict is `UnknownJob`.
    pub(crate) async fn fenced_write<T: Send + 'static>(
        &self,
        token: GrantToken,
        path: CoveredPath,
        from: Option<NodeId>,
        write: impl FnOnce() -> T + Send + 'static,
    ) -> Result<Result<T, FenceVerdict>, AuthorityError> {
        if self.idle() {
            return Ok(Err(FenceVerdict::UnknownJob));
        }
        let (calls, _) = self
            .running()
            .map_err(|e| AuthorityError::Unavailable(format!("its thread did not start: {e}")))?;
        let (reply, answer) = oneshot::channel();
        let call = Call::Fenced(
            token,
            path,
            from,
            Box::new(move |fenced| {
                let out = fenced.map(|fenced| fenced.map(|()| write()));
                deliver(reply, out)
            }),
        );
        calls
            .send(call)
            .await
            .map_err(|_| AuthorityError::Unavailable("its thread ended".into()))?;
        answer
            .await
            .map_err(|_| AuthorityError::Unavailable("its thread ended".into()))?
    }

    /// Commits a checkpoint the authority fetched and verified (ADR 0028).
    pub(crate) async fn acknowledge(
        &self,
        job: JobId,
        ack: CheckpointAck,
    ) -> Result<Transition, AuthorityError> {
        let span = self
            .trace
            .on()
            .then(|| crate::otel::hooks::acknowledge_begin(job, &ack));
        let recorded = self.call(|reply| Call::Acknowledge(job, ack, reply)).await;
        if let Some(mut span) = span {
            crate::otel::hooks::observation_end(&mut span, recorded.as_ref());
            self.trace.emit(span);
        }
        recorded
    }

    /// Arm the silence timer in the same writer call that checks the grant.
    pub(crate) async fn plan_launch(
        &self,
        job: JobId,
        attempt: AttemptId,
    ) -> Result<crate::dispatch::CurrentLaunch, AuthorityError> {
        self.call(|reply| Call::PlanLaunch(job, attempt, reply))
            .await
    }

    /// Only the authenticated launch RPC can report this refusal.
    pub(crate) async fn refused_capacity(
        &self,
        from: NodeId,
        token: GrantToken,
    ) -> Result<(), AuthorityError> {
        self.call(|reply| Call::RefusedCapacity(from, token, reply))
            .await
    }

    /// Ends the wait that `plan_launch` began for an `unknown` attempt.
    /// Never presence: only the runner's own heartbeat or report is.
    pub(crate) async fn asked(
        &self,
        attempt: AttemptId,
        accepted: bool,
    ) -> Result<(), AuthorityError> {
        self.call(|reply| Call::Asked(attempt, accepted, reply))
            .await
    }

    /// Answers a heartbeat from `from` with the verdict of each grant it
    /// names (ADR 0028). A heartbeat is never a journal write; an attempt
    /// it brings back from `unknown` is one observation.
    pub(crate) async fn heartbeat(
        &self,
        from: NodeId,
        beat: Heartbeat,
    ) -> Result<HeartbeatAnswer, AuthorityError> {
        if self.idle() {
            let verdicts = beat
                .attempts
                .iter()
                .map(|t| (t.attempt, FenceVerdict::UnknownJob))
                .collect();
            return Ok(HeartbeatAnswer {
                verdicts,
                decision: None,
            });
        }
        self.call(|reply| Call::Heartbeat(from, beat, reply)).await
    }

    /// One tick of the authority's monotonic clock at `now` (`mono_ms`):
    /// every tracked attempt silent for `UNAVAILABLE_AFTER_MS` becomes
    /// `unknown`, and the job's recovery policy runs for each attempt that
    /// has been unavailable for `UNAVAILABLE_AFTER_MS`. Returns what became
    /// unavailable on this tick.
    #[cfg(test)]
    pub(crate) async fn tick(&self, now: u64) -> Result<Vec<Overdue>, AuthorityError> {
        if self.idle() {
            return Ok(Vec::new());
        }
        let ticked = self.call(|reply| Call::Tick(now, None, reply)).await?;
        Ok(ticked.overdue)
    }

    /// `tick`, but a job that would restart from its source keeps its lost
    /// attempt until `ready` names it, and is returned as waiting.
    pub(crate) async fn tick_gated(
        &self,
        now: u64,
        ready: HashSet<AttemptId>,
    ) -> Result<Ticked, AuthorityError> {
        if self.idle() {
            return Ok(Ticked::default());
        }
        self.call(|reply| Call::Tick(now, Some(ready), reply)).await
    }

    /// The owner-configured actuator verified that this exact VM is gone.
    pub(crate) async fn provider_stopped(
        &self,
        job: JobId,
        attempt: AttemptId,
        operation: OperationId,
        node: NodeId,
    ) -> Result<(), AuthorityError> {
        self.call(|reply| {
            Call::RecoverAfterProof(
                LossEvidence {
                    job,
                    attempt,
                    operation,
                    node,
                },
                LossProof::ProviderStop,
                reply,
            )
        })
        .await
        .map(|_| ())
    }

    /// Takes the grant `token` back from `node`, where the agent met a usage
    /// limit, and starts the job again under its recovery policy; whether it
    /// did. The caller found another machine first.
    pub(crate) async fn leave_limited(
        &self,
        token: GrantToken,
        node: NodeId,
    ) -> Result<bool, AuthorityError> {
        self.call(|reply| Call::LeaveLimited(token, node, reply))
            .await
    }

    pub(crate) async fn model_fence(
        &self,
        job: JobId,
        attempt: AttemptId,
        operation: OperationId,
        node: NodeId,
    ) -> Result<bool, AuthorityError> {
        self.call(|reply| {
            Call::RecoverAfterProof(
                LossEvidence {
                    job,
                    attempt,
                    operation,
                    node,
                },
                LossProof::IdleModelGate,
                reply,
            )
        })
        .await
    }

    /// How many jobs hold a live grant on each of `nodes`.
    pub(crate) async fn running_jobs(
        &self,
        nodes: Vec<NodeId>,
    ) -> Result<fabric_core::managed::place::Running, AuthorityError> {
        self.read_journal(move |journal| match journal {
            Some(journal) => Ok(journal.running_jobs(nodes)?),
            None => Ok(fabric_core::managed::place::Running::default()),
        })
        .await
    }

    pub(crate) async fn runner_model_fenced(
        &self,
        attempt: AttemptId,
    ) -> Result<bool, AuthorityError> {
        self.read_journal(move |journal| match journal {
            Some(journal) => Ok(journal.runner_model_fenced(attempt)?),
            None => Ok(false),
        })
        .await
    }

    /// Ticks every `HEARTBEAT_INTERVAL_MS` until the authority is gone.
    /// Nothing runs while no thread does: no journal, no attempts.
    ///
    /// `replaceable` answers which lost attempts another machine can take
    /// now. It asks other machines, so it runs beside the clock and its
    /// answer counts at the next tick.
    pub(crate) async fn run_ticker<F>(
        self,
        replaceable: impl Fn(Vec<Replaceable>) -> F + Send + 'static,
    ) where
        F: Future<Output = HashSet<AttemptId>> + Send + 'static,
    {
        let mut asking: Option<tokio::task::JoinHandle<HashSet<AttemptId>>> = None;
        let mut interval =
            tokio::time::interval(std::time::Duration::from_millis(HEARTBEAT_INTERVAL_MS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let ready = match asking.take_if(|asking| asking.is_finished()) {
                Some(asked) => asked.await.unwrap_or_default(),
                None => HashSet::new(),
            };
            match self.tick_gated(mono_ms(), ready).await {
                Ok(Ticked { overdue, waiting }) => {
                    if asking.is_none() && !waiting.is_empty() {
                        asking = Some(tokio::spawn(replaceable(waiting)));
                    }
                    for o in overdue {
                        tracing::warn!(job = %o.job, attempt = %o.attempt, "an attempt's resource is unavailable: no heartbeat");
                    }
                }
                Err(AuthorityError::Unavailable(_)) => return,
                Err(e) => tracing::warn!(error = %e, "the authority's tick failed"),
            }
        }
    }

    /// A managed job, or `None` when the authority has no such job.
    pub(crate) async fn job(&self, job: JobId) -> Result<Option<ManagedState>, AuthorityError> {
        if self.idle() {
            return Ok(None);
        }
        self.call(|reply| Call::Job(job, reply)).await
    }

    /// Every managed job, oldest first.
    pub(crate) async fn list(&self) -> Result<Vec<ManagedState>, AuthorityError> {
        if self.idle() {
            return Ok(Vec::new());
        }
        self.call(Call::List).await
    }

    /// Every accepted operation whose effect was not asked for yet, oldest
    /// job first: what the node's dispatch loop takes next, after a
    /// restart as during a run. Each is dispatched once, after
    /// `mark(Dispatched)` or, for a create or a continue, by its `Placed`.
    pub(crate) async fn pending(&self) -> Result<Vec<PendingEffect>, AuthorityError> {
        if self.idle() {
            return Ok(Vec::new());
        }
        self.call(|reply| Call::Pending(self.fair_dispatch, reply))
            .await
    }
}

/// The journal as the bridge client reaches it through the authority
/// ([`Authority::recorder`]).
#[derive(Debug)]
pub(crate) struct Recording(Authority);

impl fabric_bridge::Recorder for Recording {
    type Log = Journal;

    async fn reserve(
        &mut self,
    ) -> Result<fabric_bridge::Slot<'_, Journal>, fabric_bridge::LogError> {
        let ended = || fabric_bridge::LogError::Storage("the managed authority stopped".into());
        let (calls, _) = self.0.running().map_err(|_| ended())?;
        let permit = calls.reserve_owned().await.map_err(|_| ended())?;
        Ok(fabric_bridge::Slot::handed(Box::new(Turn(permit))))
    }
}

/// Room for one call on the authority's queue.
struct Turn(mpsc::OwnedPermit<Call>);

impl fabric_bridge::Hand<Journal> for Turn {
    fn hand(self: Box<Self>, call: fabric_bridge::Handed<Journal>) {
        self.0.send(Call::With {
            create: false,
            how: Use::Write,
            work: Box::new(move |journal| {
                call(journal.map_err(|e| fabric_bridge::LogError::Storage(e.to_string())))
            }),
        });
    }
}

/// Where the authority keeps its journal and where standalone jobs live.
struct Place {
    dir: PathBuf,
    jobs: PathBuf,
    /// What this node knows of hand-overs (`Managers`).
    managers: PathBuf,
    node: NodeId,
    runner_limits: Option<Arc<RunnerLimits>>,
    /// Where the spans of what the thread records on its own go.
    trace: crate::otel::Tracer,
}

impl Place {
    fn journal(&self) -> PathBuf {
        self.dir.join(FILE_NAME)
    }

    /// Whether `job` is a standalone job's directory on this node.
    fn standalone(&self, job: JobId) -> bool {
        self.jobs.join(job.to_string()).exists()
    }
}

/// The journal, once there is one.
enum Holder {
    Absent,
    Open(Journal),
    /// The journal as it was when the machine named here took the jobs
    /// over: read, never written (ADR 0037).
    HandedOver(Journal, NodeId),
    Stopped(String),
}

impl Holder {
    /// The journal to read, whoever manages the jobs; `None` before the first job.
    fn read(&self) -> Result<Option<&Journal>, AuthorityError> {
        match self {
            Holder::Absent => Ok(None),
            Holder::Open(journal) | Holder::HandedOver(journal, _) => Ok(Some(journal)),
            Holder::Stopped(reason) => Err(AuthorityError::Unavailable(reason.clone())),
        }
    }

    /// The journal for work that may change it, or that only reads it.
    fn lent(&mut self, writes: bool) -> Result<Option<&mut Journal>, AuthorityError> {
        match self {
            Holder::HandedOver(_, by) if writes => Err(AuthorityError::HandedOver(*by)),
            Holder::Open(journal) | Holder::HandedOver(journal, _) => Ok(Some(journal)),
            Holder::Absent => Ok(None),
            Holder::Stopped(reason) => Err(AuthorityError::Unavailable(reason.clone())),
        }
    }

    /// The journal to write; `None` before the first job.
    fn write(&mut self) -> Result<Option<&mut Journal>, AuthorityError> {
        self.lent(true)
    }
}

/// The journal as this machine may use it: to read once it handed the jobs
/// over.
fn holding(journal: Journal) -> Result<Holder, CommitError> {
    let manager = journal.succession()?.manager();
    Ok(if manager == journal.authority()? {
        Holder::Open(journal)
    } else {
        tracing::info!(%manager, "another machine manages the jobs of this journal");
        Holder::HandedOver(journal, manager)
    })
}

/// Opens and recovers an existing journal; nothing when there is none.
/// The journal's ids are published once it opens, before `verify`.
fn open_existing(place: &Place, ids: &watch::Sender<Ids>) -> Holder {
    let path = place.journal();
    match path.try_exists() {
        Ok(true) => {}
        Ok(false) => {
            ids.send_replace(Ids::Known(HashSet::new()));
            return Holder::Absent;
        }
        Err(e) => {
            let e = format!("{}: {e}", path.display());
            ids.send_replace(Ids::Unreadable(e.clone()));
            return stopped(&e);
        }
    }
    let started = std::time::Instant::now();
    let opened = Journal::open(&path)
        .map_err(|e| e.to_string())
        .and_then(|journal| match journal.jobs() {
            Ok(jobs) => Ok((journal, jobs)),
            Err(e) => Err(e.to_string()),
        });
    let mut journal = match opened {
        Ok((journal, jobs)) => {
            ids.send_replace(Ids::Known(jobs.into_iter().collect()));
            journal
        }
        Err(e) => {
            ids.send_replace(Ids::Unreadable(e.clone()));
            return stopped(&e);
        }
    };
    if let Some(limits) = &place.runner_limits {
        limits.apply(&mut journal);
    }
    match journal.verify() {
        Ok(report) => tracing::info!(
            jobs = report.jobs,
            events = report.events,
            "managed journal verified"
        ),
        Err(e) => return stopped(&e),
    }
    // Only its manager acts on what the journal leaves open. This node may
    // have learned of a hand-over and stopped before the journal had it.
    let learned = journal
        .succession()
        .map(|own| own.lineage())
        .map_err(|e| e.to_string())
        .and_then(|list| {
            let mut known = crate::managers::read(&place.managers).map_err(|e| e.to_string())?;
            match known.remove(&list) {
                Some(now) => learn(place, &mut journal, &now),
                None => Ok(()),
            }
        });
    if let Err(e) = learned {
        return stopped(&e);
    }
    let mut journal = match holding(journal) {
        Ok(Holder::Open(journal)) => journal,
        Ok(holder) => return holder,
        Err(e) => return stopped(&e),
    };
    // No attempt records a process group yet (an executor reports one in
    // M3), so nothing can be verified gone or running: attempts stay as
    // they are, and only dispatched operations change, to unknown.
    match journal.recover(now_ms(), |_| Liveness::CannotTell) {
        Ok(recovery) => {
            for (job, operation) in &recovery.unknown {
                tracing::warn!(%job, %operation, "a dispatched operation's outcome is unknown after the restart");
            }
            for (job, operation) in &recovery.to_dispatch {
                tracing::info!(%job, %operation, "an accepted operation waits for its dispatch");
            }
        }
        Err(e) => return stopped(&e),
    }
    tracing::info!(
        took_ms = started.elapsed().as_millis(),
        "managed authority recovered"
    );
    Holder::Open(journal)
}

fn stopped(e: &dyn std::fmt::Display) -> Holder {
    tracing::error!(error = %e, "the managed authority stopped; managed commands are refused until the journal is repaired");
    Holder::Stopped(e.to_string())
}

/// The authority's thread: recovery first, then one call at a time.
#[allow(
    clippy::too_many_lines,
    reason = "one arm per call reads better than a helper per arm"
)]
fn serve(
    place: &Place,
    mut queue: mpsc::Receiver<Call>,
    ids: &watch::Sender<Ids>,
    committed: &watch::Sender<u64>,
    changes: &Changes,
) {
    let mut holder = open_existing(place, ids);
    // Names the job that changed, or none when it can be any.
    let bump = |job: Option<JobId>| {
        changes.mark(job);
        committed.send_modify(|n| *n = n.wrapping_add(1));
    };
    let mut presence = Presence::default();
    if let Holder::Open(journal) = &holder {
        track_live(place, journal, &mut presence, mono_ms());
    }
    while let Some(call) = queue.blocking_recv() {
        match call {
            Call::With { create, how, work } => {
                if create && matches!(holder, Holder::Absent) {
                    match self::create(place) {
                        Ok(journal) => holder = Holder::Open(journal),
                        Err(e) => {
                            work(Err(e))();
                            continue;
                        }
                    }
                }
                let answer = work(holder.lent(how != Use::Read).and_then(|journal| {
                    journal
                        .ok_or_else(|| AuthorityError::Unavailable("no managed journal yet".into()))
                }));
                if how == Use::Write {
                    bump(None);
                }
                answer();
            }
            Call::Derived(work) => {
                let answer = work(place, &mut holder, &mut presence);
                bump(None);
                answer();
            }
            Call::Read(work) => work(holder.read()),
            Call::HandOver(now, reply) => {
                let fenced = matches!(holder, Holder::HandedOver(..));
                let answer = hand_over(place, &mut holder, ids, &now);
                match &holder {
                    Holder::HandedOver(..) => presence = Presence::default(),
                    Holder::Open(journal) if fenced => {
                        track_live(place, journal, &mut presence, mono_ms());
                    }
                    _ => {}
                }
                if !matches!(answer, Ok(Word::Known)) {
                    bump(None);
                }
                let _ = reply.send(answer);
            }
            Call::TakeOver(copy, next, reply) => {
                let answer = take_over(place, &mut holder, ids, &copy, &next);
                presence = Presence::default();
                if let Holder::Open(journal) = &holder {
                    track_live(place, journal, &mut presence, mono_ms());
                }
                bump(None);
                let _ = reply.send(answer);
            }
            Call::PrepareConsumer(key, plan, inputs, reply) => {
                let answer = consumer_journal(&mut holder, &key).and_then(|journal| {
                    Ok(match journal.checkpoint_consumer(&key, &plan, inputs)? {
                        CheckpointConsumerState::Admitted(answer) => {
                            ConsumerPreparation::Replay(answer)
                        }
                        CheckpointConsumerState::Prepare(pairs) => {
                            ConsumerPreparation::Assemble(pairs, new_ids(place, journal)?)
                        }
                    })
                });
                let _ = reply.send(answer);
            }
            Call::AdmitConsumer(key, plan, source, fresh, reply) => {
                let (snapshot, pairs) = source.into_parts();
                let answer = consumer_journal(&mut holder, &key).and_then(|journal| {
                    if place.standalone(fresh.job) {
                        return Err(AuthorityError::Standalone(fresh.job));
                    }
                    Ok(journal.admit_checkpoint_consumer(&key, &plan, pairs, snapshot, fresh)?)
                });
                if let Ok(Answer {
                    result: StoredResult::Accepted(accepted),
                    replayed: false,
                    ..
                }) = &answer
                {
                    ids.send_modify(|ids| {
                        if let Ids::Known(set) = ids {
                            set.insert(accepted.job);
                        }
                    });
                    bump(Some(accepted.job));
                }
                let _ = reply.send(answer);
            }
            Call::SubmitGroup(group, reply) => {
                let result = submit_group(place, &mut holder, group);
                if let Ok(answers) = &result {
                    ids.send_modify(|ids| {
                        if let Ids::Known(set) = ids {
                            for answer in answers {
                                if let StoredResult::Accepted(op) = &answer.result {
                                    set.insert(op.job);
                                }
                            }
                        }
                    });
                    for answer in answers {
                        if let StoredResult::Accepted(op) = &answer.result {
                            note(place, &mut presence, op.job, &op.events, mono_ms());
                        }
                    }
                    if answers.iter().any(|a| !a.replayed) {
                        bump(None);
                    }
                }
                let _ = reply.send(result);
            }
            Call::Submit(envelope, reply) => {
                let answer = submit(place, &mut holder, &envelope);
                bump(match &answer {
                    Ok(Answer {
                        result: StoredResult::Accepted(accepted),
                        ..
                    }) => Some(accepted.job),
                    _ => None,
                });
                // Published before the answer, so no caller that saw the
                // job made can look its id up and miss it.
                if let Ok(Answer {
                    result: StoredResult::Accepted(accepted),
                    ..
                }) = &answer
                {
                    ids.send_modify(|ids| {
                        if let Ids::Known(set) = ids {
                            set.insert(accepted.job);
                        }
                    });
                    note(
                        place,
                        &mut presence,
                        accepted.job,
                        &accepted.events,
                        mono_ms(),
                    );
                }
                let _ = reply.send(answer);
            }
            Call::Observe(job, observation, require_grant, reply) => {
                let answer = open(&mut holder, job).and_then(|j| {
                    Ok(if require_grant {
                        j.observe_requiring_grant(job, &observation, now_ms())?
                    } else {
                        j.observe_authority(job, &observation, now_ms())?
                    })
                });
                if let Ok(t) = &answer {
                    note(place, &mut presence, job, &t.events, mono_ms());
                }
                if !answer.as_ref().is_err_and(|error| {
                    error.runner_capacity()
                        || error.runner_probe_deferred()
                        || error.no_runner_grant()
                }) {
                    bump(Some(job));
                }
                let _ = reply.send(answer);
            }
            Call::Mark(job, operation, mark, reply) => {
                let answer = open(&mut holder, job)
                    .and_then(|j| Ok(j.mark_authority(job, operation, mark, now_ms())?));
                bump(Some(job));
                let _ = reply.send(answer);
            }
            Call::Report(token, from, observation, reply) => {
                let from = from.unwrap_or(place.node);
                let answer = match &mut holder {
                    Holder::Absent => Ok(Err(FenceVerdict::UnknownJob)),
                    Holder::HandedOver(..) => Ok(Err(FenceVerdict::Superseded { by: None })),
                    _ => open(&mut holder, token.job).and_then(|j| {
                        presence_of(place, j, &mut presence, from, &token);
                        Ok(j.observe(&token, Some(from), &observation, now_ms())?)
                    }),
                };
                if let Ok(Ok(t)) = &answer {
                    note(place, &mut presence, token.job, &t.events, mono_ms());
                }
                bump(Some(token.job));
                let _ = reply.send(answer);
            }
            Call::Fenced(token, path, from, write) => {
                let from = from.unwrap_or(place.node);
                let fenced = match &mut holder {
                    Holder::Absent => Ok(Err(FenceVerdict::UnknownJob)),
                    Holder::HandedOver(..) => Ok(Err(FenceVerdict::Superseded { by: None })),
                    _ => open(&mut holder, token.job).and_then(|j| {
                        presence_of(place, j, &mut presence, from, &token);
                        Ok(j.fence(&token, path, Some(from), now_ms())?)
                    }),
                };
                // The write runs here, before the next call is taken.
                let answer = write(fenced);
                bump(Some(token.job));
                answer();
            }
            Call::Acknowledge(job, ack, reply) => {
                let answer =
                    open(&mut holder, job).and_then(|j| Ok(j.acknowledge(job, &ack, now_ms())?));
                bump(Some(job));
                let _ = reply.send(answer);
            }
            Call::PlanLaunch(job, attempt, reply) => {
                let answer = open(&mut holder, job).and_then(|journal| {
                    crate::dispatch::current_launch(journal, job, attempt, place.node)
                });
                match &answer {
                    Ok(crate::dispatch::CurrentLaunch::Send(_)) => {
                        presence.sending(attempt, mono_ms());
                    }
                    Ok(crate::dispatch::CurrentLaunch::Ask(_)) => presence.asking(attempt),
                    _ => {}
                }
                let _ = reply.send(answer);
            }
            Call::Asked(attempt, accepted, reply) => {
                presence.asked(attempt, accepted, mono_ms());
                let _ = reply.send(Ok(()));
            }
            Call::RefusedCapacity(from, token, reply) => {
                let answer = open(&mut holder, token.job).and_then(|journal| {
                    let state = journal.job(token.job)?;
                    if from != place.node
                        && fence(state.as_ref(), &token, Some(from)) == FenceVerdict::Live
                        && state
                            .as_ref()
                            .and_then(|s| s.attempt(token.attempt))
                            .is_some_and(|a| a.status == AttemptStatus::Granted)
                    {
                        presence.refused_capacity(token.attempt);
                    }
                    Ok(())
                });
                let _ = reply.send(answer);
            }
            // A heartbeat or a tick moves the counter only when it wrote,
            // so an idle authority wakes no facade watch (ADR 0028). Each
            // call moves it before it answers, so a caller that saw its
            // answer sees the counter moved.
            Call::Heartbeat(from, beat, reply) => {
                let mut wrote = false;
                let answer = heartbeat(place, &mut holder, &mut presence, from, &beat, &mut wrote);
                if wrote {
                    bump(None);
                }
                let _ = reply.send(answer);
            }
            Call::Tick(now, gate, reply) => {
                let mut wrote = false;
                let answer = tick(
                    place,
                    &mut holder,
                    &mut presence,
                    now,
                    gate.as_ref(),
                    &mut wrote,
                );
                if wrote {
                    bump(None);
                }
                let _ = reply.send(answer);
            }
            Call::RecoverAfterProof(evidence, proof, reply) => {
                let job = evidence.job;
                let answer = open(&mut holder, job).and_then(|journal| {
                    recover_after_proof(place, journal, &mut presence, evidence, proof)
                });
                // The proof may already be durable if later recovery work
                // failed. Wake dispatch on that path as well.
                if !matches!(answer, Ok(false)) {
                    bump(Some(job));
                }
                let _ = reply.send(answer);
            }
            Call::LeaveLimited(token, node, reply) => {
                let answer = open(&mut holder, token.job)
                    .and_then(|journal| leave_limited(place, journal, &mut presence, token, node));
                // As above: the first of its writes may stand alone.
                if !matches!(answer, Ok(false)) {
                    bump(Some(token.job));
                }
                let _ = reply.send(answer);
            }
            Call::Job(job, reply) => {
                let _ = reply.send(holder.read().and_then(|journal| match journal {
                    Some(journal) => Ok(journal.job(job)?),
                    None => Ok(None),
                }));
            }
            Call::List(reply) => {
                let _ = reply.send(list(&holder));
            }
            Call::Pending(fair_dispatch, reply) => {
                let _ = reply.send((|| {
                    // Another machine does what these jobs still wait for.
                    if matches!(holder, Holder::HandedOver(..)) {
                        return Ok(Vec::new());
                    }
                    if let Holder::Open(journal) = &holder
                        && !journal.has_accepted_operations()?
                    {
                        return Ok(Vec::new());
                    }
                    let mut jobs = open_jobs::list(&holder, fair_dispatch)?;
                    if fair_dispatch && let Holder::Open(journal) = &holder {
                        fair::order(journal, &mut jobs)?;
                    }
                    fair::restricted_first(&mut jobs);
                    Ok(pending(&jobs))
                })());
            }
        }
    }
}

/// The accepted effects of `jobs`: grants that may still be dispatched
/// and M5 commands still `accepted`.
fn pending(jobs: &[ManagedState]) -> Vec<PendingEffect> {
    let mut priority = preemption::Priority::default();
    let mut out = Vec::new();
    for state in jobs {
        for op in &state.operations {
            priority.observe(state, op);
            let waits = match op.kind {
                CommandKind::StartAttempt => state.grant_may_dispatch(op.id),
                _ => op.status == OperationStatus::Accepted,
            };
            if waits {
                out.push(PendingEffect {
                    job: state.job.id,
                    operation: op.id,
                    kind: op.kind,
                    create_pin: (op.kind == CommandKind::CreateJob)
                        .then_some(state.job.policy.placement.pin)
                        .flatten(),
                });
            }
        }
    }
    priority.apply(jobs, &mut out);
    out
}

/// The open journal; with none yet, `job` is a job the authority does not have.
fn open(holder: &mut Holder, job: JobId) -> Result<&mut Journal, AuthorityError> {
    holder
        .write()?
        .ok_or_else(|| CommitError::Domain(DomainError::UnknownJob { job }).into())
}

fn list(holder: &Holder) -> Result<Vec<ManagedState>, AuthorityError> {
    match holder.read()? {
        Some(journal) => job_states(journal, journal.jobs()?),
        None => Ok(Vec::new()),
    }
}

/// What a succession says to the manager of a journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Word {
    /// Nothing it did not know, or it is about another list.
    Known,
    /// It goes on, under a later term that it gave itself and that this
    /// journal, put back since, does not have.
    GoesOn,
    /// Another machine manages the jobs.
    Replaced,
    /// This machine manages them again after another one did, and this
    /// journal, put back since, is from before that.
    Outdated,
}

/// Why nothing is done with a journal that is `Word::Outdated`: every
/// machine would refuse what it sends out, and nothing would say why.
const OUTDATED: &str = "this list of jobs is an old copy: another machine managed the jobs after it was made and gave them back. Put a newer copy in its place, or move it away to begin a new list";

fn word(place: &Place, journal: &Journal, now: &Succession) -> Result<Word, CommitError> {
    let known = journal.succession()?;
    Ok(
        if now.lineage() != known.lineage() || now.standing() <= known.standing() {
            Word::Known
        } else if now.manager() != place.node {
            Word::Replaced
        } else if journal.may_go_on(now)? {
            Word::GoesOn
        } else if known.manager() == place.node {
            Word::Outdated
        } else {
            // The jobs come back from the other machine, and `take_over`
            // brings the journal that says so.
            Word::Known
        },
    )
}

/// Writes into the journal what `now` says about who manages its jobs.
fn learn(place: &Place, journal: &mut Journal, now: &Succession) -> Result<(), String> {
    match word(place, journal, now).map_err(|e| e.to_string())? {
        Word::Known => Ok(()),
        Word::GoesOn => journal.go_on(now).map_err(|e| e.to_string()),
        Word::Replaced => journal.retire(now).map_err(|e| e.to_string()),
        Word::Outdated => Err(OUTDATED.to_owned()),
    }
}

/// Makes `copy` the journal of this machine, which manages its jobs under
/// `next` from now on. Returns where the journal it had is kept.
fn take_over(
    place: &Place,
    holder: &mut Holder,
    ids: &watch::Sender<Ids>,
    copy: &[u8],
    next: &Succession,
) -> Result<Option<PathBuf>, AuthorityError> {
    match &*holder {
        Holder::Absent => private_dir(place)?,
        Holder::Open(journal) => {
            if journal.succession()? == *next {
                return Ok(None);
            }
            let unfinished = journal.unfinished()?;
            if unfinished > 0 {
                return Err(AuthorityError::OwnJobs { unfinished });
            }
        }
        Holder::HandedOver(..) => {}
        Holder::Stopped(reason) => return Err(AuthorityError::Unavailable(reason.clone())),
    }
    // The file must not be open while another takes its name.
    drop(std::mem::replace(holder, Holder::Absent));
    let adopted = Journal::adopt(&place.journal(), copy, place.node, next, now_ms());
    *holder = open_existing(place, ids);
    let before = adopted?;
    match holder {
        Holder::Stopped(reason) => Err(AuthorityError::Unavailable(reason.clone())),
        // This node knows of a later manager.
        Holder::HandedOver(_, by) => Err(AuthorityError::HandedOver(*by)),
        Holder::Open(_) | Holder::Absent => Ok(before),
    }
}

/// Ends this machine's part when `now` says that another one manages the
/// jobs of this journal.
fn hand_over(
    place: &Place,
    holder: &mut Holder,
    ids: &watch::Sender<Ids>,
    now: &Succession,
) -> Result<Word, AuthorityError> {
    let (Holder::Open(journal) | Holder::HandedOver(journal, _)) = holder else {
        return Ok(Word::Known);
    };
    let word = word(place, journal, now)?;
    match word {
        Word::Known => {}
        Word::Outdated => *holder = stopped(&OUTDATED),
        Word::GoesOn => {
            journal.go_on(now)?;
            if matches!(holder, Holder::HandedOver(..)) {
                drop(std::mem::replace(holder, Holder::Absent));
                *holder = open_existing(place, ids);
            }
        }
        Word::Replaced => {
            let kept = journal.retire(now);
            // Whether or not the disk took it, this machine writes no more.
            // The next start reads it from what the node keeps of managers.
            if let Holder::Open(journal) | Holder::HandedOver(journal, _) =
                std::mem::replace(holder, Holder::Absent)
            {
                *holder = Holder::HandedOver(journal, now.manager());
            }
            kept?;
        }
    }
    Ok(word)
}

pub(crate) fn job_states(
    journal: &Journal,
    ids: Vec<JobId>,
) -> Result<Vec<ManagedState>, AuthorityError> {
    let mut out = Vec::with_capacity(ids.len());
    for job in ids {
        if let Some(state) = journal.job(job)? {
            out.push(state);
        }
    }
    Ok(out)
}

fn ulid() -> [u8; 16] {
    Ulid::generate().to_bytes()
}

/// Tracks every live attempt of a remote node the journal holds, at the
/// authority's start (`now` on the monotonic clock): each is overdue
/// `UNAVAILABLE_AFTER_MS` from now unless a heartbeat arrives first, and
/// one the journal says is `unknown` for want of heartbeats is tracked as
/// unavailable, so its heartbeat brings it back and its recovery policy
/// still runs after the restart (ADR 0028).
fn track_live(place: &Place, journal: &Journal, presence: &mut Presence, now: u64) {
    let Ok(jobs) = journal.jobs() else {
        return;
    };
    for job in jobs {
        let Ok(Some(state)) = journal.job(job) else {
            continue;
        };
        for attempt in state.attempts.iter().filter(|a| a.status.may_run()) {
            let ResourceRef::Node { node } = attempt.resource;
            // What this node runs for itself does not beat. What the last
            // manager ran on it ended, and only its silence says so.
            if node == place.node && !matches!(journal.handed_over(attempt.id), Ok(true)) {
                continue;
            }
            if attempt.status == AttemptStatus::Unknown && attempt.unavailable_since_ms.is_some() {
                presence.track_unavailable(job, attempt.id, attempt.generation, node, now);
            } else {
                presence.track(job, attempt.id, attempt.generation, node, now);
            }
        }
    }
}

/// Keeps the presence in step with what a committed transition did to the
/// job's attempts: a grant to a remote node is tracked from `now` (on the
/// monotonic clock); an attempt that ended or lost its grant is forgotten.
fn note(place: &Place, presence: &mut Presence, job: JobId, events: &[ManagedEvent], now: u64) {
    for event in events {
        match event {
            ManagedEvent::AttemptGranted {
                attempt,
                resource: ResourceRef::Node { node },
                generation,
                ..
            } if *node != place.node => {
                presence.track(job, *attempt, *generation, *node, now);
                // Only placement creates grants owned by dispatch. Manual
                // StartAttempt and replayed grants may already be running.
                if events
                    .iter()
                    .any(|e| matches!(e, ManagedEvent::PlacementDecided { .. }))
                {
                    presence.queued(*attempt);
                }
            }
            ManagedEvent::AttemptObserved {
                attempt,
                status: AttemptStatus::Running,
                ..
            } => {
                presence.started(*attempt, now);
            }
            ManagedEvent::AttemptObserved {
                attempt, status, ..
            } if !status.may_run() => presence.forget(*attempt),
            ManagedEvent::GrantSuperseded { attempt, .. } => presence.forget(*attempt),
            _ => {}
        }
    }
}

/// A heartbeat token or a covered write from `from` for `token` is
/// presence (ADR 0028). An attempt the authority made `unknown` for want
/// of heartbeats, granted to `from` at the job's generation, is observed
/// `ResourceReachable` first, so the write or the fence that follows meets
/// a `running` attempt: `unknown` means the authority could not tell, and
/// the node it granted to is telling it now. A reachable tracked attempt
/// has its presence refreshed without a read; a live grant the start scan
/// did not see (one made while the journal was stopped) is tracked from
/// here. A write from this node is never presence: nothing on this node
/// heartbeats. Writes nothing else; a failed observation is logged and
/// the fence then answers as the journal stands. Returns whether it
/// committed the observation.
fn presence_of(
    place: &Place,
    journal: &mut Journal,
    presence: &mut Presence,
    from: NodeId,
    token: &GrantToken,
) -> bool {
    if from == place.node {
        return false;
    }
    let (now, wall) = (mono_ms(), now_ms());
    if presence.seen(from, token, now, wall) {
        return false;
    }
    // Not tracked, or unavailable: the journal decides.
    let state = match journal.job(token.job) {
        Ok(Some(state)) => state,
        Ok(None) => return false,
        Err(e) => {
            tracing::warn!(job = %token.job, error = %e, "a write's presence was not read");
            return false;
        }
    };
    let Some(attempt) = state.attempt(token.attempt) else {
        return false;
    };
    let ResourceRef::Node { node } = attempt.resource;
    if node != from
        || attempt.generation != token.generation
        || attempt.generation != state.job.generation
    {
        return false;
    }
    let mut wrote = false;
    match attempt.status {
        AttemptStatus::Unknown if attempt.unavailable_since_ms.is_some() => {
            // Buffered heartbeats and reports cannot revive a VM after a
            // verified provider stop. On a read error keep it fenced.
            if !matches!(journal.runner_stop_confirmed(token.attempt), Ok(false))
                || !matches!(journal.runner_model_fenced(token.attempt), Ok(false))
            {
                return false;
            }
            let back = Observation::ResourceReachable {
                attempt: token.attempt,
                generation: token.generation,
            };
            let recorded = journal.observe_authority(token.job, &back, wall);
            observed_span(place, token.job, &back, &recorded);
            match recorded {
                Ok(t) => wrote = !t.events.is_empty(),
                Err(e) => {
                    tracing::warn!(job = %token.job, attempt = %token.attempt, error = %e, "a returned attempt was not recorded");
                    return false;
                }
            }
        }
        AttemptStatus::Granted | AttemptStatus::Running => {}
        _ => return false,
    }
    presence.track(token.job, token.attempt, token.generation, from, now);
    presence.returned(token.attempt, now, wall);
    wrote
}

/// Answers a heartbeat: each token of a running heartbeat from the node
/// its attempt was granted to is presence (`presence_of`), then every
/// token gets its fence verdict from the projection. No other write.
fn heartbeat(
    place: &Place,
    holder: &mut Holder,
    presence: &mut Presence,
    from: NodeId,
    beat: &Heartbeat,
    wrote: &mut bool,
) -> Result<HeartbeatAnswer, AuthorityError> {
    let all = |verdict: &FenceVerdict| {
        Ok(HeartbeatAnswer {
            verdicts: beat
                .attempts
                .iter()
                .map(|t| (t.attempt, verdict.clone()))
                .collect(),
            decision: None,
        })
    };
    let journal = match holder {
        Holder::Open(journal) => journal,
        Holder::Absent => return all(&FenceVerdict::UnknownJob),
        Holder::HandedOver(..) => return all(&FenceVerdict::Superseded { by: None }),
        Holder::Stopped(reason) => return Err(AuthorityError::Unavailable(reason.clone())),
    };
    let mut verdicts = Vec::with_capacity(beat.attempts.len());
    for token in &beat.attempts {
        // A presentation after a restart names grants the node no longer
        // runs: it is answered, never taken as presence.
        if beat.running {
            *wrote |= presence_of(place, journal, presence, from, token);
        }
        let state = journal.job(token.job)?;
        verdicts.push((token.attempt, fence(state.as_ref(), token, Some(from))));
    }
    Ok(HeartbeatAnswer {
        verdicts,
        decision: None,
    })
}

/// One tick at `now` on the monotonic clock: every overdue attempt is
/// observed `ResourceUnavailable` (the record carries the wall clock), and
/// the recovery policy runs for each attempt that has been unavailable for
/// `UNAVAILABLE_AFTER_MS`. `wrote` says whether anything was committed.
fn tick(
    place: &Place,
    holder: &mut Holder,
    presence: &mut Presence,
    now: u64,
    gate: Option<&Gate>,
    wrote: &mut bool,
) -> Result<Ticked, AuthorityError> {
    let journal = match holder {
        Holder::Open(journal) => journal,
        Holder::Absent | Holder::HandedOver(..) => return Ok(Ticked::default()),
        Holder::Stopped(reason) => return Err(AuthorityError::Unavailable(reason.clone())),
    };
    let wall = now_ms();
    let mut out = Ticked::default();
    for o in presence.overdue(now) {
        let unavailable = Observation::ResourceUnavailable {
            attempt: o.attempt,
            generation: o.generation,
            last_heartbeat_ms: o.last_heartbeat_ms,
            at_ms: wall,
        };
        let recorded = journal.observe_authority(o.job, &unavailable, wall);
        observed_span(place, o.job, &unavailable, &recorded);
        match recorded {
            Ok(t) => {
                *wrote |= !t.events.is_empty();
                presence.mark_unavailable(o.attempt, now);
                out.overdue.push(o);
            }
            Err(CommitError::Domain(_)) => presence.forget(o.attempt),
            Err(e) => return Err(e.into()),
        }
    }
    for o in presence.unavailable(now) {
        out.waiting.extend(recover(
            place,
            journal,
            presence,
            &o,
            (now, wall),
            gate,
            wrote,
        )?);
    }
    Ok(out)
}

/// The lost attempts another machine can take now.
type Gate = HashSet<AttemptId>;

/// What one tick found.
#[derive(Debug, Default)]
pub(crate) struct Ticked {
    overdue: Vec<Overdue>,
    /// Lost attempts that restart once another machine can take them.
    pub(crate) waiting: Vec<Replaceable>,
}

/// A lost attempt whose job restarts from `from` when a machine other than
/// `lost` can run it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Replaceable {
    pub(crate) job: JobId,
    pub(crate) attempt: AttemptId,
    pub(crate) task: TaskId,
    pub(crate) lost: NodeId,
    pub(crate) from: SnapshotId,
}

/// The key of the authority's own `Recover` for an attempt, derived from
/// the attempt and its generation, so a restart after a crash replays the
/// same operation and never grants twice.
fn recover_key(
    job: JobId,
    attempt: AttemptId,
    generation: fabric_core::managed::Generation,
) -> OperationKey {
    OperationKey::parse(&format!("recover.{job}.{attempt}.{}", generation.get()))
        .unwrap_or_else(|_| OperationKey::parse("recover").unwrap_or_else(|_| unreachable_key()))
}

fn unreachable_key() -> OperationKey {
    // "recover" is within the key grammar; this arm never runs.
    OperationKey::parse("r").unwrap_or_else(|_| std::process::abort())
}

/// Records a typed loss proof, then immediately evaluates the existing
/// recovery policy against the acknowledged checkpoint.
fn recover_after_proof(
    place: &Place,
    journal: &mut Journal,
    presence: &mut Presence,
    evidence: LossEvidence,
    proof: LossProof,
) -> Result<bool, AuthorityError> {
    let LossEvidence {
        job,
        attempt,
        operation,
        node,
    } = evidence;
    let (now, wall) = (mono_ms(), now_ms());
    let Some(state) = journal.job(job)? else {
        return Ok(false);
    };
    let Some(active) = state.attempt(attempt) else {
        return Ok(false);
    };
    let generation = active.generation;
    let transition = match proof {
        LossProof::ProviderStop => {
            journal.record_provider_stop(job, attempt, operation, node, wall)?
        }
        LossProof::IdleModelGate => {
            journal.record_idle_model_fence(job, attempt, operation, node, wall)?
        }
    };
    if transition.is_none() {
        return Ok(false);
    }
    presence.track_unavailable(job, attempt, generation, node, now);
    presence.mark_unavailable(attempt, now);
    match proof {
        LossProof::ProviderStop => {
            tracing::info!(%job, %attempt, %node, "confirmed provider stop");
        }
        LossProof::IdleModelGate => {
            tracing::info!(%job, %attempt, %node, "durable model request fence");
        }
    }
    recover(
        place,
        journal,
        presence,
        &Overdue {
            job,
            attempt,
            generation,
            last_heartbeat_ms: None,
        },
        (now, wall),
        None,
        &mut false,
    )?;
    Ok(true)
}

/// The attempt of `token` is live on `node` and its turn is over at a usage
/// limit. In one turn of this thread the node is recorded as unavailable to
/// it and the recovery policy runs, as after a proven loss, so the grant
/// passes to the restart before any other report is judged. A policy that
/// declines leaves the attempt `unknown`; the runner's own report then
/// brings it back and ends it.
fn leave_limited(
    place: &Place,
    journal: &mut Journal,
    presence: &mut Presence,
    token: GrantToken,
    node: NodeId,
) -> Result<bool, AuthorityError> {
    let GrantToken {
        job,
        attempt,
        generation,
    } = token;
    if fence(journal.job(job)?.as_ref(), &token, Some(node)) != FenceVerdict::Live {
        return Ok(false);
    }
    let (now, wall) = (mono_ms(), now_ms());
    let unavailable = Observation::ResourceUnavailable {
        attempt,
        generation,
        last_heartbeat_ms: Some(wall),
        at_ms: wall,
    };
    let recorded = journal.observe_authority(job, &unavailable, wall);
    observed_span(place, job, &unavailable, &recorded);
    recorded?;
    presence.track_unavailable(job, attempt, generation, node, now);
    presence.mark_unavailable(attempt, now);
    let limited = Overdue {
        job,
        attempt,
        generation,
        last_heartbeat_ms: Some(wall),
    };
    recover(
        place,
        journal,
        presence,
        &limited,
        (now, wall),
        None,
        &mut false,
    )?;
    Ok(journal
        .job(job)?
        .and_then(|state| state.attempt(attempt).map(|a| a.status.clone()))
        .is_some_and(|status| matches!(status, AttemptStatus::Superseded { .. })))
}

/// Runs the recovery policy for one attempt that has been unavailable for
/// the threshold (ADR 0028): under `Block` nothing; under
/// a restart policy the pure decision, judged by the attempt's
/// own task, then the `Recover` it names under its derived key, or the
/// reason it did not restart, recorded once per silence and reason. The
/// `Recover` takes the grant; its failover is placed by the dispatch with
/// the M5 placement, the unavailable node excluded, and granted like a
/// continue (`dispatch::place_failover`). Under `RestartFromSource` a
/// closed `gate` keeps the grant and returns what would be replaced: with no
/// other machine to take the job, the silent one may still come back and
/// finish it. `now` is the monotonic clock, `wall` the time the records carry.
fn recover(
    place: &Place,
    journal: &mut Journal,
    presence: &mut Presence,
    o: &Overdue,
    (now, wall): (u64, u64),
    gate: Option<&Gate>,
    wrote: &mut bool,
) -> Result<Option<Replaceable>, AuthorityError> {
    let Some(state) = journal.job(o.job)? else {
        presence.forget(o.attempt);
        return Ok(None);
    };
    let Some(attempt) = state.attempt(o.attempt) else {
        presence.forget(o.attempt);
        return Ok(None);
    };
    if attempt.status != AttemptStatus::Unknown {
        presence.forget(o.attempt);
        return Ok(None);
    }
    if state.job.policy.recovery == RecoveryPolicy::Block {
        return Ok(None);
    }
    let Some(task) = state.task(attempt.task) else {
        presence.forget(o.attempt);
        return Ok(None);
    };
    let outcome = OutcomePolicy::of_task(task);
    let blockers: Vec<OperationId> = journal
        .replacement_blockers(o.job)?
        .iter()
        .map(Blocker::operation)
        .collect();
    let decided = recovery_decision(&state, o.attempt, outcome, &blockers);
    if let (Ok(Command::Recover { from, .. }), Some(gate)) = (&decided, gate)
        && state.job.policy.recovery == RecoveryPolicy::RestartFromSource
        && !gate.contains(&o.attempt)
    {
        let ResourceRef::Node { node: lost } = attempt.resource;
        return Ok(Some(Replaceable {
            job: o.job,
            attempt: o.attempt,
            task: attempt.task,
            lost,
            from: *from,
        }));
    }
    let reason = match decided {
        Ok(command) => {
            let envelope = Envelope {
                key: recover_key(o.job, o.attempt, o.generation),
                job: Some(o.job),
                expected: None,
                body: command,
            };
            let ids = NewIds {
                job: o.job,
                task: TaskId::from_bytes(ulid()),
                attempt: AttemptId::from_bytes(ulid()),
                operation: OperationId::from_bytes(ulid()),
                at_ms: wall,
            };
            let span = place
                .trace
                .on()
                .then(|| crate::otel::hooks::command_begin(&envelope));
            let answer = journal.submit(&envelope, ids).map_err(AuthorityError::from);
            if let Some(mut span) = span {
                crate::otel::hooks::command_end(&mut span, answer.as_ref());
                place.trace.emit(span);
            }
            let answer = answer?;
            *wrote |= !answer.replayed;
            match answer.result {
                StoredResult::Accepted(accepted) => {
                    tracing::info!(job = %o.job, attempt = %o.attempt, operation = %accepted.operation, "recovered an unavailable attempt");
                    presence.forget(o.attempt);
                    note(place, presence, o.job, &accepted.events, now);
                    return Ok(None);
                }
                StoredResult::Rejected(DomainError::ReplacementBlocked { operation }) => {
                    RecoveryBlock::ReplacementBlocked {
                        blockers: vec![operation],
                    }
                }
                StoredResult::Rejected(other) => {
                    // Stored under the recover's derived key, so this
                    // silence never recovers by itself: recorded as the
                    // reason, then no longer judged.
                    tracing::warn!(job = %o.job, attempt = %o.attempt, refusal = %other, "the authority's recover was refused");
                    let reason = RecoveryBlock::Refused {
                        refusal: other.to_string(),
                    };
                    if presence.block_changed(o.attempt, &reason) {
                        blocked(place, journal, o, reason, wall)?;
                        *wrote = true;
                    }
                    presence.forget(o.attempt);
                    return Ok(None);
                }
            }
        }
        Err(reason) => reason,
    };
    if presence.block_changed(o.attempt, &reason) {
        blocked(place, journal, o, reason, wall)?;
        *wrote = true;
    }
    Ok(None)
}

/// Records why the policy did not recover `o`, with its span.
fn blocked(
    place: &Place,
    journal: &mut Journal,
    o: &Overdue,
    reason: RecoveryBlock,
    wall: u64,
) -> Result<(), AuthorityError> {
    let span_reason = place.trace.on().then(|| reason.clone());
    let recorded = journal
        .recovery_blocked(o.job, o.attempt, reason, wall)
        .map_err(AuthorityError::from);
    if let Some(reason) = span_reason {
        place.trace.emit(crate::otel::hooks::recovery_blocked(
            o.job,
            o.attempt,
            &reason,
            recorded.as_ref(),
        ));
    }
    recorded.map(|_| ())
}

/// Emits the span of an observation the authority made on its own
/// thread (ADR 0028): a tick's `ResourceUnavailable`, a returned
/// attempt's `ResourceReachable`.
fn observed_span(
    place: &Place,
    job: JobId,
    observation: &Observation,
    recorded: &Result<Transition, CommitError>,
) {
    if place.trace.on() {
        let mut span = crate::otel::hooks::observation_begin(job, observation);
        crate::otel::hooks::observation_committed(&mut span, recorded.as_ref());
        place.trace.emit(span);
    }
}

/// The body of [`Authority::submit_derived`] on the authority's thread.
fn derived<E>(
    place: &Place,
    holder: &mut Holder,
    presence: &mut Presence,
    key: &OperationKey,
    request: &[u8; 32],
    job: JobId,
    derive: impl FnOnce(&ManagedState, &Journal) -> Result<Envelope<Command>, E>,
) -> Result<Result<Answer, E>, AuthorityError> {
    let unknown = || -> AuthorityError {
        if place.standalone(job) {
            AuthorityError::Standalone(job)
        } else {
            CommitError::Domain(DomainError::UnknownJob { job }).into()
        }
    };
    let journal = holder.write()?.ok_or_else(unknown)?;
    match journal.keyed_request(key, request)? {
        KeyedRequest::Other => {
            return Err(
                CommitError::Domain(DomainError::OperationConflict { key: key.clone() }).into(),
            );
        }
        KeyedRequest::Same => {
            if let Some(answer) = journal.stored_answer(key)? {
                return Ok(Ok(answer));
            }
        }
        KeyedRequest::New => {}
    }
    let Some(state) = journal.job(job)? else {
        return Err(unknown());
    };
    let envelope = match derive(&state, journal) {
        Ok(envelope) => envelope,
        Err(e) => return Ok(Err(e)),
    };
    if envelope.key != *key || envelope.job != Some(job) {
        return Err(CommitError::Domain(DomainError::BadEnvelope).into());
    }
    journal.record_request(key, request)?;
    let answer = submit(place, holder, &envelope)?;
    // A continue grants the new attempt: it is tracked like any grant, so
    // its silence is seen (ADR 0028).
    if let StoredResult::Accepted(accepted) = &answer.result {
        note(place, presence, job, &accepted.events, mono_ms());
    }
    Ok(Ok(answer))
}

fn submit(
    place: &Place,
    holder: &mut Holder,
    envelope: &Envelope<Command>,
) -> Result<Answer, AuthorityError> {
    holder.write()?;
    if let Some(job) = envelope.job
        && place.standalone(job)
        && !matches!(holder, Holder::Open(j) if j.contains(job).unwrap_or(false))
    {
        return Err(AuthorityError::Standalone(job));
    }
    if matches!(holder, Holder::Absent) {
        if !matches!(envelope.body, Command::CreateJob { .. }) {
            // No journal, so no managed job and no stored key: refused
            // without a record, as any command for an unknown job would be.
            return Err(CommitError::Domain(match envelope.job {
                Some(job) => DomainError::UnknownJob { job },
                None => DomainError::BadEnvelope,
            })
            .into());
        }
        *holder = Holder::Open(create(place)?);
    }
    let Holder::Open(journal) = holder else {
        return Err(AuthorityError::Unavailable(
            "the journal did not open".into(),
        ));
    };
    let ids = new_ids(place, journal)?;
    Ok(journal.submit(envelope, ids)?)
}

fn submit_group(
    place: &Place,
    holder: &mut Holder,
    group: Vec<Envelope<Command>>,
) -> Result<Vec<Answer>, AuthorityError> {
    holder.write()?;
    if matches!(holder, Holder::Absent) {
        *holder = Holder::Open(create(place)?);
    }
    let Holder::Open(journal) = holder else {
        return Err(AuthorityError::Unavailable(
            "the journal did not open".into(),
        ));
    };
    let mut ready = Vec::with_capacity(group.len());
    for envelope in group {
        ready.push((envelope, new_ids(place, journal)?));
    }
    Ok(journal.submit_group(&ready)?)
}

fn new_ids(place: &Place, journal: &Journal) -> Result<NewIds, AuthorityError> {
    Ok(NewIds {
        job: fresh_job(place, journal)?,
        task: TaskId::from_bytes(ulid()),
        attempt: AttemptId::from_bytes(ulid()),
        operation: OperationId::from_bytes(ulid()),
        at_ms: now_ms(),
    })
}

fn consumer_journal<'a>(
    holder: &'a mut Holder,
    key: &OperationKey,
) -> Result<&'a mut Journal, AuthorityError> {
    holder
        .write()?
        .ok_or_else(|| CommitError::ConsumerUnreserved { key: key.clone() }.into())
}

/// Makes the directory of the journal, which only this user reads.
fn private_dir(place: &Place) -> Result<(), AuthorityError> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    match fs::DirBuilder::new().mode(0o700).create(&place.dir) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(source) => {
            return Err(OpenError::Io {
                path: place.dir.clone(),
                source,
            }
            .into());
        }
    }
    fs::set_permissions(&place.dir, fs::Permissions::from_mode(0o700)).map_err(|source| {
        OpenError::Io {
            path: place.dir.clone(),
            source,
        }
    })?;
    Ok(())
}

/// Makes the journal and its private directory for the first managed command.
fn create(place: &Place) -> Result<Journal, AuthorityError> {
    private_dir(place)?;
    tracing::info!(path = %place.journal().display(), "made the managed journal");
    let mut journal = Journal::create(&place.journal(), place.node, now_ms())?;
    if let Some(limits) = &place.runner_limits {
        limits.apply(&mut journal);
    }
    Ok(journal)
}

/// A job id neither a standalone job nor a managed one has.
fn fresh_job(place: &Place, journal: &Journal) -> Result<JobId, AuthorityError> {
    for _ in 0..ID_DRAWS {
        let job = JobId::from_bytes(ulid());
        if !place.standalone(job) && !journal.contains(job)? {
            return Ok(job);
        }
    }
    Err(AuthorityError::Unavailable(
        "no fresh job id after repeated draws".into(),
    ))
}

#[cfg(test)]
mod tests;
