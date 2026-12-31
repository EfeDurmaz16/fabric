//! A job lost before a checkpoint, under `restart_from_source`: when it
//! leaves the silent machine, and what happens while no other can take it;
//! and the same job when its agent met a usage limit there.
use super::*;
use crate::clock::mono_ms;
use crate::launch::fixture::{FakeLink, OTHER, REMOTE, World};
use fabric_core::managed::launch::Heartbeat;
use fabric_core::managed::{
    Command, Envelope, GrantToken, Intent, JobPolicy, OperationKey, RestartPolicy, SourceBinding,
    StoredResult, UNAVAILABLE_AFTER_MS,
};

/// A job that runs on `REMOTE` from an immutable source.
async fn running(world: &World) -> (JobId, AttemptId) {
    running_under(world, RecoveryPolicy::RestartFromSource).await
}

async fn running_under(world: &World, recovery: RecoveryPolicy) -> (JobId, AttemptId) {
    let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
    policy.recovery = recovery;
    let answer = world
        .authority
        .submit(Envelope {
            key: OperationKey::parse("create").unwrap(),
            job: None,
            expected: None,
            body: Command::CreateJob {
                intent: Intent {
                    goal: "edit".into(),
                    harness: fabric_core::harness::HarnessKind::Codex,
                    acceptance: Vec::new(),
                },
                source: SourceBinding::Snapshot {
                    snapshot: SnapshotId::of(b"source"),
                },
                policy,
            },
        })
        .await
        .unwrap();
    let StoredResult::Accepted(made) = answer.result else {
        panic!("refused");
    };
    let attempt = world.granted(made.job, REMOTE).await;
    world.started(made.job, attempt).await;
    (made.job, attempt)
}

/// The machine stays silent for both thresholds; `ready` opens the gate.
async fn silent(world: &World, ready: HashSet<AttemptId>) -> Vec<Replaceable> {
    let now = mono_ms();
    let tick = |at, ready| world.authority.tick_gated(at, ready);
    tick(now + UNAVAILABLE_AFTER_MS, HashSet::new())
        .await
        .unwrap();
    tick(now + 2 * UNAVAILABLE_AFTER_MS, ready)
        .await
        .unwrap()
        .waiting
}

#[tokio::test]
async fn a_lost_job_stays_with_its_machine_until_another_can_take_it() {
    let world = World::new();
    let link = FakeLink::new();
    let (job, attempt) = running(&world).await;
    let waiting = silent(&world, HashSet::new()).await;
    assert_eq!(waiting.len(), 1);
    assert_eq!((waiting[0].attempt, waiting[0].lost), (attempt, REMOTE));
    assert!(
        replaceable_over(&world.authority, &link, waiting.clone())
            .await
            .is_empty()
    );
    let state = world.state(job).await;
    assert_eq!(state.attempts[0].status, AttemptStatus::Unknown);

    // It comes back before another machine is found, and keeps its job.
    let token = GrantToken {
        job,
        attempt,
        generation: state.attempts[0].generation,
    };
    let beat = Heartbeat {
        attempts: vec![token],
        running: true,
        activity: None,
    };
    world.authority.heartbeat(REMOTE, beat).await.unwrap();
    let state = world.state(job).await;
    assert_eq!(state.attempts[0].status, AttemptStatus::Running);

    // Lost again, with another machine free: the job moves once.
    *link.place_on.lock().unwrap() = Some(OTHER);
    let ready = replaceable_over(&world.authority, &link, waiting).await;
    assert_eq!(ready, HashSet::from([attempt]));
    assert!(silent(&world, ready).await.is_empty());
    pass(&world.authority, &link, &mut Seen::default()).await;
    let state = world.state(job).await;
    assert!(matches!(
        state.attempts[0].status,
        AttemptStatus::Superseded { .. }
    ));
    assert_eq!(state.attempts.len(), 2);
    assert_eq!(
        state.attempts[1].resource,
        ResourceRef::Node { node: OTHER }
    );
}

#[tokio::test]
async fn a_restart_that_finds_no_machine_waits_and_a_cancel_ends_the_wait() {
    let world = World::new();
    let link = FakeLink::new();
    let (job, attempt) = running(&world).await;
    // The machine that was free is gone when the restart is placed.
    silent(&world, HashSet::from([attempt])).await;
    for _ in 0..2 {
        pass(&world.authority, &link, &mut Seen::default()).await;
        let state = world.state(job).await;
        assert_eq!(state.attempts.len(), 1);
        assert_eq!(state.job.state, fabric_core::managed::JobState::Active);
    }
    world
        .submit(
            job,
            "cancel",
            Command::CancelJob {
                reason: "enough".into(),
            },
        )
        .await
        .unwrap();
    *link.place_on.lock().unwrap() = Some(OTHER);
    pass(&world.authority, &link, &mut Seen::default()).await;
    let state = world.state(job).await;
    assert_eq!(state.attempts.len(), 1, "a cancelled job started again");
}

/// Reports the end of a turn on `node` as its runner does: the harness
/// receipt with `status`, the look for another machine, the failure.
async fn fails(
    world: &World,
    link: &FakeLink,
    (job, attempt): (JobId, AttemptId),
    node: NodeId,
    status: ReceiptStatus,
) -> Result<Transition, fabric_core::managed::FenceVerdict> {
    let state = world.state(job).await;
    let generation = state.attempt(attempt).unwrap().generation;
    let token = GrantToken {
        job,
        attempt,
        generation,
    };
    let receipt = TaskReceipt {
        task: state.job.primary,
        class: TaskClass::Harness,
        status,
        exit: None,
        interrupted: false,
        workspace: None,
    };
    let report = |observation| world.authority.report(token, Some(node), observation);
    report(Observation::Receipts {
        attempt,
        generation,
        receipts: vec![receipt],
    })
    .await
    .unwrap()
    .unwrap();
    leave_limited(&world.authority, link, token, node)
        .await
        .unwrap();
    report(Observation::Exited {
        attempt,
        generation,
        outcome: ExitOutcome::Failed { code: Some(1) },
    })
    .await
    .unwrap()
}

fn limit_on(node: NodeId) -> ReceiptStatus {
    ReceiptStatus::Blocked {
        reason: UsageLimit {
            agent: "codex".into(),
            node,
            until_ms: None,
        }
        .to_string(),
    }
}

#[tokio::test]
async fn a_usage_limit_moves_the_job_and_the_fence_refuses_the_failed_result() {
    let world = World::new();
    let link = FakeLink::new();
    let (job, attempt) = running(&world).await;
    *link.place_on.lock().unwrap() = Some(OTHER);
    let late = fails(&world, &link, (job, attempt), REMOTE, limit_on(REMOTE)).await;
    assert!(late.is_err(), "the failed result was recorded: {late:?}");
    pass(&world.authority, &link, &mut Seen::default()).await;
    let state = world.state(job).await;
    assert!(matches!(
        state.attempts[0].status,
        AttemptStatus::Superseded { .. }
    ));
    assert_eq!(state.attempts.len(), 2);
    let second = state.attempts[1].clone();
    assert_eq!(second.resource, ResourceRef::Node { node: OTHER });

    // The next machine is out of quota too, and none is left: the job stops
    // there, and both are remembered as tried.
    world.started(job, second.id).await;
    *link.place_on.lock().unwrap() = None;
    fails(&world, &link, (job, second.id), OTHER, limit_on(OTHER))
        .await
        .unwrap();
    let state = world.state(job).await;
    assert_eq!(state.attempts[1].status, AttemptStatus::Failed);
    assert_eq!(
        limited_nodes(&world.authority, job, state.job.primary)
            .await
            .unwrap(),
        [REMOTE, OTHER]
    );
    pass(&world.authority, &link, &mut Seen::default()).await;
    assert_eq!(world.state(job).await.attempts.len(), 2);
}

#[tokio::test]
async fn only_a_limit_of_a_job_that_may_restart_moves_it() {
    let exited = ReceiptStatus::Exited;
    let other = ReceiptStatus::Blocked {
        reason: "usage limit: something else".into(),
    };
    for (recovery, status) in [
        (RecoveryPolicy::RestartFromSource, exited),
        (RecoveryPolicy::RestartFromSource, other),
        (RecoveryPolicy::RestartFromAcknowledged, limit_on(REMOTE)),
        (RecoveryPolicy::Block, limit_on(REMOTE)),
    ] {
        let world = World::new();
        let link = FakeLink::new();
        let (job, attempt) = running_under(&world, recovery).await;
        *link.place_on.lock().unwrap() = Some(OTHER);
        fails(&world, &link, (job, attempt), REMOTE, status)
            .await
            .unwrap();
        pass(&world.authority, &link, &mut Seen::default()).await;
        let state = world.state(job).await;
        assert_eq!(state.attempts.len(), 1, "{recovery:?}");
        assert_eq!(state.attempts[0].status, AttemptStatus::Failed);
    }
}
