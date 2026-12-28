//! What dispatch takes next is read from the open jobs alone, unless fair
//! dispatch is on. The answer is the one the state of every job gives, in
//! the same order, and a job that ended is not read for it.

use std::cell::RefCell;
use std::collections::BTreeSet;

use fabric_core::id::ChunkId;
use fabric_core::managed::placement::PlacementKind;
use fabric_core::managed::{
    AllowedFidelity, AttemptId, CheckpointCut, CoveredPath, ExitOutcome, Fidelity, HandoffBlocker,
    JobState, Note, ReceiptStatus, TaskClass, TaskOutcome, TaskReceipt, TaskState,
};

use super::*;
use crate::launch::fixture::{OTHER, OWN, REMOTE, World};

/// The oracle: what dispatch takes next, from the state of every job.
fn from_every_job(journal: &Journal, fair: bool) -> Result<Vec<PendingEffect>, AuthorityError> {
    let mut jobs = job_states(journal, journal.jobs()?)?;
    if fair {
        fair::order(journal, &mut jobs)?;
    }
    fair::restricted_first(&mut jobs);
    Ok(pending(&jobs))
}

/// Checks the authority's answer against the oracle, in journal order and
/// with fair dispatch, and returns the jobs of both answers.
async fn agree(world: &World, step: &str) -> [Vec<JobId>; 2] {
    let mut answers = [Vec::new(), Vec::new()];
    for (fair, jobs) in [false, true].into_iter().zip(&mut answers) {
        let expected = world
            .authority
            .read_journal(move |journal| {
                journal.map_or(Ok(Vec::new()), |journal| from_every_job(journal, fair))
            })
            .await
            .unwrap();
        let authority = world.authority.clone().with_fair_dispatch(fair);
        let answer = authority.pending().await.unwrap();
        assert_eq!(answer, expected, "{step}, fair dispatch: {fair}");
        jobs.extend(answer.into_iter().map(|effect| effect.job));
    }
    answers
}

fn before(jobs: &[JobId], first: JobId, second: JobId) -> bool {
    let at = |job| jobs.iter().position(|j| *j == job).unwrap();
    at(first) < at(second)
}

async fn running(world: &World, key: &str, node: NodeId) -> (JobId, AttemptId) {
    let job = world.created(key).await;
    let attempt = world.granted(job, node).await;
    world.started(job, attempt).await;
    (job, attempt)
}

async fn exited(world: &World, job: JobId, attempt: AttemptId, outcome: ExitOutcome) {
    let generation = world.state(job).await.attempt(attempt).unwrap().generation;
    let ended = Observation::Exited {
        attempt,
        generation,
        outcome,
    };
    world.authority.observe_authority(job, ended).await.unwrap();
}

async fn finished(world: &World, job: JobId, attempt: AttemptId) {
    exited(world, job, attempt, ExitOutcome::Succeeded).await;
    let finish = Command::FinishTask {
        task: world.state(job).await.job.primary,
        outcome: TaskOutcome::Succeeded,
    };
    let key = format!("finish-{job}");
    world.submit(job, &key, finish).await.unwrap();
}

async fn dispatched(world: &World, job: JobId, operation: OperationId) {
    world
        .authority
        .mark_authority(job, operation, OperationMark::Dispatched)
        .await
        .unwrap();
}

async fn cancel(world: &World, job: JobId) -> OperationId {
    let reason = "enough".into();
    let key = format!("cancel-{job}");
    world
        .submit(job, &key, Command::CancelJob { reason })
        .await
        .unwrap()
}

/// `source` yields its runner to `urgent`: the continue is accepted.
async fn yields(world: &World, source: JobId, attempt: AttemptId, urgent: JobId) -> OperationId {
    let key = format!("{}{source}:{attempt}:{urgent}", preemption::PREFIX);
    let body = Command::Continue {
        task: world.state(source).await.job.primary,
        fidelity: AllowedFidelity::DEFAULT,
        pin: None,
    };
    world.submit(source, &key, body).await.unwrap()
}

/// Jobs that ended in every way, among jobs that wait.
async fn history(world: &World) {
    // Actor a waits longer than b, but its newest grant is newer than both
    // creates and stays with a job that finishes.
    let done = world.created("facade:a:done").await;
    let a = world.created("facade:a:next").await;
    let b = world.created("facade:b:next").await;
    world.created("owner").await;
    agree(world, "all wait").await;
    let attempt = world.granted(done, OWN).await;
    agree(world, "one is granted").await;
    world.started(done, attempt).await;
    finished(world, done, attempt).await;
    let [_, fair] = agree(world, "the granted one finished").await;
    assert!(before(&fair, b, a) && !fair.contains(&done));

    let (failed, attempt) = running(world, "failed", OWN).await;
    exited(world, failed, attempt, ExitOutcome::Failed { code: None }).await;
    agree(world, "one failed").await;

    let dropped = world.created("facade:c:dropped").await;
    cancel(world, dropped).await;
    agree(world, "one was cancelled while it waited").await;

    // Commands of a running job, some still accepted when it ends.
    let (stopped, attempt) = running(world, "stopped", OWN).await;
    world
        .register(stopped, "build", TaskClass::Build, &["cargo", "build"])
        .await;
    let checkpoint = Command::Checkpoint { attempt };
    world
        .submit(stopped, "checkpoint", checkpoint)
        .await
        .unwrap();
    let stop = cancel(world, stopped).await;
    agree(world, "a spawn, a checkpoint and a cancel are accepted").await;
    dispatched(world, stopped, stop).await;
    agree(world, "the cancel is dispatched").await;
    exited(world, stopped, attempt, ExitOutcome::Cancelled).await;
    agree(world, "one was cancelled while it ran").await;
}

#[tokio::test]
async fn the_answer_is_the_one_every_job_gives() {
    let world = World::new();
    agree(&world, "no thread").await;
    let none = JobId::from_bytes([1; 16]);
    let reason = "no such job".into();
    world
        .submit(none, "early", Command::CancelJob { reason })
        .await
        .unwrap_err();
    agree(&world, "a thread and no journal").await;
    history(&world).await;

    // The M2 form: the create waits for its explicit grant.
    let explicit = job_of(&world.authority.submit(create("repository")).await.unwrap());
    agree(&world, "a create with a repository waits").await;
    let start = Command::StartAttempt {
        task: world.state(explicit).await.job.primary,
        resource: ResourceRef::Node { node: OWN },
        initial_checkpoint: None,
    };
    let start = world.submit(explicit, "start", start).await.unwrap();
    agree(&world, "an explicit grant may be dispatched").await;
    dispatched(&world, explicit, start).await;
    agree(&world, "the explicit grant is dispatched").await;

    // Siblings of a direct batch, one of them finished.
    let batch = ChunkId::of(b"batch");
    let sibling = |ordinal| format!("direct-fleet-v1:{batch}:{ordinal}");
    let flexible = world.created(&sibling(0)).await;
    let (ended, attempt) = running(&world, &sibling(1), OWN).await;
    let pinned = world.created_on(&sibling(2), Some(OTHER)).await;
    world.created_on(&sibling(8), Some(OTHER)).await;
    for jobs in agree(&world, "siblings wait").await {
        assert!(before(&jobs, pinned, flexible));
    }
    finished(&world, ended, attempt).await;
    agree(&world, "one sibling finished").await;
}

/// The urgent create goes first and the other creates pinned to the
/// runner are held for as long as another job yields that runner.
#[tokio::test]
async fn a_yield_holds_its_runner() {
    let world = World::new();
    history(&world).await;
    let (source, attempt) = running(&world, "source", REMOTE).await;
    let held = world.created_on("facade:b:held", Some(REMOTE)).await;
    let urgent = world.created_on("urgent", Some(REMOTE)).await;
    agree(&world, "two creates are pinned to a busy runner").await;
    let yielded = yields(&world, source, attempt, urgent).await;
    for jobs in agree(&world, "the yield is accepted").await {
        assert!(jobs[0] == urgent && !jobs.contains(&held));
    }
    dispatched(&world, source, yielded).await;
    for jobs in agree(&world, "the yield is dispatched").await {
        assert!(jobs[0] == urgent && !jobs.contains(&held));
    }
    world.cut(source, attempt, REMOTE).await;
    agree(&world, "the yield was cut").await;
    world.granted(urgent, REMOTE).await;
    agree(&world, "the urgent job has the runner").await;
    cancel(&world, source).await;
    for jobs in agree(&world, "the source was cancelled").await {
        assert!(jobs.contains(&held));
    }
}

/// The cost of what dispatch takes next must not grow with the history.
#[tokio::test]
async fn a_job_that_ended_is_not_loaded_for_what_dispatch_takes_next() {
    let world = World::new();
    let (job, attempt) = running(&world, "finished", OWN).await;
    finished(&world, job, attempt).await;
    let (job, attempt) = running(&world, "failed", OWN).await;
    exited(&world, job, attempt, ExitOutcome::Failed { code: None }).await;
    let (job, attempt) = running(&world, "cancelled", OWN).await;
    let stop = cancel(&world, job).await;
    dispatched(&world, job, stop).await;
    exited(&world, job, attempt, ExitOutcome::Cancelled).await;
    running(&world, "running", OWN).await;
    let (source, attempt) = running(&world, "source", REMOTE).await;
    let urgent = world.created_on("urgent", Some(REMOTE)).await;
    let yielded = yields(&world, source, attempt, urgent).await;
    dispatched(&world, source, yielded).await;

    let (every, mut chosen) = world
        .authority
        .read_journal(|journal| {
            let journal = journal.unwrap();
            Ok((journal.jobs()?.len(), journal.jobs_to_dispatch()?))
        })
        .await
        .unwrap();
    chosen.sort_unstable();
    let mut open = [source, urgent];
    open.sort_unstable();
    assert_eq!((every, chosen.as_slice()), (6, open.as_slice()));
}

/// Every name of an enum, and the name of a value. A variant added later
/// does not build here until it is listed, and then the test below fails
/// until a journal reaches it.
macro_rules! names {
    ($all:ident, $name:ident, $type:ident: $($variant:ident)*) => {
        const $all: &[&str] =
            &[$(concat!(stringify!($type), "::", stringify!($variant))),*];

        fn $name(value: &$type) -> &'static str {
            match value {
                $($type::$variant { .. } =>
                    concat!(stringify!($type), "::", stringify!($variant)),)*
            }
        }
    };
}

names!(JOB_STATES, job_state, JobState: Active Finished Cancelled);
names!(TASK_STATES, task_state, TaskState: Open Succeeded Failed Cancelled);
names!(ATTEMPT_STATES, attempt_state, AttemptStatus:
    Granted Running Succeeded Failed Cancelled Checkpointed Lost Unknown Superseded);
names!(OPERATION_STATES, operation_state, OperationStatus:
    Accepted Dispatched Succeeded Failed Cancelled Rejected Unknown);
names!(COMMANDS, command, CommandKind:
    CreateJob StartAttempt RegisterTask FinishTask CancelJob CancelTask
    RecordNote Checkpoint Continue Supersede Recover);
names!(EVENTS, event, ManagedEvent:
    CommandAccepted JobCreated TaskRegistered AttemptGranted AttemptObserved
    TaskFinished JobCancelled StaleObservationRefused OperationMarked
    NoteRecorded ReceiptsRecorded CheckpointCutRecorded HandoffBlocked
    PlacementDecided ContinuationRecorded EffectRequested CheckpointCaptured
    CheckpointAcknowledged CoveredWriteRefused AttemptUnavailable
    AttemptReachable GrantSuperseded RecoveryBlocked PortableCutPrepared
    PortableCutApproved);

/// The key of the one command a tour has refused.
const REFUSED: &str = "refused";

/// A world whose steps are compared, and what its jobs held in at least one
/// comparison: the states they were in and the events behind them.
struct Tour {
    world: World,
    seen: RefCell<BTreeSet<&'static str>>,
}

impl Tour {
    async fn compare(&self, step: &str) {
        agree(&self.world, step).await;
        let read = |journal: Option<&Journal>| {
            let journal = journal.unwrap();
            let mut names = BTreeSet::new();
            for state in job_states(journal, journal.jobs()?)? {
                names.insert(job_state(&state.job.state));
                names.extend(state.tasks.iter().map(|t| task_state(&t.state)));
                names.extend(state.attempts.iter().map(|a| attempt_state(&a.status)));
                for op in &state.operations {
                    names.insert(operation_state(&op.status));
                    // A command that can wait counts while it waits.
                    if op.status == OperationStatus::Accepted || !op.kind.has_effect() {
                        names.insert(command(&op.kind));
                    }
                }
                let events = journal.events(state.job.id, None, u32::MAX)?;
                names.extend(events.iter().map(|e| event(&e.frame.event)));
            }
            // A refused command is no part of its job's state.
            let refused = journal.operation(&OperationKey::parse(REFUSED).unwrap())?;
            names.extend(refused.map(|op| operation_state(&op.status)));
            Ok(names)
        };
        let names = self.world.authority.read_journal(read).await.unwrap();
        self.seen.borrow_mut().extend(names);
    }

    async fn submit(&self, job: JobId, step: &str, body: Command) -> OperationId {
        let key = format!("{step}-{job}");
        let operation = self.world.submit(job, &key, body).await.unwrap();
        self.compare(step).await;
        operation
    }

    async fn mark(&self, job: JobId, operation: OperationId, mark: OperationMark) {
        let marked = self.world.authority.mark_authority(job, operation, mark);
        marked.await.unwrap();
        self.compare(&format!("{mark:?}")).await;
    }

    async fn observe(&self, job: JobId, observation: Observation) {
        let step = format!("{observation:?}");
        let observed = self.world.authority.observe_authority(job, observation);
        observed.await.unwrap();
        self.compare(&step).await;
    }

    async fn token(&self, job: JobId, attempt: AttemptId) -> GrantToken {
        let state = self.world.state(job).await;
        GrantToken {
            job,
            attempt,
            generation: state.attempt(attempt).unwrap().generation,
        }
    }

    /// `token`'s runner holds a checkpoint and the authority fetches it.
    async fn acknowledge(&self, token: GrantToken, snapshot: SnapshotId, cut: CutDigest) {
        let ack = CheckpointAck {
            attempt: token.attempt,
            generation: token.generation,
            snapshot,
            cut,
            manifests: 1,
            chunks: 1,
            bytes: 1,
            fetched_from: REMOTE,
        };
        let acknowledged = self.world.authority.acknowledge(token.job, ack);
        acknowledged.await.unwrap();
        self.compare("acknowledged").await;
    }

    async fn captured(&self, token: GrantToken) -> SnapshotId {
        let snapshot = SnapshotId::of(b"a checkpoint");
        let cut = CutDigest::from_bytes([1; 32]);
        let captured = Observation::Captured {
            attempt: token.attempt,
            generation: token.generation,
            snapshot,
            cut,
        };
        self.observe(token.job, captured).await;
        self.acknowledge(token, snapshot, cut).await;
        snapshot
    }

    async fn tick(&self, now: u64) {
        self.world.authority.tick(now).await.unwrap();
        self.compare("a tick").await;
    }

    /// Commands of a running job and of its child, each way they can end.
    async fn commands(&self) {
        let (job, attempt) = running(&self.world, "commands", OWN).await;
        let primary = self.world.state(job).await.job.primary;
        let generation = self.token(job, attempt).await.generation;
        let text = "which port?".into();
        let note = Note::Question { text };
        self.submit(job, "note", Command::RecordNote { note }).await;
        let attempt_of_no_job = AttemptId::from_bytes([1; 16]);
        let body = Command::Checkpoint {
            attempt: attempt_of_no_job,
        };
        self.world.submit(job, REFUSED, body).await.unwrap_err();
        self.compare("a command was refused").await;

        let argv = ["cargo", "test"];
        let child = self.world.register(job, "test", TaskClass::Test, &argv);
        let task = child.await;
        self.compare("a child task is accepted").await;
        let spawn = self.world.state(job).await.operations.last().unwrap().id;
        self.mark(job, spawn, OperationMark::Dispatched).await;
        self.mark(job, spawn, OperationMark::Cancelled).await;
        let reason = String::from("not needed");
        let body = Command::CancelTask { task, reason };
        self.submit(job, "cancel-child", body).await;

        let receipts = Observation::Receipts {
            attempt,
            generation,
            receipts: Vec::new(),
        };
        self.observe(job, receipts).await;
        let body = Command::Checkpoint { attempt };
        let checkpoint = self.submit(job, "checkpoint", body).await;
        self.mark(job, checkpoint, OperationMark::Dispatched).await;
        let blocked = Observation::HandoffBlocked {
            attempt,
            generation,
            blockers: vec![HandoffBlocker::Opaque { task: primary }],
        };
        self.observe(job, blocked).await;

        let reason = String::from("enough");
        let task = primary;
        let body = Command::CancelTask { task, reason };
        let cancel = self.submit(job, "cancel-primary", body).await;
        self.mark(job, cancel, OperationMark::Dispatched).await;
        self.mark(job, cancel, OperationMark::Unknown).await;
        exited(&self.world, job, attempt, ExitOutcome::Cancelled).await;
        self.compare("the primary task was cancelled").await;
    }

    async fn ends(&self) {
        let (job, attempt) = running(&self.world, "fails", OWN).await;
        exited(
            &self.world,
            job,
            attempt,
            ExitOutcome::Failed { code: None },
        )
        .await;
        let body = Command::FinishTask {
            task: self.world.state(job).await.job.primary,
            outcome: TaskOutcome::Failed,
        };
        self.submit(job, "finish", body).await;
        let (job, attempt) = running(&self.world, "stops", OWN).await;
        let reason = String::from("enough");
        let stop = self
            .submit(job, "stop", Command::CancelJob { reason })
            .await;
        self.mark(job, stop, OperationMark::Dispatched).await;
        exited(&self.world, job, attempt, ExitOutcome::Cancelled).await;
        self.compare("a job was stopped").await;
        let (job, attempt) = running(&self.world, "lost", OWN).await;
        let generation = self.token(job, attempt).await.generation;
        let lost = Observation::Lost {
            attempt,
            generation,
        };
        self.observe(job, lost).await;
    }

    /// Two attempts go silent. One job is given up, the other recovers.
    async fn silence(&self) {
        let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
        policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
        let given_up = self.world.created_with_policy("given-up", policy).await;
        let attempt = self.world.granted(given_up, REMOTE).await;
        self.world.started(given_up, attempt).await;
        let old = self.token(given_up, attempt).await;
        let (recovers, attempt) = running(&self.world, "recovers", REMOTE).await;
        let lost = self.token(recovers, attempt).await;
        let from = self.captured(lost).await;
        let now = mono_ms();
        self.tick(now + UNAVAILABLE_AFTER_MS).await;
        let back = self.world.authority.heartbeat(REMOTE, beat(old)).await;
        back.unwrap();
        self.compare("a runner is back").await;
        self.tick(now + 2 * UNAVAILABLE_AFTER_MS).await;
        // No checkpoint to restart from: the restart is blocked.
        self.tick(now + 3 * UNAVAILABLE_AFTER_MS).await;

        let reason = String::from("the runner is gone");
        let attempt = old.attempt;
        let body = Command::Supersede { attempt, reason };
        self.submit(given_up, "supersede", body).await;
        let path = CoveredPath::LedgerAppend;
        let authority = &self.world.authority;
        let write = authority.fenced_write(old, path, Some(REMOTE), || ());
        write.await.unwrap().unwrap_err();
        self.compare("a late write was refused").await;

        let body = Command::Recover {
            attempt: lost.attempt,
            from,
            reason: "the runner is gone".into(),
        };
        let operation = self.submit(recovers, "recover", body).await;
        let placed = Observation::Placed {
            operation,
            task: self.world.state(recovers).await.job.primary,
            decision: World::decision(PlacementKind::Failover, OTHER),
        };
        self.observe(recovers, placed).await;
        let late = Observation::Exited {
            attempt: lost.attempt,
            generation: lost.generation,
            outcome: ExitOutcome::Succeeded,
        };
        self.observe(recovers, late).await;
    }

    /// A job moves to another node, and one to the other harness.
    async fn handoffs(&self) {
        let (job, from) = running(&self.world, "moves", REMOTE).await;
        self.world.cut(job, from, REMOTE).await;
        self.compare("a job was cut").await;
        let attempt = self.world.continued_to(job, OTHER).await;
        self.compare("a job continues on another node").await;
        self.world.started(job, attempt).await;
        let continued = Observation::Continued {
            attempt,
            generation: self.token(job, attempt).await.generation,
            from,
            achieved: Fidelity::NativeSession,
            package: None,
        };
        self.observe(job, continued).await;

        let job = job_of(&self.world.authority.submit(create("switch")).await.unwrap());
        self.compare("a create waits for an explicit grant").await;
        let task = self.world.state(job).await.job.primary;
        let body = Command::StartAttempt {
            task,
            resource: ResourceRef::Node { node: REMOTE },
            initial_checkpoint: None,
        };
        let start = self.submit(job, "start", body).await;
        self.mark(job, start, OperationMark::Dispatched).await;
        let attempt = self.world.state(job).await.attempts[0].id;
        self.world.started(job, attempt).await;
        let body = Command::ContinueWithHarness {
            task,
            fidelity: AllowedFidelity::PACKAGE_ONLY,
            pin: None,
            target_harness: HarnessKind::ClaudeCode,
        };
        let operation = self.submit(job, "switch", body).await;
        self.mark(job, operation, OperationMark::Dispatched).await;
        let snapshot = SnapshotId::of(b"the portable cut");
        let cut = CheckpointCut {
            snapshot,
            receipts: vec![TaskReceipt {
                task,
                class: TaskClass::Harness,
                status: ReceiptStatus::Checkpointed { snapshot },
                exit: None,
                interrupted: true,
                workspace: None,
            }],
            facts: Vec::new(),
            evidence: Vec::new(),
        };
        let token = self.token(job, attempt).await;
        let digest = cut.digest();
        let prepared = Observation::PortableCutPrepared {
            attempt,
            generation: token.generation,
            operation,
            cut,
        };
        self.observe(job, prepared).await;
        self.acknowledge(token, snapshot, digest).await;
        let state = self.world.state(job).await;
        let build = move |journal: Option<&Journal>| {
            let start = Some(snapshot);
            let built =
                crate::package::build_for_continue(journal.unwrap(), &state, attempt, start);
            Ok(Box::new(built.unwrap()))
        };
        let package = self.world.authority.read_journal(build).await.unwrap();
        self.observe(job, Observation::PortableCutApproved { operation, package })
            .await;
    }
}

/// An open job the query does not see would never start. So every state a
/// job, a task, an attempt or a command can have, every kind of command and
/// every event is behind at least one comparison.
#[tokio::test]
async fn no_state_or_event_hides_an_open_job() {
    let tour = Tour {
        world: World::new(),
        seen: RefCell::default(),
    };
    history(&tour.world).await;
    tour.commands().await;
    tour.ends().await;
    tour.silence().await;
    tour.handoffs().await;
    let every = [
        JOB_STATES,
        TASK_STATES,
        ATTEMPT_STATES,
        OPERATION_STATES,
        COMMANDS,
        EVENTS,
    ];
    let every: BTreeSet<_> = every.concat().into_iter().collect();
    assert_eq!(tour.seen.into_inner(), every);
}
