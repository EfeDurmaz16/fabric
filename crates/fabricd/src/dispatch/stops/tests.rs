//! The real journal, pass and carrier over a link whose answers a test
//! holds back. The clock of these tests stands still until one moves it.

use std::sync::{Arc, Mutex};

use fabric_core::BoxFuture;
use fabric_core::managed::launch::{LaunchAnswer, LaunchRequest};
use fabric_core::managed::placement::PlacementDecision;
use fabric_core::managed::{AttemptId, AttemptStatus, Command, JobState, ManagedJob};
use tokio::sync::{Notify, Semaphore, watch};

use super::super::{one_pass, run_over};
use super::*;
use crate::error::NodeError;
use crate::launch::fixture::{Asked, FakeLink, OTHER, REMOTE, World};
use crate::placement::PlacementAsk;

/// A link to nodes that answer when the test lets them.
struct Held {
    inner: FakeLink,
    /// The node whose answers to a stop wait for `wake`.
    asleep: Option<NodeId>,
    wake: Semaphore,
    /// What a launch waits for before it is answered.
    launch: Semaphore,
    /// What a placement waits for.
    place: Semaphore,
    returned: Notify,
    /// Whether a node opens a session while a stop to it fails.
    returns_during_send: bool,
    launching: Mutex<HashSet<AttemptId>>,
    stopped: Mutex<HashSet<AttemptId>>,
    /// Moves when the link is asked for anything.
    asked: Notify,
}

impl Held {
    fn new(asleep: Option<NodeId>) -> Held {
        let open = || Semaphore::new(1000);
        Held {
            inner: FakeLink::new(),
            asleep,
            wake: Semaphore::new(0),
            launch: open(),
            place: open(),
            returned: Notify::new(),
            returns_during_send: false,
            launching: Mutex::default(),
            stopped: Mutex::default(),
            asked: Notify::new(),
        }
    }

    fn answers(self, reason: InstructRefusal) -> Held {
        *self.inner.instruct_answer.lock().unwrap() = InstructAnswer::Refused { reason };
        self
    }

    fn fails(self, times: u32) -> Held {
        *self.inner.instruct_failures.lock().unwrap() = times;
        self
    }

    fn places_on(self, node: NodeId) -> Held {
        *self.inner.place_on.lock().unwrap() = Some(node);
        self
    }

    /// The attempts told to stop, in order.
    fn stops(&self) -> Vec<AttemptId> {
        self.inner
            .instructions()
            .into_iter()
            .filter(|(_, _, i)| matches!(i, Instruction::Stop { .. }))
            .map(|(_, token, _)| token.attempt)
            .collect()
    }

    /// Waits until the link was asked for `count` stops.
    async fn until_stops(&self, count: usize) {
        loop {
            let asked = self.asked.notified();
            if self.stops().len() >= count {
                return;
            }
            asked.await;
        }
    }
}

async fn pass_gate(gate: &Semaphore) {
    gate.acquire().await.unwrap().forget();
}

impl Link for Held {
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
        self.asked.notify_waiters();
        Box::pin(async move {
            pass_gate(&self.launch).await;
            self.launching.lock().unwrap().remove(&attempt);
            answer.await
        })
    }

    fn instruct(
        &self,
        target: NodeId,
        token: GrantToken,
        instruction: Instruction,
    ) -> BoxFuture<'_, Result<InstructAnswer, NodeError>> {
        assert!(
            !self.launching.lock().unwrap().contains(&token.attempt),
            "a stop was sent while the launch of its attempt was on its way"
        );
        if matches!(instruction, Instruction::Stop { .. }) {
            self.stopped.lock().unwrap().insert(token.attempt);
        }
        let answer = self.inner.instruct(target, token, instruction);
        self.asked.notify_waiters();
        Box::pin(async move {
            if self.asleep == Some(target) {
                pass_gate(&self.wake).await;
            }
            if self.returns_during_send {
                self.returned.notify_waiters();
            }
            answer.await
        })
    }

    fn returned(&self, _target: NodeId) -> BoxFuture<'_, ()> {
        Box::pin(self.returned.notified())
    }

    fn place<'a>(
        &'a self,
        job: &'a ManagedJob,
        ask: &'a PlacementAsk,
    ) -> BoxFuture<'a, PlacementDecision> {
        let decision = self.inner.place(job, ask);
        self.asked.notify_waiters();
        Box::pin(async move {
            pass_gate(&self.place).await;
            decision.await
        })
    }
}

/// Ends a test in which nothing moves any more. It keeps the runtime busy,
/// so a paused clock moves only when a test moves it, and never because the
/// test waits for the authority's thread.
async fn stuck() {
    let started = std::time::Instant::now();
    while started.elapsed() < Duration::from_secs(30) {
        tokio::task::yield_now().await;
    }
    panic!("the test is stuck");
}

/// Runs `passes` with the carrier beside them, as `run_over` does.
async fn beside(world: &World, link: &Held, passes: impl AsyncFnOnce(Stops)) {
    let (stops, carrier) = channel();
    tokio::select! {
        () = passes(stops) => {}
        () = carrier.carry(&world.authority, link) => panic!("the carrier ended before the passes"),
        () = stuck() => {}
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
    world
        .submit(job, &format!("cancel-{job}"), Command::CancelJob { reason })
        .await
        .unwrap()
}

async fn status(world: &World, job: JobId, operation: OperationId) -> OperationStatus {
    let state = world.state(job).await;
    state.operation(operation).unwrap().status.clone()
}

fn launched(link: &Held) -> Vec<AttemptId> {
    let launches = link.inner.launches().into_iter();
    launches.map(|(_, request)| request.token.attempt).collect()
}

/// A stop its node never answers leaves the next pass free to place and
/// launch a job on another node, and is not counted as a stop meanwhile.
#[tokio::test(start_paused = true)]
async fn a_silent_node_does_not_hold_up_the_jobs_of_another() {
    let world = World::new();
    let (away, _) = running(&world, "away", REMOTE).await;
    let stop = cancel(&world, away).await;
    let link = Held::new(Some(REMOTE)).places_on(OTHER);
    let mut seen = Seen::default();
    beside(&world, &link, async |mut stops| {
        one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
        let next = world.created("next").await;
        one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
        let started = world.state(next).await.attempts[0].id;
        assert_eq!(launched(&link), [started]);
        link.until_stops(1).await;
        assert_eq!(
            status(&world, away, stop).await,
            OperationStatus::Dispatched
        );
    })
    .await;
}

/// A cancel on a node that answers is sent and settled while the stop
/// before it still waits for a silent node.
#[tokio::test(start_paused = true)]
async fn a_cancel_is_settled_while_another_node_is_silent() {
    let world = World::new();
    let (away, _) = running(&world, "away", REMOTE).await;
    let (here, attempt) = running(&world, "here", OTHER).await;
    let link = Held::new(Some(REMOTE)).answers(InstructRefusal::NotRunning);
    let mut seen = Seen::default();
    cancel(&world, away).await;
    beside(&world, &link, async |mut stops| {
        one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
        cancel(&world, here).await;
        one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
        let (stop, outcome) = stops.answered().await.unwrap();
        assert_eq!(stop.token.attempt, attempt);
        settle(&world.authority, &mut seen, (stop, outcome)).await;
        assert_eq!(world.state(here).await.job.state, JobState::Cancelled);
        assert_eq!(world.state(away).await.job.state, JobState::Active);
    })
    .await;
}

/// A cancel accepted while the launch of its attempt is on its way is sent
/// only once the node answered the launch. The link itself checks it.
#[tokio::test(start_paused = true)]
async fn a_stop_waits_for_the_answer_to_the_launch_of_its_attempt() {
    let world = World::new();
    let job = world.created("create").await;
    let attempt = world.granted(job, REMOTE).await;
    let mut link = Held::new(None);
    link.launch = Semaphore::new(0);
    let mut seen = Seen::default();
    beside(&world, &link, async |mut stops| {
        let launch = link.asked.notified();
        let drive = async {
            launch.await;
            cancel(&world, job).await;
            // Whatever could overtake the launch has had its turn by now.
            for _ in 0..50 {
                world.state(job).await;
            }
            assert_eq!(launched(&link), [attempt]);
            assert_eq!(link.stops(), []);
            link.launch.add_permits(1);
        };
        tokio::join!(
            one_pass(&world.authority, &link, &mut seen, &mut stops, None),
            drive
        );
        link.until_stops(1).await;
        assert_eq!(link.stops(), [attempt]);
    })
    .await;
}

/// A grant whose stop is on its way is not launched by any later pass: a
/// launch that arrives after `NotRunning` would run a stopped job.
#[tokio::test(start_paused = true)]
async fn a_grant_is_not_launched_after_its_stop_was_sent() {
    let world = World::new();
    let job = world.created("create").await;
    let attempt = world.granted(job, REMOTE).await;
    cancel(&world, job).await;
    let link = Held::new(Some(REMOTE)).answers(InstructRefusal::NotRunning);
    let mut seen = Seen::default();
    beside(&world, &link, async |mut stops| {
        for _ in 0..3 {
            one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
        }
        link.wake.add_permits(1);
        let answered = stops.answered().await.unwrap();
        settle(&world.authority, &mut seen, answered).await;
        one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
    })
    .await;
    assert_eq!(link.stops(), [attempt]);
    assert_eq!(launched(&link), []);
    let state = world.state(job).await;
    assert_eq!(state.attempts[0].status, AttemptStatus::Cancelled);
}

/// Passes do not send a stop again to a node that did not answer; the end
/// of the wait does, and the cancel stays unsettled all along.
#[tokio::test(start_paused = true)]
async fn a_node_that_does_not_answer_is_tried_once_per_wait() {
    let world = World::new();
    let (job, attempt) = running(&world, "away", REMOTE).await;
    let stop = cancel(&world, job).await;
    let link = Held::new(None).fails(2);
    let mut seen = Seen::default();
    beside(&world, &link, async |mut stops| {
        for tries in 1..=2 {
            one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
            link.until_stops(tries).await;
            for _ in 0..5 {
                one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
            }
            assert_eq!(link.stops(), vec![attempt; tries]);
            tokio::time::advance(RETRY).await;
            let answered = stops.answered().await.unwrap();
            settle(&world.authority, &mut seen, answered).await;
            assert_eq!(status(&world, job, stop).await, OperationStatus::Dispatched);
        }
        one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
        link.until_stops(3).await;
    })
    .await;
}

/// A session its node opens cuts the wait short, also one opened while the
/// failing send was still on its way. The clock never moves here, so a stop
/// that waited for it would leave the test stuck.
#[tokio::test(start_paused = true)]
async fn a_node_that_returns_is_sent_its_stop_at_once() {
    for during_send in [true, false] {
        let world = World::new();
        let (job, attempt) = running(&world, "away", REMOTE).await;
        cancel(&world, job).await;
        let mut link = Held::new(None).fails(1);
        link.returns_during_send = during_send;
        let mut seen = Seen::default();
        beside(&world, &link, async |mut stops| {
            one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
            link.until_stops(1).await;
            if !during_send {
                for _ in 0..20 {
                    world.state(job).await;
                }
                link.returned.notify_waiters();
            }
            let answered = stops.answered().await.unwrap();
            settle(&world.authority, &mut seen, answered).await;
            one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
            link.until_stops(2).await;
        })
        .await;
        assert_eq!(link.stops(), [attempt, attempt]);
    }
}

/// Two stops for one node go one after the other, and one that fails lets
/// the next have its turn.
#[tokio::test(start_paused = true)]
async fn a_node_is_sent_one_stop_at_a_time() {
    let world = World::new();
    let (one, first) = running(&world, "one", REMOTE).await;
    let (two, second) = running(&world, "two", REMOTE).await;
    cancel(&world, one).await;
    cancel(&world, two).await;
    let link = Held::new(Some(REMOTE)).fails(1);
    let mut seen = Seen::default();
    beside(&world, &link, async |mut stops| {
        for _ in 0..3 {
            one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
        }
        link.until_stops(1).await;
        assert_eq!(link.stops(), [first]);
        link.wake.add_permits(1);
        for _ in 0..20 {
            world.state(one).await;
        }
        assert_eq!(link.stops(), [first], "the wait holds the whole line");
        tokio::time::advance(RETRY).await;
        link.until_stops(2).await;
        assert_eq!(link.stops(), [first, second]);
    })
    .await;
}

/// The jobs the link was asked to place.
fn placed(link: &Held) -> usize {
    let asked = link.inner.asked().into_iter();
    asked.filter(|a| matches!(a, Asked::Place(_))).count()
}

/// In one pass the stop waits for none of the placements of older jobs
/// that were in line first: it is sent while the first one is not decided.
#[tokio::test(start_paused = true)]
async fn a_cancel_goes_before_the_placements_in_line() {
    let world = World::new();
    for key in ["a", "b", "c"] {
        world.created(key).await;
    }
    let (job, _) = running(&world, "cancelled", REMOTE).await;
    cancel(&world, job).await;
    let mut link = Held::new(None).places_on(OTHER);
    link.place = Semaphore::new(0);
    let mut seen = Seen::default();
    beside(&world, &link, async |mut stops| {
        let drive = async {
            link.until_stops(1).await;
            assert!(placed(&link) <= 1);
            link.place.add_permits(3);
        };
        tokio::join!(
            one_pass(&world.authority, &link, &mut seen, &mut stops, None),
            drive
        );
        assert_eq!(placed(&link), 3);
    })
    .await;
}

/// A cancel accepted during a slow placement is sent before the next one
/// is decided.
#[tokio::test(start_paused = true)]
async fn a_cancel_that_comes_during_a_placement_waits_for_that_one_only() {
    let world = World::new();
    let (job, _) = running(&world, "cancelled", REMOTE).await;
    for key in ["a", "b", "c"] {
        world.created(key).await;
    }
    let mut link = Held::new(None).places_on(OTHER);
    link.place = Semaphore::new(0);
    let mut seen = Seen::default();
    beside(&world, &link, async |mut stops| {
        let placing = link.asked.notified();
        let drive = async {
            placing.await;
            cancel(&world, job).await;
            tokio::time::advance(LOOK).await;
            link.place.add_permits(1);
            link.until_stops(1).await;
            assert!(placed(&link) <= 2);
            link.place.add_permits(2);
        };
        tokio::join!(
            one_pass(&world.authority, &link, &mut seen, &mut stops, None),
            drive
        );
        assert_eq!(placed(&link), 3);
    })
    .await;
}

/// A checkpoint asked for before the cancel of the same job is still asked
/// of the node first, so the cut the user wanted is made. The checkpoint
/// takes so long that the pass looks for cancels after it, finds this one,
/// and does not send its stop again when its own turn comes.
#[tokio::test(start_paused = true)]
async fn a_cancel_goes_once_and_behind_the_checkpoint_of_its_own_job() {
    let world = World::new();
    let (job, attempt) = running(&world, "both", REMOTE).await;
    world
        .submit(job, "checkpoint", Command::Checkpoint { attempt })
        .await
        .unwrap();
    cancel(&world, job).await;
    let link = Held::new(Some(REMOTE));
    let mut seen = Seen::default();
    beside(&world, &link, async |mut stops| {
        let cutting = link.asked.notified();
        let drive = async {
            cutting.await;
            tokio::time::advance(LOOK).await;
            link.wake.add_permits(10);
        };
        tokio::join!(
            one_pass(&world.authority, &link, &mut seen, &mut stops, None),
            drive
        );
        for _ in 0..20 {
            world.state(job).await;
        }
    })
    .await;
    let told = link.inner.instructions();
    assert!(
        matches!(
            told[..],
            [
                (_, _, Instruction::Checkpoint { .. }),
                (_, _, Instruction::Stop { .. })
            ]
        ),
        "{told:?}"
    );
}

/// The first pass after a restart sends the stop the last process left
/// unsettled, and starts other jobs without waiting for its answer.
#[tokio::test(start_paused = true)]
async fn a_restart_sends_unsettled_stops_beside_its_first_pass() {
    let world = World::new();
    let (away, attempt) = running(&world, "away", REMOTE).await;
    let stop = cancel(&world, away).await;
    world
        .authority
        .mark_authority(away, stop, OperationMark::Dispatched)
        .await
        .unwrap();
    let next = world.created("next").await;
    let link = Held::new(Some(REMOTE)).places_on(OTHER);
    let mut seen = Seen::default();
    beside(&world, &link, async |mut stops| {
        one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
        link.until_stops(1).await;
    })
    .await;
    assert_eq!(link.stops(), [attempt]);
    assert_eq!(launched(&link), [world.state(next).await.attempts[0].id]);
}

/// The attempt ends on its own.
async fn succeed(world: &World, job: JobId, attempt: AttemptId) {
    let exited = Observation::Exited {
        attempt,
        generation: world.state(job).await.job.generation,
        outcome: ExitOutcome::Succeeded,
    };
    world
        .authority
        .observe_authority(job, exited)
        .await
        .unwrap();
}

/// The attempt of a stop that waits in line behind a silent node ends on
/// its own. Nothing is left to stop, so the stop is not sent.
#[tokio::test(start_paused = true)]
async fn a_stop_in_line_is_not_sent_once_its_attempt_ended() {
    let world = World::new();
    let (one, first) = running(&world, "one", REMOTE).await;
    let (two, second) = running(&world, "two", REMOTE).await;
    let (three, third) = running(&world, "three", REMOTE).await;
    let link = Held::new(Some(REMOTE));
    let mut seen = Seen::default();
    beside(&world, &link, async |mut stops| {
        for job in [one, two, three] {
            cancel(&world, job).await;
            one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
        }
        link.until_stops(1).await;
        succeed(&world, two, second).await;
        link.wake.add_permits(1);
        link.until_stops(2).await;
        assert_eq!(link.stops(), [first, third]);
    })
    .await;
}

/// The attempt ends on its own while its stop is on its way. What the node
/// then answers writes nothing.
#[tokio::test(start_paused = true)]
async fn an_answer_after_the_attempt_ended_changes_nothing() {
    let refusals = [
        InstructRefusal::NotRunning,
        InstructRefusal::Internal {
            reason: "late".into(),
        },
    ];
    for reason in refusals {
        let world = World::new();
        let (job, attempt) = running(&world, "ends", REMOTE).await;
        cancel(&world, job).await;
        let link = Held::new(Some(REMOTE)).answers(reason);
        let mut seen = Seen::default();
        beside(&world, &link, async |mut stops| {
            one_pass(&world.authority, &link, &mut seen, &mut stops, None).await;
            link.until_stops(1).await;
            succeed(&world, job, attempt).await;
            let ended = world.state(job).await;
            link.wake.add_permits(1);
            let answered = stops.answered().await.unwrap();
            settle(&world.authority, &mut seen, answered).await;
            assert_eq!(world.state(job).await, ended);
        })
        .await;
    }
}

/// The loop over a node's own authority, woken by a counter of the test's.
fn looped() -> (tempfile::TempDir, Arc<crate::node::Node>, World) {
    let (dir, node) = crate::ops::tests::node();
    let mut world = World::new();
    world.authority = node.authority.clone();
    (dir, node, world)
}

/// A stop its node answered `Busy` is sent again after the next commit, or
/// after `RETRY`, and not because it was answered.
#[tokio::test(start_paused = true)]
async fn a_busy_node_is_asked_again_after_a_commit_or_the_wait() {
    let (_dir, node, world) = looped();
    let (job, attempt) = running(&world, "busy", REMOTE).await;
    cancel(&world, job).await;
    let link = Held::new(None).answers(InstructRefusal::Busy {
        what: "a checkpoint".into(),
    });
    let (commit, commits) = watch::channel(0);
    let settled = async || {
        for _ in 0..50 {
            world.state(job).await;
        }
        link.stops()
    };
    let drive = async {
        link.until_stops(1).await;
        assert_eq!(settled().await, [attempt]);
        commit.send(1).unwrap();
        link.until_stops(2).await;
        assert_eq!(settled().await, [attempt; 2]);
        tokio::time::advance(RETRY).await;
        link.until_stops(3).await;
        assert_eq!(settled().await, [attempt; 3]);
    };
    tokio::select! {
        () = run_over(&node, &link, commits) => panic!("the loop ended"),
        () = drive => {}
        () = stuck() => {}
    }
}

/// With the authority's thread gone the loop ends although a stop is still
/// on its way, and drops it.
#[tokio::test(start_paused = true)]
async fn the_loop_ends_with_a_stop_on_its_way() {
    let (_dir, node, world) = looped();
    let (job, _) = running(&world, "away", REMOTE).await;
    cancel(&world, job).await;
    let link = Held::new(Some(REMOTE));
    let (commit, commits) = watch::channel(0);
    let gone = async {
        link.until_stops(1).await;
        drop(commit);
    };
    tokio::select! {
        ((), ()) = async { tokio::join!(run_over(&node, &link, commits), gone) } => {}
        () = stuck() => {}
    }
}
