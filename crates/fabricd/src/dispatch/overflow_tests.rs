//! The real journal, dispatcher and stdin-driven actuator, with a scripted peer.
use super::*;
use crate::launch::fixture::{FakeLink, OTHER, OWN, REMOTE, World};
use fabric_core::harness::HarnessKind;
use fabric_core::managed::{
    Command, Envelope, Intent, JobPolicy, OperationKey, RestartPolicy, SourceBinding, StoredResult,
};
use std::fs;
use std::num::NonZeroU16;

fn pool_config(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let path = dir.path().join("pool.toml");
    fs::write(
        &path,
        format!(
            r#"
command = ["/bin/sh", "-c", "cat >/dev/null", "pool-test"]
ttl_ms = 120000
[routes]
"{REMOTE}" = "{OTHER}"
[overflow]
primaries = ["{REMOTE}"]
disk_bytes = 4294967296
"#
        ),
    )
    .unwrap();
    path
}

async fn submit(authority: &Authority, key: &str) -> PendingEffect {
    let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
    policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
    let answer = authority
        .submit(Envelope {
            key: OperationKey::parse(key).unwrap(),
            job: None,
            expected: None,
            body: Command::CreateJob {
                intent: Intent {
                    goal: "build".into(),
                    harness: HarnessKind::Codex,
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
    let StoredResult::Accepted(created) = answer.result else {
        panic!("create rejected")
    };
    PendingEffect {
        job: created.job,
        operation: created.operation,
        kind: CommandKind::CreateJob,
        create_pin: None,
    }
}

#[tokio::test]
async fn overflow_requires_explicit_owner_consent_and_compatible_routes() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let config = pool_config(&dir);
    let pool = Pool::load(&config).unwrap().unwrap();
    for key in [
        "regular",
        "facade:agent:capsule-overflow-v1:foo",
        "capsule-overflow-v1:",
    ] {
        let effect = submit(&world.authority, key).await;
        assert!(!overflow_job(&world.state(effect.job).await));
    }
    let effect = submit(&world.authority, "capsule-overflow-v1:test").await;
    let mut state = world.state(effect.job).await;
    assert!(overflow_job(&state));
    state.job.policy.placement.pin = Some(OWN);
    assert!(!overflow_job(&state));
    state.job.policy.placement.pin = None;
    state.job.policy.recovery = RecoveryPolicy::Block;
    assert!(!overflow_job(&state));
    state.job.policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
    state.job.intent.harness = HarnessKind::ClaudeCode;
    assert!(!overflow_job(&state));
    assert!(!pool.permits_overflow(4_294_967_297));
    let contents = fs::read_to_string(&config).unwrap();
    for invalid in [
        String::new(),
        format!("\"{OTHER}\""),
        format!("\"{REMOTE}\",\"{REMOTE}\""),
    ] {
        fs::write(
            &config,
            contents.replace(&format!("[\"{REMOTE}\"]"), &format!("[{invalid}]")),
        )
        .unwrap();
        assert!(Pool::load(&config).is_err());
    }
}

#[tokio::test]
async fn overflow_waits_for_release_and_reuses_the_original_intent() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let config = pool_config(&dir);
    let pool = Pool::load(&config).unwrap().unwrap();
    let link = FakeLink::new();
    let first = submit(&world.authority, "capsule-overflow-v1:first").await;
    let second = submit(&world.authority, "capsule-overflow-v1:second").await;
    for effect in [&first, &first, &second] {
        assert!(matches!(
            place_create(&world.authority, &link, effect, Some(&pool))
                .await
                .unwrap(),
            PlacementProgress::PendingWorker
        ));
    }
    assert!(pool.owns(REMOTE, first.job, first.operation));
    assert_eq!(pool.assigned(second.job, second.operation), None);
    let record = config.with_extension("leases").join(REMOTE.to_string());
    let original = fs::read(&record).unwrap();
    drop(pool);
    let pool = Pool::load(&config).unwrap().unwrap();
    *link.place_on.lock().unwrap() = Some(REMOTE);
    place_create(&world.authority, &link, &first, Some(&pool))
        .await
        .unwrap();
    assert_eq!(fs::read(record).unwrap(), original);
    assert_eq!(link.placed_pins.lock().unwrap().last(), Some(&Some(REMOTE)));
    let attempt = world.state(first.job).await.attempts.remove(0);
    world.started(first.job, attempt.id).await;
    world
        .authority
        .observe_authority(
            first.job,
            Observation::Exited {
                attempt: attempt.id,
                generation: attempt.generation,
                outcome: ExitOutcome::Succeeded,
            },
        )
        .await
        .unwrap();
    assert!(
        pool.reserve_overflow(&world.authority, &second)
            .await
            .unwrap()
    );
    assert_eq!(pool.assigned(second.job, second.operation), None);
    tokio::time::timeout(Duration::from_secs(5), async {
        while pool.has_leases() {
            pool.reap(&world.authority).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(pool.released(REMOTE, first.job));
    assert!(
        pool.reserve_overflow(&world.authority, &second)
            .await
            .unwrap()
    );
    assert!(pool.owns(REMOTE, second.job, second.operation));
    assert!(
        !pool
            .reserve_overflow(&world.authority, &first)
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn overflow_provisions_only_after_steady_grant_capacity_is_exhausted() {
    let dir = tempfile::tempdir().unwrap();
    let state =
        crate::paths::StateDir::resolve(Some(dir.path().as_os_str()), std::path::Path::new("/"))
            .unwrap();
    let authority = Authority::start_traced(
        &state,
        OWN,
        crate::otel::Tracer::off(),
        Some(Arc::new(crate::authority_config::RunnerLimits::slots_only(
            HashMap::from([(OWN, NonZeroU16::MIN)]),
        ))),
    )
    .unwrap();
    let pool = Pool::load(&pool_config(&dir)).unwrap().unwrap();
    let link = FakeLink::new();
    *link.place_on.lock().unwrap() = Some(OWN);
    let first = submit(&authority, "capsule-overflow-v1:first").await;
    let second = submit(&authority, "capsule-overflow-v1:second").await;
    assert!(matches!(
        place_create(&authority, &link, &first, Some(&pool))
            .await
            .unwrap(),
        PlacementProgress::Settled
    ));
    assert!(!pool.has_leases());
    assert!(matches!(
        place_create(&authority, &link, &second, Some(&pool))
            .await
            .unwrap(),
        PlacementProgress::PendingWorker
    ));
    assert!(pool.owns(REMOTE, second.job, second.operation));
    assert!(
        authority
            .job(second.job)
            .await
            .unwrap()
            .unwrap()
            .attempts
            .is_empty()
    );
}

#[tokio::test]
async fn overflow_concurrent_requests_do_not_overbook_or_restart_cancelled_work() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let config = pool_config(&dir);
    let extra = NodeId::from_bytes([31; 32]);
    let spare = NodeId::from_bytes([32; 32]);
    let contents = fs::read_to_string(&config)
        .unwrap()
        .replace(
            "[overflow]",
            &format!("\"{extra}\" = \"{spare}\"\n[overflow]"),
        )
        .replace(
            &format!("[\"{REMOTE}\"]"),
            &format!("[\"{REMOTE}\", \"{extra}\"]"),
        );
    fs::write(&config, contents).unwrap();
    let pool = Pool::load(&config).unwrap().unwrap();
    let owner = &world.authority;
    let cancelled = submit(owner, "capsule-overflow-v1:cancel").await;
    world
        .submit(
            cancelled.job,
            "cancel",
            Command::CancelJob {
                reason: "stop".into(),
            },
        )
        .await
        .unwrap();
    pool.reserve_overflow(owner, &cancelled).await.unwrap();
    assert!(!pool.has_leases());
    let a = submit(owner, "capsule-overflow-v1:a").await;
    let b = submit(owner, "capsule-overflow-v1:b").await;
    let c = submit(owner, "capsule-overflow-v1:c").await;
    let (one, replay, two, three) = tokio::join!(
        pool.reserve_overflow(owner, &a),
        pool.reserve_overflow(owner, &a),
        pool.reserve_overflow(owner, &b),
        pool.reserve_overflow(owner, &c),
    );
    for result in [one, replay, two, three] {
        assert!(result.unwrap());
    }
    let assigned: Vec<_> = [&a, &b, &c]
        .into_iter()
        .filter_map(|effect| pool.assigned(effect.job, effect.operation))
        .collect();
    assert_eq!(assigned.len(), 2);
    assert!(assigned.contains(&REMOTE));
    assert!(assigned.contains(&extra));
    assert_eq!(
        fs::read_dir(config.with_extension("leases"))
            .unwrap()
            .count(),
        2
    );
}

#[tokio::test]
async fn overflow_never_actuates_a_cordoned_route() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let config = pool_config(&dir);
    let pool = Pool::load(&config).unwrap().unwrap();
    let effect = submit(&world.authority, "capsule-overflow-v1:cordon").await;
    world
        .authority
        .write_journal(false, |journal| {
            Ok(journal.set_runner_draining(REMOTE, true)?)
        })
        .await
        .unwrap();
    pool.reserve_overflow(&world.authority, &effect)
        .await
        .unwrap();
    assert!(!pool.has_leases());
    assert_eq!(
        fs::read_dir(config.with_extension("leases"))
            .unwrap()
            .count(),
        0
    );
    world
        .authority
        .write_journal(false, |journal| {
            Ok(journal.set_runner_draining(REMOTE, false)?)
        })
        .await
        .unwrap();
    pool.reserve_overflow(&world.authority, &effect)
        .await
        .unwrap();
    assert!(pool.owns(REMOTE, effect.job, effect.operation));
}

#[tokio::test]
async fn overflow_never_actuates_an_undersized_route() {
    let dir = tempfile::tempdir().unwrap();
    let state =
        crate::paths::StateDir::resolve(Some(dir.path().as_os_str()), std::path::Path::new("/"))
            .unwrap();
    let path = dir.path().join("authority.toml");
    fs::write(
        &path,
        format!(
            r"
[runner_resources.{REMOTE}]
cpu_millis = 500
memory_mib = 4096
disk_bytes = 4294967296
[workload_resources.default]
cpu_millis = 1000
memory_mib = 512
"
        ),
    )
    .unwrap();
    let authority = Authority::start_traced(
        &state,
        OWN,
        crate::otel::Tracer::off(),
        crate::authority_config::load_runner_limits(&path).unwrap(),
    )
    .unwrap();
    let pool = Pool::load(&pool_config(&dir)).unwrap().unwrap();
    let effect = submit(&authority, "capsule-overflow-v1:budget").await;
    assert!(
        !authority
            .runner_available_for(REMOTE, effect.job)
            .await
            .unwrap()
    );
    pool.reserve_overflow(&authority, &effect).await.unwrap();
    assert!(!pool.has_leases());
}
