//! A launch the link lost, asked for again: the node's own answer decides,
//! and in every other case the attempt stays `unknown` and runs once.

use fabric_core::managed::launch::Heartbeat;
use fabric_core::managed::{Command, JobPolicy, RestartPolicy, UNAVAILABLE_AFTER_MS};

use super::*;
use crate::launch::fixture::{FakeLink, Lost, OTHER, REMOTE, World};

/// A pass in which `REMOTE` answered a ping before it.
async fn pass_answered(world: &World, link: &FakeLink, seen: &mut Seen) {
    seen.answered.insert(REMOTE);
    pass(&world.authority, link, seen).await;
}

async fn silence(world: &World, dwells: u64) {
    world
        .authority
        .tick(crate::clock::mono_ms() + dwells * UNAVAILABLE_AFTER_MS)
        .await
        .unwrap();
}

async fn status(world: &World, job: JobId) -> AttemptStatus {
    let state = world.state(job).await;
    assert_eq!(state.attempts.len(), 1, "a second attempt was granted");
    state.attempts[0].status.clone()
}

async fn heartbeat(world: &World, job: JobId) {
    let state = world.state(job).await;
    let token = token_of(&state, state.attempts[0].id).unwrap();
    world
        .authority
        .heartbeat(
            REMOTE,
            Heartbeat {
                attempts: vec![token],
                running: true,
                activity: None,
            },
        )
        .await
        .unwrap();
}

/// The link loses the next launch, which this pass sends.
async fn lose(world: &World, link: &FakeLink, seen: &mut Seen, lost: Lost) {
    link.lost.lock().unwrap().push_back(lost);
    pass(&world.authority, link, seen).await;
}

/// A job whose first launch the link lost, silent until it is `unknown`.
async fn unknown(world: &World, link: &FakeLink, seen: &mut Seen, lost: Lost) -> JobId {
    let job = world.created("create").await;
    world.granted(job, REMOTE).await;
    lose(world, link, seen, lost).await;
    silence(world, 1).await;
    assert_eq!(status(world, job).await, AttemptStatus::Unknown);
    job
}

#[tokio::test]
async fn a_launch_the_node_never_had_is_taken_once_the_node_answers() {
    let world = World::new();
    let (link, mut seen) = (FakeLink::new(), Seen::default());
    let job = unknown(&world, &link, &mut seen, Lost::Request).await;
    let revision = world.state(job).await.job.revision;

    pass(&world.authority, &link, &mut seen).await;
    assert_eq!(link.launches().len(), 1, "sent to a node still silent");
    assert_eq!(seen.unheard, BTreeSet::from([REMOTE]));

    pass_answered(&world, &link, &mut seen).await;
    let sent = link.launches();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0], sent[1], "another node or another grant");
    assert_eq!(link.started(), 1);
    // The answer alone is not presence: the runner's heartbeat is.
    assert_eq!(world.state(job).await.job.revision, revision);
    heartbeat(&world, job).await;
    assert_eq!(status(&world, job).await, AttemptStatus::Granted);
    pass_answered(&world, &link, &mut seen).await;
    assert_eq!(link.launches().len(), 2);
}

/// The launch arrived and only its answer was lost. It ends the same when
/// either machine restarted since: the authority asks anew, and the runner
/// answers from the marker on its disk
/// (`runner::a_launch_is_idempotent_by_attempt`).
#[tokio::test]
async fn a_launch_that_arrived_stays_unknown_and_never_runs_again() {
    for restart in [false, true] {
        let mut world = World::new();
        let (link, mut seen) = (FakeLink::new(), Seen::default());
        let job = unknown(&world, &link, &mut seen, Lost::Answer).await;
        if restart {
            world = world.reopen_fair();
            seen = Seen::default();
        }
        let revision = world.state(job).await.job.revision;
        for _ in 0..3 {
            pass_answered(&world, &link, &mut seen).await;
        }
        assert_eq!(link.launches().len(), 2, "asked again after its answer");
        assert_eq!(link.started(), 1, "the job ran twice");
        assert_eq!(status(&world, job).await, AttemptStatus::Unknown);
        assert_eq!(world.state(job).await.job.revision, revision);
        assert!(seen.unheard.is_empty(), "still probed");
        // As before, only word of the attempt itself brings it back.
        heartbeat(&world, job).await;
        assert_eq!(status(&world, job).await, AttemptStatus::Granted);
    }
}

#[tokio::test]
async fn a_lost_launch_is_asked_for_after_a_restart_of_the_authority() {
    let mut world = World::new();
    let link = FakeLink::new();
    let job = unknown(&world, &link, &mut Seen::default(), Lost::Request).await;
    world = world.reopen_fair();
    let mut seen = Seen::default();
    pass(&world.authority, &link, &mut seen).await;
    assert_eq!(seen.unheard, BTreeSet::from([REMOTE]));
    pass_answered(&world, &link, &mut seen).await;
    assert_eq!(link.started(), 1);
    heartbeat(&world, job).await;
    assert_eq!(status(&world, job).await, AttemptStatus::Granted);
}

#[tokio::test]
async fn a_link_silent_twice_runs_the_attempt_at_most_once() {
    for second in [Lost::Request, Lost::Answer] {
        let world = World::new();
        let (link, mut seen) = (FakeLink::new(), Seen::default());
        let job = unknown(&world, &link, &mut seen, Lost::Request).await;
        link.lost.lock().unwrap().push_back(second);
        pass_answered(&world, &link, &mut seen).await;
        assert_eq!(status(&world, job).await, AttemptStatus::Unknown);
        assert_eq!(seen.unheard, BTreeSet::from([REMOTE]), "not probed again");
        for _ in 0..2 {
            pass_answered(&world, &link, &mut seen).await;
        }
        assert_eq!(link.launches().len(), 3);
        assert_eq!(link.started(), 1);
        assert_eq!(status(&world, job).await, AttemptStatus::Unknown);
    }
}

#[tokio::test]
async fn a_node_silent_again_holds_up_a_pass_for_one_launch_only() {
    let world = World::new();
    let (link, mut seen) = (FakeLink::new(), Seen::default());
    for key in ["one", "two", "three"] {
        let job = world.created(key).await;
        world.granted(job, REMOTE).await;
    }
    link.lost.lock().unwrap().extend([Lost::Request; 4]);
    pass(&world.authority, &link, &mut seen).await;
    silence(&world, 1).await;
    pass_answered(&world, &link, &mut seen).await;
    assert_eq!(link.launches().len(), 4, "waited for a silent node twice");
    assert_eq!(seen.unheard, BTreeSet::from([REMOTE]));
    pass_answered(&world, &link, &mut seen).await;
    assert_eq!(link.started(), 3);
}

#[tokio::test]
async fn a_refusal_leaves_the_attempt_unknown() {
    let world = World::new();
    let (link, mut seen) = (FakeLink::new(), Seen::default());
    let job = unknown(&world, &link, &mut seen, Lost::Request).await;
    let refuse = |reason| {
        *link.launch_answer.lock().unwrap() = LaunchAnswer::Refused { reason };
    };
    // Full now is not full for good.
    refuse(LaunchRefusal::AtCapacity);
    pass_answered(&world, &link, &mut seen).await;
    refuse(LaunchRefusal::Inconsistent {
        reason: "no".into(),
    });
    pass_answered(&world, &link, &mut seen).await;
    assert_eq!(link.launches().len(), 3);
    pass_answered(&world, &link, &mut seen).await;
    assert_eq!(link.launches().len(), 3);
    assert_eq!(status(&world, job).await, AttemptStatus::Unknown);
}

#[tokio::test]
async fn an_attempt_seen_started_cancelled_or_stopped_is_never_asked_for() {
    for case in ["started", "cancelled", "stopped"] {
        let world = World::new();
        let (link, mut seen) = (FakeLink::new(), Seen::default());
        let job = world.created("create").await;
        let attempt = world.granted(job, REMOTE).await;
        lose(&world, &link, &mut seen, Lost::Request).await;
        if case == "started" {
            world.started(job, attempt).await;
        }
        silence(&world, 1).await;
        match case {
            "cancelled" => {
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
            }
            "stopped" => {
                let grant = world.state(job).await.attempts[0].granted_by;
                world
                    .authority
                    .provider_stopped(job, attempt, grant, REMOTE)
                    .await
                    .unwrap();
            }
            _ => {}
        }
        *link.instruct_failures.lock().unwrap() = 9;
        assert_eq!(status(&world, job).await, AttemptStatus::Unknown);
        pass_answered(&world, &link, &mut seen).await;
        assert_eq!(link.launches().len(), 1, "{case}");
        // The writer's own check, which the job query cannot stand in for.
        assert!(
            matches!(
                world.authority.plan_launch(job, attempt).await.unwrap(),
                CurrentLaunch::Obsolete
            ),
            "{case}"
        );
    }
}

/// Without this the policy could take the grant and start a replacement
/// while the first node is taking the attempt.
#[tokio::test]
async fn the_recovery_policy_waits_while_the_node_is_asked() {
    let world = World::new();
    let (link, mut seen) = (FakeLink::new(), Seen::default());
    let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
    policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
    let job = world.created_with_policy("create", policy).await;
    let attempt = world.granted(job, REMOTE).await;
    lose(&world, &link, &mut seen, Lost::Request).await;
    silence(&world, 1).await;
    let before = world.state(job).await.job.revision;
    assert!(matches!(
        world.authority.plan_launch(job, attempt).await.unwrap(),
        CurrentLaunch::Ask(_)
    ));
    silence(&world, 9).await;
    assert_eq!(world.state(job).await.job.revision, before);
    world.authority.asked(attempt, false).await.unwrap();
    // The policy has nothing to restart from and records that.
    silence(&world, 9).await;
    assert_ne!(world.state(job).await.job.revision, before);
}

/// A machine that took the jobs over replaces what the last manager had it
/// run, so it does not ask itself for that. Another machine is asked.
#[tokio::test]
async fn a_new_manager_never_asks_itself_for_what_it_replaces() {
    let world = World::new();
    let (link, mut seen) = (FakeLink::new(), Seen::default());
    let job = unknown(&world, &link, &mut seen, Lost::Request).await;
    let attempt = world.state(job).await.attempts[0].id;
    let copy = world
        .authority
        .with_journal(false, |journal| Ok(journal.copy(u64::MAX)?.unwrap()))
        .await
        .unwrap();
    for (manager, asks) in [(REMOTE, false), (OTHER, true)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority.sqlite");
        std::fs::write(&path, &copy).unwrap();
        let mut journal = fabric_journal::Journal::open(&path).unwrap();
        let next = journal
            .appoint(manager, |_| {
                Ok::<_, fabric_journal::CommitError>(
                    fabric_core::managed::succession::Signature::from_bytes([0; 64]),
                )
            })
            .unwrap();
        journal.take_over(manager, &next).unwrap();
        assert!(journal.handed_over(attempt).unwrap());
        let launch = current_launch(&journal, job, attempt, manager).unwrap();
        assert_eq!(matches!(launch, CurrentLaunch::Ask(_)), asks, "{manager}");
        assert_eq!(
            matches!(launch, CurrentLaunch::Obsolete),
            !asks,
            "{manager}"
        );
    }
}
