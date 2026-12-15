//! Real journal and dispatch loop, with explicit release of each launch RPC.

use std::sync::Mutex;

use fabric_core::BoxFuture;
use fabric_core::managed::launch::{GrantToken, LaunchRequest};
use fabric_core::managed::{Command, ManagedJob};
use tokio::sync::{mpsc, oneshot};

use super::*;
use crate::error::NodeError;
use crate::launch::fixture::{FakeLink, OTHER, REMOTE, World};

type Start = (NodeId, AttemptId, oneshot::Sender<()>);

struct GatedLink {
    starts: mpsc::UnboundedSender<Start>,
    inner: FakeLink,
    active: Mutex<HashSet<NodeId>>,
}

impl GatedLink {
    fn new() -> (Self, mpsc::UnboundedReceiver<Start>) {
        let (starts, calls) = mpsc::unbounded_channel();
        (
            Self {
                starts,
                inner: FakeLink::new(),
                active: Mutex::default(),
            },
            calls,
        )
    }
}

impl Link for GatedLink {
    fn launch(
        &self,
        target: NodeId,
        request: LaunchRequest,
    ) -> BoxFuture<'_, Result<LaunchAnswer, NodeError>> {
        Box::pin(async move {
            {
                let mut active = self.active.lock().unwrap();
                assert!(active.insert(target), "overlapping sends to one peer");
                assert!(active.len() <= MAX_LAUNCH_PEERS, "too many peers");
            }
            let (release, wait) = oneshot::channel();
            self.starts
                .send((target, request.token.attempt, release))
                .unwrap();
            wait.await.unwrap();
            let result = self.inner.launch(target, request).await;
            assert!(self.active.lock().unwrap().remove(&target));
            result
        })
    }

    fn instruct(
        &self,
        target: NodeId,
        token: GrantToken,
        instruction: Instruction,
    ) -> BoxFuture<'_, Result<InstructAnswer, NodeError>> {
        self.inner.instruct(target, token, instruction)
    }

    fn place<'a>(
        &'a self,
        job: &'a ManagedJob,
        ask: &'a PlacementAsk,
    ) -> BoxFuture<'a, PlacementDecision> {
        self.inner.place(job, ask)
    }
}

async fn jobs(world: &World, count: usize) -> Vec<JobId> {
    for i in 0..count {
        world.created(&format!("create-{i}")).await;
    }
    world
        .authority
        .list()
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.job.id)
        .collect()
}

#[tokio::test]
async fn a_blocked_peer_cannot_hold_up_another_peer_or_launch_a_queued_cancel() {
    let world = World::new();
    let ids = jobs(&world, 4).await;
    let slow = world.granted(ids[0], REMOTE).await;
    let cancelled = world.granted(ids[1], REMOTE).await;
    let fast = world.granted(ids[2], OTHER).await;
    let next = world.granted(ids[3], OTHER).await;
    let (link, mut calls) = GatedLink::new();
    *link.inner.instruct_answer.lock().unwrap() = InstructAnswer::Refused {
        reason: InstructRefusal::NotRunning,
    };
    let mut seen = Seen::default();
    let drive = async {
        let (peer, attempt, unblock) = calls.recv().await.unwrap();
        assert_eq!((peer, attempt), (REMOTE, slow));
        for expected in [fast, next] {
            let (peer, attempt, release) = calls.recv().await.unwrap();
            assert_eq!((peer, attempt), (OTHER, expected));
            release.send(()).unwrap();
        }
        world
            .submit(
                ids[1],
                "cancel",
                Command::CancelJob {
                    reason: "operator".into(),
                },
            )
            .await
            .unwrap();
        unblock.send(()).unwrap();
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(pass(&world.authority, &link, &mut seen), drive);
        pass(&world.authority, &link, &mut seen).await;
    })
    .await
    .expect("healthy launches must progress before releasing the slow peer");
    assert!(calls.is_empty());
    assert_eq!(link.inner.started(), 3);
    assert_eq!(
        world.state(ids[1]).await.attempt(cancelled).unwrap().status,
        AttemptStatus::Cancelled
    );
    let instructions = link.inner.instructions();
    assert_eq!(instructions.len(), 1);
    assert_eq!(instructions[0].1.attempt, cancelled);
    assert!(matches!(instructions[0].2, Instruction::Stop { .. }));
}

#[tokio::test]
async fn dispatch_refills_one_of_eight_slots_without_waiting_for_the_rest() {
    let world = World::new();
    let ids = jobs(&world, 9).await;
    let mut expected = HashSet::new();
    for (i, &job) in ids.iter().enumerate() {
        let node = NodeId::from_bytes([u8::try_from(i + 10).unwrap(); 32]);
        expected.insert(world.granted(job, node).await);
    }
    let (link, mut calls) = GatedLink::new();
    let mut seen = Seen::default();
    let drive = async {
        let mut held = Vec::new();
        for _ in 0..8 {
            let (_, attempt, release) = calls.recv().await.unwrap();
            assert!(expected.remove(&attempt));
            held.push(release);
        }
        // All journal reads already enqueued have run by this barrier.
        world.authority.list().await.unwrap();
        assert_eq!(link.active.lock().unwrap().len(), 8);
        held.pop().unwrap().send(()).unwrap();
        let (_, last, release) = calls.recv().await.unwrap();
        assert!(expected.remove(&last));
        assert!(expected.is_empty());
        assert_eq!(link.active.lock().unwrap().len(), 8);
        for release in held.into_iter().chain([release]) {
            release.send(()).unwrap();
        }
    };
    tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(pass(&world.authority, &link, &mut seen), drive);
    })
    .await
    .expect("one released slot must admit the ninth peer");
    assert!(link.active.lock().unwrap().is_empty());
    assert_eq!(link.inner.started(), 9);
    assert_eq!(seen.launched.len(), 9);
}
