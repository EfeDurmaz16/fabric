//! The real journal and passes over a link whose answers a test holds back.

use std::sync::{Arc, Mutex};

use fabric_core::BoxFuture;
use fabric_core::managed::launch::LaunchRequest;
use fabric_core::managed::{Command, JobState, ManagedJob, UNAVAILABLE_AFTER_MS};
use tokio::sync::Semaphore;

use super::*;
use crate::launch::fixture::{FakeLink, OTHER, REMOTE, World};

/// `REMOTE` answers a stop once per permit of `wake`. `OTHER` answers at once.
struct Held {
    inner: FakeLink,
    wake: Arc<Semaphore>,
    panics: bool,
    launching: Mutex<HashSet<AttemptId>>,
    stopped: Mutex<HashSet<AttemptId>>,
}

impl Held {
    fn new() -> Held {
        let held = Held {
            inner: FakeLink::new(),
            wake: Arc::new(Semaphore::new(0)),
            panics: false,
            launching: Mutex::default(),
            stopped: Mutex::default(),
        };
        *held.inner.place_on.lock().unwrap() = Some(OTHER);
        held
    }

    fn answers(self, reason: InstructRefusal) -> Held {
        *self.inner.instruct_answer.lock().unwrap() = InstructAnswer::Refused { reason };
        self
    }

    /// The attempts told to stop, in order.
    fn stops(&self) -> Vec<AttemptId> {
        let told = self.inner.instructions().into_iter();
        told.filter(|(_, _, i)| matches!(i, Instruction::Stop { .. }))
            .map(|(_, token, _)| token.attempt)
            .collect()
    }

    fn launched(&self) -> Vec<AttemptId> {
        let launches = self.inner.launches().into_iter();
        launches.map(|(_, request)| request.token.attempt).collect()
    }
}

impl Link for Held {
    fn answers(&self, target: NodeId) -> BoxFuture<'_, bool> {
        self.inner.answers(target)
    }

    fn launch(
        &self,
        target: NodeId,
        request: LaunchRequest,
    ) -> BoxFuture<'_, Result<LaunchAnswer, NodeError>> {
        let attempt = request.token.attempt;
        assert!(
            !self.stopped.lock().unwrap().contains(&attempt),
            "a launch was sent after the stop of its attempt"
        );
        self.launching.lock().unwrap().insert(attempt);
        let answer = self.inner.launch(target, request);
        Box::pin(async move {
            for _ in 0..50 {
                task::yield_now().await;
            }
            self.launching.lock().unwrap().remove(&attempt);
            answer.await
        })
    }

    fn instruct(
        &self,
        target: NodeId,
        token: Token,
        instruction: Instruction,
    ) -> BoxFuture<'static, Result<InstructAnswer, NodeError>> {
        assert!(
            !self.launching.lock().unwrap().contains(&token.attempt),
            "a stop was sent while the launch of its attempt was on its way"
        );
        let stop = matches!(instruction, Instruction::Stop { .. });
        if stop {
            self.stopped.lock().unwrap().insert(token.attempt);
        }
        let answer = self.inner.instruct(target, token, instruction);
        let (wake, panics) = (Arc::clone(&self.wake), self.panics);
        Box::pin(async move {
            if stop && target == REMOTE {
                wake.acquire().await.unwrap().forget();
            }
            assert!(!panics, "the test wants this send to panic");
            answer.await
        })
    }

    fn place<'a>(
        &'a self,
        job: &'a ManagedJob,
        ask: &'a PlacementAsk,
    ) -> BoxFuture<'a, PlacementDecision> {
        self.inner.place(job, ask)
    }
}

/// A running job on `node`.
async fn running(world: &World, key: &str, node: NodeId) -> (JobId, AttemptId) {
    let job = world.created(key).await;
    let attempt = world.granted(job, node).await;
    world.started(job, attempt).await;
    (job, attempt)
}

async fn cancel(world: &World, job: JobId) -> OperationId {
    let reason = "operator".to_owned();
    let key = format!("cancel-{job}");
    let cancel = Command::CancelJob { reason };
    world.submit(job, &key, cancel).await.unwrap()
}

async fn status(world: &World, job: JobId, operation: OperationId) -> OperationStatus {
    let state = world.state(job).await;
    state.operation(operation).unwrap().status.clone()
}

/// The loop's own pass, which waits for no stop.
async fn pass(world: &World, link: &Held, seen: &mut Seen) {
    let pass = pass_with_pool(&world.authority, link, seen, None);
    let ended = tokio::time::timeout(Duration::from_secs(30), pass).await;
    ended.expect("the pass waits for a stop");
}

/// Lets `REMOTE` answer one stop, which wakes the loop.
async fn answer(link: &Held, seen: &mut Seen) {
    link.wake.add_permits(1);
    seen.answer = seen.stops.join_next_with_id().await;
}

/// A stop its node does not answer is sent once, counts as no stop, and
/// leaves the passes free to start one job and to end another.
#[tokio::test]
async fn a_silent_node_holds_up_no_other_job() {
    let world = World::new();
    let (away, silent) = running(&world, "away", REMOTE).await;
    let (here, stopped) = running(&world, "here", OTHER).await;
    let link = Held::new().answers(InstructRefusal::NotRunning);
    let mut seen = Seen::default();
    let stop = cancel(&world, away).await;
    pass(&world, &link, &mut seen).await;
    cancel(&world, here).await;
    let next = world.created("next").await;
    pass(&world, &link, &mut seen).await;
    let started = world.state(next).await.attempts[0].id;
    assert_eq!(link.launched(), [started]);
    assert_eq!(link.stops(), [silent, stopped]);
    pass(&world, &link, &mut seen).await;
    assert_eq!(world.state(here).await.job.state, JobState::Cancelled);
    assert_eq!(
        status(&world, away, stop).await,
        OperationStatus::Dispatched
    );
    assert_eq!(link.stops(), [silent, stopped]);
}

/// A cancel accepted while the launch of its attempt is on its way is sent
/// once the node answered the launch. The link itself checks the order.
#[tokio::test]
async fn a_stop_waits_for_the_answer_to_the_launch_of_its_attempt() {
    let world = World::new();
    let job = world.created("create").await;
    let attempt = world.granted(job, REMOTE).await;
    let link = Held::new();
    let mut seen = Seen::default();
    let late = async {
        while link.launched().is_empty() {
            task::yield_now().await;
        }
        cancel(&world, job).await;
    };
    tokio::join!(pass(&world, &link, &mut seen), late);
    pass(&world, &link, &mut seen).await;
    assert_eq!(link.launched(), [attempt]);
    assert_eq!(link.stops(), [attempt]);
}

/// A grant whose stop is on its way is not launched by any later pass: a
/// launch that arrives after `NotRunning` would run a stopped job.
#[tokio::test]
async fn a_grant_is_not_launched_after_its_stop_was_sent() {
    let world = World::new();
    let job = world.created("create").await;
    let attempt = world.granted(job, REMOTE).await;
    cancel(&world, job).await;
    let link = Held::new().answers(InstructRefusal::NotRunning);
    let mut seen = Seen::default();
    for _ in 0..3 {
        pass(&world, &link, &mut seen).await;
    }
    answer(&link, &mut seen).await;
    pass(&world, &link, &mut seen).await;
    pass(&world, &link, &mut seen).await;
    assert_eq!(link.stops(), [attempt]);
    assert_eq!(link.launched(), []);
    let state = world.state(job).await;
    assert_eq!(state.attempts[0].status, AttemptStatus::Cancelled);
}

/// A stop that failed, or whose send panicked, or that met a busy node goes
/// out again with the next commit or timer. Its own answer sets that timer
/// and sends nothing, or a node that fails fast is asked without a pause.
#[tokio::test]
async fn a_stop_that_was_not_taken_waits_before_it_is_sent_again() {
    let what = "a checkpoint".to_owned();
    let mut panics = Held::new();
    panics.panics = true;
    let fails = Held::new();
    *fails.inner.instruct_failures.lock().unwrap() = 1;
    let busy = Held::new().answers(InstructRefusal::Busy { what });
    for link in [fails, panics, busy] {
        let world = World::new();
        let (job, attempt) = running(&world, "away", REMOTE).await;
        let stop = cancel(&world, job).await;
        let mut seen = Seen::default();
        pass(&world, &link, &mut seen).await;
        answer(&link, &mut seen).await;
        pass(&world, &link, &mut seen).await;
        assert_eq!(link.stops(), [attempt]);
        assert_eq!(status(&world, job, stop).await, OperationStatus::Dispatched);
        assert!(next_wake(&mut seen, false).is_some());
        for _ in 0..2 {
            pass(&world, &link, &mut seen).await;
            assert_eq!(link.stops(), [attempt; 2]);
        }
    }
}

/// An answer to another stop does not take away the timer of one that failed.
#[tokio::test]
async fn a_stop_that_failed_keeps_its_timer_when_another_is_answered() {
    let world = World::new();
    let link = Held::new();
    *link.inner.instruct_failures.lock().unwrap() = 1;
    for key in ["fails", "stops"] {
        let (job, _) = running(&world, key, REMOTE).await;
        cancel(&world, job).await;
    }
    let mut seen = Seen::default();
    pass(&world, &link, &mut seen).await;
    for _ in 0..2 {
        answer(&link, &mut seen).await;
        pass(&world, &link, &mut seen).await;
        assert!(next_wake(&mut seen, false).is_some());
    }
    assert_eq!(link.stops().len(), 2);
    assert_eq!((seen.unreached.len(), seen.stopped.len()), (1, 1));
}

/// A checkpoint asked for after the cancel of its job reaches the node after
/// the stop, as it does when the loop waits for each answer.
#[tokio::test]
async fn what_follows_a_cancel_waits_for_the_answer_to_its_stop() {
    let world = World::new();
    let (job, attempt) = running(&world, "both", REMOTE).await;
    cancel(&world, job).await;
    let checkpoint = Command::Checkpoint { attempt };
    world.submit(job, "cut", checkpoint).await.unwrap();
    let link = Held::new();
    let mut seen = Seen::default();
    pass(&world, &link, &mut seen).await;
    pass(&world, &link, &mut seen).await;
    let told = || link.inner.instructions().len();
    assert_eq!((told(), link.stops().len()), (1, 1));
    answer(&link, &mut seen).await;
    pass(&world, &link, &mut seen).await;
    assert_eq!((told(), link.stops().len()), (2, 1));
}

/// The first pass after a restart sends the stop the last process left
/// unsettled, and starts other jobs without waiting for its answer.
#[tokio::test]
async fn a_restart_sends_unsettled_stops_beside_its_first_pass() {
    let world = World::new();
    let (away, attempt) = running(&world, "away", REMOTE).await;
    let stop = cancel(&world, away).await;
    let sent = OperationMark::Dispatched;
    let marked = world.authority.mark_authority(away, stop, sent).await;
    marked.unwrap();
    let next = world.created("next").await;
    let link = Held::new();
    pass(&world, &link, &mut Seen::default()).await;
    assert_eq!(link.stops(), [attempt]);
    assert_eq!(link.launched(), [world.state(next).await.attempts[0].id]);
}

/// The attempt ends on its own while its stop is on its way. What the node
/// then answers writes nothing.
#[tokio::test]
async fn an_answer_after_the_attempt_ended_changes_nothing() {
    let reason = "late".to_owned();
    for reason in [
        InstructRefusal::NotRunning,
        InstructRefusal::Internal { reason },
    ] {
        let world = World::new();
        let (job, attempt) = running(&world, "ends", REMOTE).await;
        cancel(&world, job).await;
        let link = Held::new().answers(reason);
        let mut seen = Seen::default();
        pass(&world, &link, &mut seen).await;
        let exited = Observation::Exited {
            attempt,
            generation: world.state(job).await.job.generation,
            outcome: ExitOutcome::Succeeded,
        };
        let ended = world.authority.observe_authority(job, exited).await;
        ended.unwrap();
        let before = world.state(job).await;
        answer(&link, &mut seen).await;
        pass(&world, &link, &mut seen).await;
        assert_eq!(world.state(job).await, before);
    }
}

/// The loop drops what it saw when it ends, and with it every stop that is
/// still on its way.
#[tokio::test]
async fn no_stop_outlives_the_loop() {
    let world = World::new();
    let (job, _) = running(&world, "away", REMOTE).await;
    cancel(&world, job).await;
    let link = Held::new();
    let mut seen = Seen::default();
    pass(&world, &link, &mut seen).await;
    assert_eq!(Arc::strong_count(&link.wake), 2);
    drop(seen);
    let gone = async {
        while Arc::strong_count(&link.wake) > 1 {
            task::yield_now().await;
        }
    };
    let gone = tokio::time::timeout(Duration::from_secs(30), gone).await;
    gone.expect("a stop outlived the loop");
}

/// The answer of a real peer wakes the real loop, which records it.
#[tokio::test(flavor = "multi_thread")]
async fn the_loop_takes_the_answer_of_a_peer() {
    let ((_here, node), (_there, peer)) = (crate::ops::tests::node(), crate::ops::tests::node());
    let mut world = World::new();
    world.authority = node.authority.clone();
    // Before the loops run, or this one places the create itself.
    let (job, _) = running(&world, "lost", peer.id).await;
    crate::ops::tests::paired(&node, &peer).await;
    cancel(&world, job).await;
    let ended = async {
        while world.state(job).await.job.state != JobState::Cancelled {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    // Later the clock calls the attempt unavailable, which wakes the loop too.
    let clock = Duration::from_millis(UNAVAILABLE_AFTER_MS * 2 / 3);
    let ended = tokio::time::timeout(clock, ended).await;
    ended.expect("the peer runs nothing of the job, and the cancel is open");
}

/// What happens to the machine that runs a job and to the one that manages it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Turn {
    Cancel,
    Sleep,
    Wake,
    /// The machine dies with all it runs and is started again.
    Crash,
    /// The managing process dies and is started again.
    Restart,
}

const TURNS: [Turn; 5] = [
    Turn::Cancel,
    Turn::Sleep,
    Turn::Wake,
    Turn::Crash,
    Turn::Restart,
];

#[derive(Default)]
struct Power {
    asleep: bool,
    /// Counts the starts: a request does not survive the machine it is at.
    boots: usize,
    /// A sleeping machine turns a request away instead of holding it.
    refuses: bool,
    /// The machine takes the next stop and its answer is lost.
    mute: bool,
    taken: HashSet<AttemptId>,
    running: HashSet<AttemptId>,
    stopped: Vec<Token>,
}

/// A machine that runs what it is sent, once.
#[derive(Default)]
struct Machine {
    power: Arc<Mutex<Power>>,
    moved: Arc<tokio::sync::Notify>,
}

fn unreachable<T>(peer: NodeId) -> Result<T, NodeError> {
    let reason = "the test cut the link".to_owned();
    Err(NodeError::Unreachable { peer, reason })
}

impl Machine {
    fn change(&self, change: impl FnOnce(&mut Power)) {
        change(&mut self.power.lock().unwrap());
        self.moved.notify_waiters();
    }
}

impl Link for Machine {
    fn answers(&self, _target: NodeId) -> BoxFuture<'_, bool> {
        let awake = !self.power.lock().unwrap().asleep;
        Box::pin(async move { awake })
    }

    fn launch(
        &self,
        target: NodeId,
        request: LaunchRequest,
    ) -> BoxFuture<'_, Result<LaunchAnswer, NodeError>> {
        let mut power = self.power.lock().unwrap();
        let answer = if power.asleep {
            unreachable(target)
        } else if power.taken.insert(request.token.attempt) {
            power.running.insert(request.token.attempt);
            Ok(LaunchAnswer::Accepted)
        } else {
            let reason = LaunchRefusal::AlreadyLaunched;
            Ok(LaunchAnswer::Refused { reason })
        };
        Box::pin(async move { answer })
    }

    fn instruct(
        &self,
        target: NodeId,
        token: Token,
        _instruction: Instruction,
    ) -> BoxFuture<'static, Result<InstructAnswer, NodeError>> {
        let (power, moved) = (Arc::clone(&self.power), Arc::clone(&self.moved));
        let boot = power.lock().unwrap().boots;
        Box::pin(async move {
            loop {
                let next = moved.notified();
                {
                    let mut power = power.lock().unwrap();
                    if power.boots != boot || power.asleep && power.refuses {
                        return unreachable(target);
                    }
                    if !power.asleep {
                        let ran = power.running.remove(&token.attempt);
                        if ran {
                            power.stopped.push(token);
                        }
                        if ran && std::mem::take(&mut power.mute) {
                            return unreachable(target);
                        }
                        let reason = InstructRefusal::NotRunning;
                        let refused = InstructAnswer::Refused { reason };
                        return Ok(if ran {
                            InstructAnswer::Accepted
                        } else {
                            refused
                        });
                    }
                }
                next.await;
            }
        })
    }

    fn place<'a>(
        &'a self,
        _job: &'a ManagedJob,
        _ask: &'a PlacementAsk,
    ) -> BoxFuture<'a, PlacementDecision> {
        Box::pin(std::future::pending())
    }
}

/// One turn of the loop, and what the machine then reports.
async fn turn(world: &World, link: &Machine, seen: &mut Seen) {
    let pass = pass_with_pool(&world.authority, link, seen, None);
    let ended = tokio::time::timeout(Duration::from_secs(30), pass).await;
    ended.expect("the pass waits for a stop");
    for _ in 0..5 {
        task::yield_now().await;
    }
    let stopped = std::mem::take(&mut link.power.lock().unwrap().stopped);
    for token in stopped {
        let exited = Observation::Exited {
            attempt: token.attempt,
            generation: token.generation,
            outcome: ExitOutcome::Cancelled,
        };
        let _ = world.authority.observe_authority(token.job, exited).await;
    }
    seen.answer = seen.stops.try_join_next_with_id();
}

/// Plays `order` for one job per variant and returns how many it played.
async fn play(order: [Turn; 5], variants: impl Iterator<Item = usize>) -> usize {
    let world = World::new();
    let mut played = 0;
    for variant in variants {
        let flag = |bit: usize| variant >> bit & 1 == 1;
        let (started, between, refuses, mute) = (flag(0), flag(1), flag(2), flag(3));
        let job = world.created(&format!("{variant}")).await;
        let attempt = world.granted(job, REMOTE).await;
        let link = Machine::default();
        link.change(|p| (p.refuses, p.mute) = (refuses, mute));
        let mut seen = Seen::default();
        if started {
            turn(&world, &link, &mut seen).await;
            world.started(job, attempt).await;
        }
        for event in order {
            match event {
                Turn::Cancel => drop(cancel(&world, job).await),
                Turn::Sleep => link.change(|p| p.asleep = true),
                Turn::Wake => link.change(|p| p.asleep = false),
                Turn::Crash => link.change(|p| {
                    p.asleep = false;
                    p.boots += 1;
                    p.running.clear();
                }),
                Turn::Restart => seen = Seen::default(),
            }
            if between {
                turn(&world, &link, &mut seen).await;
            }
        }
        let case = format!("{order:?} {variant:04b}");
        for left in (0..6).rev() {
            turn(&world, &link, &mut seen).await;
            let state = world.state(job).await;
            if state.job.state == JobState::Cancelled {
                assert_eq!(link.power.lock().unwrap().running.len(), 0, "{case}");
                assert_eq!(state.attempts.len(), 1, "{case}");
                break;
            }
            assert!(left > 0, "the cancel is open: {case}");
        }
        played += 1;
    }
    played
}

/// One in this many of the 960 cases below, for the time they take.
const SHARE: usize = 4;

/// Every order of a cancel, a sleep and its end, a crash of the machine and
/// a restart of the manager, from a grant and from a running job, with and
/// without a pass between two of them, with a sleeping machine that holds or
/// refuses requests, and with the first answer lost or not. Once both
/// machines are up again nothing of the job runs and the job is cancelled.
#[tokio::test(flavor = "multi_thread")]
async fn no_order_of_failures_leaves_a_cancelled_job_running() {
    let mut orders = JoinSet::new();
    for n in 0..5_usize.pow(5) {
        let order = [n, n / 5, n / 25, n / 125, n / 625].map(|n| TURNS[n % 5]);
        let at = |turn| order.iter().position(|&t| t == turn);
        if TURNS.iter().all(|&t| at(t).is_some()) && at(Turn::Sleep) < at(Turn::Wake) {
            let first = orders.len() % SHARE;
            orders.spawn(play(order, (first..16).step_by(SHARE)));
        }
    }
    let mut played = 0;
    while let Some(order) = orders.join_next().await {
        played += order.unwrap();
    }
    assert_eq!(played, 960 / SHARE);
}
