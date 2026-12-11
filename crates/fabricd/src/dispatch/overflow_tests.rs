//! The real journal, dispatcher and stdin-driven actuator, with a scripted peer.
use super::*;
use crate::launch::fixture::{FakeLink, OTHER, OWN, REMOTE, World};
use fabric_core::harness::HarnessKind;
use fabric_core::managed::{
    Command, Envelope, Intent, JobPolicy, OperationKey, RestartPolicy, SourceBinding, StoredResult,
};
use std::fs;
use std::num::NonZeroU16;

impl Pool {
    async fn reserve_test_job(
        &self,
        authority: &Authority,
        effect: &PendingEffect,
    ) -> Result<bool, AuthorityError> {
        let state = authority.job(effect.job).await?.unwrap();
        self.reserve_overflow(authority, effect, &state.job).await
    }
}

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
    submit_with_pin(authority, key, None).await
}

async fn submit_with_pin(authority: &Authority, key: &str, pin: Option<NodeId>) -> PendingEffect {
    let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
    policy.placement.pin = pin;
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
        create_pin: pin,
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
        pool.reserve_test_job(&world.authority, &second)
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
        pool.reserve_test_job(&world.authority, &second)
            .await
            .unwrap()
    );
    assert!(pool.owns(REMOTE, second.job, second.operation));
    assert!(
        !pool
            .reserve_test_job(&world.authority, &first)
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
    pool.reserve_test_job(owner, &cancelled).await.unwrap();
    assert!(!pool.has_leases());
    let a = submit(owner, "capsule-overflow-v1:a").await;
    let b = submit(owner, "capsule-overflow-v1:b").await;
    let c = submit(owner, "capsule-overflow-v1:c").await;
    let (one, replay, two, three) = tokio::join!(
        pool.reserve_test_job(owner, &a),
        pool.reserve_test_job(owner, &a),
        pool.reserve_test_job(owner, &b),
        pool.reserve_test_job(owner, &c),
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
    pool.reserve_test_job(&world.authority, &effect)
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
    pool.reserve_test_job(&world.authority, &effect)
        .await
        .unwrap();
    assert!(pool.owns(REMOTE, effect.job, effect.operation));
}

fn budget(dir: &tempfile::TempDir, node: NodeId, cpu: u32) -> Authority {
    let state =
        crate::paths::StateDir::resolve(Some(dir.path().as_os_str()), std::path::Path::new("/"))
            .unwrap();
    let path = dir.path().join("authority.toml");
    fs::write(
        &path,
        format!(
            r"
[runner_resources.{node}]
cpu_millis = {cpu}
memory_mib = 4096
disk_bytes = 4294967296
[workload_resources.default]
cpu_millis = 1000
memory_mib = 512
"
        ),
    )
    .unwrap();
    Authority::start_traced(
        &state,
        OWN,
        crate::otel::Tracer::off(),
        crate::authority_config::load(&path).unwrap().runner_limits,
    )
    .unwrap()
}

async fn decisions(authority: &Authority, job: JobId) -> Vec<PlacementDecision> {
    authority
        .read_journal(move |j| {
            Ok(j.unwrap()
                .events(job, None, 100)?
                .into_iter()
                .filter_map(|e| match e.frame.event {
                    ManagedEvent::PlacementDecided { decision, .. } => Some(decision),
                    _ => None,
                })
                .collect())
        })
        .await
        .unwrap()
}

#[tokio::test]
async fn overflow_tries_cloud_when_the_writer_excludes_the_steady_probe() {
    let dir = tempfile::tempdir().unwrap();
    let authority = budget(&dir, REMOTE, 1000);
    let pool = Pool::load(&pool_config(&dir)).unwrap().unwrap();
    let effect = submit(&authority, "capsule-overflow-v1:budget").await;
    let link = FakeLink::new();
    *link.place_on.lock().unwrap() = Some(OWN);
    pass_with_pool(&authority, &link, &mut Seen::default(), Some(&pool)).await;
    assert!(pool.owns(REMOTE, effect.job, effect.operation));
    assert!(decisions(&authority, effect.job).await.is_empty());
    assert_eq!(authority.pending().await.unwrap().len(), 1);
    *link.place_on.lock().unwrap() = Some(REMOTE);
    pass_with_pool(&authority, &link, &mut Seen::default(), Some(&pool)).await;
    let recorded = decisions(&authority, effect.job).await;
    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].chosen, Some(REMOTE));
    assert_eq!(link.launches().len(), 1);
}

#[tokio::test]
async fn impossible_cloud_routes_park_once_with_evidence() {
    for (pin, node, reachable) in [
        (None, REMOTE, true),
        (None, OTHER, false),
        (Some(REMOTE), REMOTE, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let authority = budget(&dir, node, 500);
        let pool = Pool::load(&pool_config(&dir)).unwrap().unwrap();
        let key = if pin.is_some() {
            format!("managed-branch-v1:{}:b", ChunkId::of(b"branch"))
        } else {
            "capsule-overflow-v1:budget".into()
        };
        let effect = submit_with_pin(&authority, &key, pin).await;
        let link = FakeLink::new();
        *link.place_on.lock().unwrap() = reachable.then_some(OWN);
        let mut seen = Seen::default();
        pass_with_pool(&authority, &link, &mut seen, Some(&pool)).await;
        assert!(seen.probe_again.is_empty() && seen.failed.is_empty());
        assert!(authority.pending().await.unwrap().is_empty());
        assert!(!pool.has_leases());
        let recorded = decisions(&authority, effect.job).await;
        assert_eq!(recorded.len(), 1);
        assert!(recorded[0].chosen.is_none());
        assert!(recorded[0].candidates.iter().any(|c| c.node == REMOTE &&
            matches!(&c.verdict, Verdict::Excluded { reasons } if matches!(reasons.as_slice(), [Exclusion::RunnerResource { .. } | Exclusion::OutsideResourcePool]))));
    }
}

#[tokio::test]
async fn impossible_replacement_parks_instead_of_waiting_for_a_lease() {
    let dir = tempfile::tempdir().unwrap();
    let mut world = World::new();
    world.authority = budget(&dir, REMOTE, 1000);
    let effect = submit(&world.authority, "capsule-overflow-v1:recover").await;
    super::tests::recover_from_remote(&world, effect.job).await;
    let pool = Pool::load(&pool_config(&dir)).unwrap().unwrap();
    pass_with_pool(
        &world.authority,
        &FakeLink::new(),
        &mut Seen::default(),
        Some(&pool),
    )
    .await;
    assert!(world.authority.pending().await.unwrap().is_empty());
    assert!(!pool.has_leases());
    let recorded = decisions(&world.authority, effect.job).await;
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[1].kind, PlacementKind::Failover);
    assert_eq!(recorded[1].chosen, None);
    assert_eq!(recorded[1].candidates[0].node, OTHER);
    assert_eq!(
        recorded[1].candidates[0].verdict,
        Verdict::Excluded {
            reasons: vec![Exclusion::OutsideResourcePool]
        }
    );
}

#[tokio::test]
async fn a_refusal_under_a_load_threshold_is_probed_again_without_a_commit() {
    for adaptive in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let state = crate::paths::StateDir::resolve(
            Some(dir.path().as_os_str()),
            std::path::Path::new("/"),
        )
        .unwrap();
        let path = state.authority_config();
        let (slots, threshold) = if adaptive {
            (2, format!("[adaptive_load_milli]\n\"{REMOTE}\" = 1500\n"))
        } else {
            (1, String::new())
        };
        fs::write(
            &path,
            format!(
                "[runner_slots]\n\"{REMOTE}\" = {slots}\n[runner_resources.{REMOTE}]\ncpu_millis = 4000\nmemory_mib = 4096\ndisk_bytes = 4294967296\n[workload_resources.default]\ncpu_millis = 1000\nmemory_mib = 512\n{threshold}"
            ),
        )
        .unwrap();
        fs::set_permissions(
            &path,
            <fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o600),
        )
        .unwrap();
        let authority = Authority::start_traced(
            &state,
            OWN,
            crate::otel::Tracer::off(),
            crate::authority_config::load(&path).unwrap().runner_limits,
        )
        .unwrap();
        // The fake probe carries no load, which a threshold reads as busy.
        let link = FakeLink::new();
        *link.place_on.lock().unwrap() = Some(REMOTE);
        let running = submit(&authority, "running").await;
        let waiting = submit(&authority, "waiting").await;
        let mut seen = Seen::default();
        pass(&authority, &link, &mut seen).await;
        let attempts = |job| {
            let authority = &authority;
            async move { authority.job(job).await.unwrap().unwrap().attempts.len() }
        };
        assert_eq!(attempts(running.job).await, 1);
        assert_eq!(attempts(waiting.job).await, 0);
        // A cooler host commits nothing, so only a timer can ask again.
        assert_eq!(next_wake(&mut seen, false).is_some(), adaptive);
    }
}
