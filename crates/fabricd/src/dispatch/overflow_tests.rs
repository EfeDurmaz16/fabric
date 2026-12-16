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
        self.reserve_overflow(authority, effect, &state).await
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
    submit_with_acceptance(authority, key, pin, Vec::new()).await
}

async fn submit_with_acceptance(
    authority: &Authority,
    key: &str,
    pin: Option<NodeId>,
    acceptance: Vec<String>,
) -> PendingEffect {
    let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
    policy.placement.pin = pin;
    policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
    submit_intent(authority, key, policy, acceptance).await
}

async fn submit_intent(
    authority: &Authority,
    key: &str,
    policy: JobPolicy,
    acceptance: Vec<String>,
) -> PendingEffect {
    let pin = policy.placement.pin;
    let answer = authority
        .submit(Envelope {
            key: OperationKey::parse(key).unwrap(),
            job: None,
            expected: None,
            body: Command::CreateJob {
                intent: Intent {
                    goal: "build".into(),
                    harness: HarnessKind::Codex,
                    acceptance,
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
            place_create(
                &world.authority,
                &link,
                effect,
                Some(&pool),
                &mut OverflowWait::default(),
                &mut batch::Slots::default(),
            )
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
    place_create(
        &world.authority,
        &link,
        &first,
        Some(&pool),
        &mut OverflowWait::default(),
        &mut batch::Slots::default(),
    )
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

fn single_slot(dir: &tempfile::TempDir) -> Authority {
    let state =
        crate::paths::StateDir::resolve(Some(dir.path().as_os_str()), std::path::Path::new("/"))
            .unwrap();
    Authority::start_traced(
        &state,
        OWN,
        crate::otel::Tracer::off(),
        Some(Arc::new(crate::authority_config::RunnerLimits::slots_only(
            HashMap::from([(OWN, NonZeroU16::MIN)]),
        ))),
    )
    .unwrap()
}

#[tokio::test]
async fn overflow_provisions_only_after_steady_grant_capacity_is_exhausted() {
    let dir = tempfile::tempdir().unwrap();
    let authority = single_slot(&dir);
    let pool = Pool::load(&pool_config(&dir)).unwrap().unwrap();
    let link = FakeLink::new();
    *link.place_on.lock().unwrap() = Some(OWN);
    let first = submit(&authority, "capsule-overflow-v1:first").await;
    let second = submit(&authority, "capsule-overflow-v1:second").await;
    assert!(matches!(
        place_create(
            &authority,
            &link,
            &first,
            Some(&pool),
            &mut OverflowWait::default(),
            &mut batch::Slots::default(),
        )
        .await
        .unwrap(),
        PlacementProgress::Granted(node, _) if node == OWN
    ));
    assert!(!pool.has_leases());
    assert!(matches!(
        place_create(
            &authority,
            &link,
            &second,
            Some(&pool),
            &mut OverflowWait::default(),
            &mut batch::Slots::default(),
        )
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

#[test]
fn overflow_policy_requires_bounded_capacity_and_valid_hysteresis() {
    let dir = tempfile::tempdir().unwrap();
    let config = pool_config(&dir);
    let original = fs::read_to_string(&config).unwrap();
    for invalid in [
        "max_active_routes = 0",
        "max_active_routes = 2",
        "steady_wait_ms = 60001",
        "burst_at = 2",
        "steady_wait_ms = 500\nburst_at = 1",
    ] {
        fs::write(&config, format!("{original}{invalid}\n")).unwrap();
        assert!(Pool::load(&config).is_err(), "{invalid}");
    }
}

fn capped_pool(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let config = pool_config(dir);
    let extra = NodeId::from_bytes([31; 32]);
    let spare = NodeId::from_bytes([32; 32]);
    let contents = fs::read_to_string(&config)
        .unwrap()
        .replace(
            "[overflow]",
            &format!("\"{extra}\" = \"{spare}\"\n[overflow]\nsteady_wait_ms = 60000\nburst_at = 2\nmax_active_routes = 1"),
        )
        .replace(
            &format!("[\"{REMOTE}\"]"),
            &format!("[\"{REMOTE}\", \"{extra}\"]"),
        );
    fs::write(&config, contents).unwrap();
    config
}

#[tokio::test]
async fn direct_fleet_leases_the_named_worker_and_keeps_model_and_final_output() {
    use fabric_core::managed::launch::DIRECT_CODEX_MODEL;

    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::load(&pool_config(&dir)).unwrap().unwrap();
    let key = format!("direct-fleet-v1:{}:1", ChunkId::of(b"preview"));
    let model = format!("{DIRECT_CODEX_MODEL}provider/model");
    let effect =
        submit_with_acceptance(&world.authority, &key, Some(REMOTE), vec![model.clone()]).await;
    let link = FakeLink::new();
    *link.place_on.lock().unwrap() = Some(REMOTE);
    let mut seen = Seen::default();
    for _ in 0..2 {
        pass_with_pool(&world.authority, &link, &mut seen, Some(&pool)).await;
    }
    assert!(pool.owns(REMOTE, effect.job, effect.operation));
    let launches = link.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].0, REMOTE);
    let criteria = &launches[0].1.intent.acceptance;
    assert!(criteria.contains(&model));
    assert!(
        criteria
            .iter()
            .any(|c| c == crate::launch::OUTPUT_CRITERION)
    );
}

#[tokio::test]
async fn direct_fleet_requires_the_configured_pin_and_never_requests_overflow() {
    use fabric_core::managed::{SecretName, SecretRef, SecretScope};

    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::load(&pool_config(&dir)).unwrap().unwrap();
    let key = format!("direct-fleet-v1:{}:1", ChunkId::of(b"preview"));
    let effect = submit(&world.authority, &key).await;
    let mut state = world.state(effect.job).await;
    assert!(check_pending_route(&state, Some(&pool)).is_err());
    assert!(!overflow_job(&state));
    assert!(!capsule_branch(&state));
    state.job.policy.placement.pin = Some(OTHER);
    assert!(check_pending_route(&state, Some(&pool)).is_err());
    state.job.policy.placement.pin = Some(REMOTE);
    assert!(check_pending_route(&state, None).is_err());
    assert!(check_pending_route(&state, Some(&pool)).is_ok());
    state.job.policy.recovery = RecoveryPolicy::Block;
    assert!(check_pending_route(&state, None).is_ok());
    assert!(!capsule_branch(&state));
    state.job.policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
    for bad in [format!("facade:actor:{key}"), format!("{key}:0")] {
        state.operations[0].key = OperationKey::parse(&bad).unwrap();
        assert!(!capsule_branch(&state));
    }
    state.operations[0].key = OperationKey::parse(&key).unwrap();
    let refused = |s: &ManagedState| {
        assert!(check_pending_route(s, Some(&pool)).is_err());
        assert!(!capsule_branch(s));
    };
    state.job.intent.harness = HarnessKind::ClaudeCode;
    refused(&state);
    state.job.intent.harness = HarnessKind::Codex;
    state.job.policy.secrets.push(SecretRef {
        name: SecretName::parse("EXAMPLE").unwrap(),
        scope: SecretScope::node_any(),
    });
    refused(&state);
    state.job.policy.secrets.clear();
    state
        .job
        .policy
        .export_allowlist
        .push(fabric_core::path::RelPath::parse("example").unwrap());
    refused(&state);
    state.job.policy.export_allowlist.clear();
    state.job.source = SourceBinding::Empty;
    refused(&state);
    assert!(!pool.has_leases());
}

#[tokio::test]
async fn fleet_overflow_rechecks_the_owner_key_route_and_snapshot() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::load(&pool_config(&dir)).unwrap().unwrap();
    let key = format!("managed-fleet-v1:{}:0", ChunkId::of(b"fleet"));
    let effect = submit(&world.authority, &key).await;
    let mut state = world.state(effect.job).await;
    assert!(check_pending_route(&state, None).is_err());
    assert!(check_pending_route(&state, Some(&pool)).is_ok());
    assert!(overflow_job(&state));
    for bad in [format!("facade:agent:{key}"), format!("{key}0")] {
        state.operations[0].key = OperationKey::parse(&bad).unwrap();
        assert!(!overflow_job(&state));
    }
    state.operations[0].key = OperationKey::parse(&key).unwrap();
    state.job.policy.placement.disk_bytes = 4_294_967_297;
    assert!(check_pending_route(&state, Some(&pool)).is_err());
    state.job.policy.placement.disk_bytes = 1;
    state.job.source = SourceBinding::Empty;
    assert!(check_pending_route(&state, Some(&pool)).is_err());
    assert!(!overflow_job(&state));
}

#[tokio::test]
async fn overflow_short_spike_can_finish_waiting_on_a_steady_runner() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::load(&capped_pool(&dir)).unwrap().unwrap();
    let link = FakeLink::new();
    let mut seen = Seen::default();
    let effect = submit(&world.authority, "capsule-overflow-v1:spike").await;
    pass_with_pool(&world.authority, &link, &mut seen, Some(&pool)).await;
    let wake = next_wake(&mut seen, false).unwrap();
    assert!(wake > Instant::now() && !pool.has_leases());
    pass_with_pool(&world.authority, &link, &mut seen, Some(&pool)).await;
    assert_eq!(next_wake(&mut seen, false), Some(wake));
    *link.place_on.lock().unwrap() = Some(OWN);
    pass_with_pool(&world.authority, &link, &mut seen, Some(&pool)).await;
    assert!(!pool.has_leases());
    assert_eq!(world.state(effect.job).await.attempts.len(), 1);
    assert!(seen.overflow_wait.wake.is_none());
}

#[tokio::test]
async fn overflow_burst_bypasses_grace_and_one_pending_lease_survives_restart() {
    let world = World::new();
    let owner = &world.authority;
    let dir = tempfile::tempdir().unwrap();
    let config = capped_pool(&dir);
    let pool = Pool::load(&config).unwrap().unwrap();
    let link = FakeLink::new();
    let mut seen = Seen::default();
    let key = format!("managed-fleet-v1:{}:0", ChunkId::of(b"fleet"));
    let a = submit(owner, &key).await;
    let b = submit(owner, "capsule-overflow-v1:burst").await;
    pass_with_pool(owner, &link, &mut seen, Some(&pool)).await;
    assert!(next_wake(&mut seen, false).unwrap() <= Instant::now());
    pass_with_pool(owner, &link, &mut seen, Some(&pool)).await;
    let assigned = |pool: &Pool| {
        [
            pool.assigned(a.job, a.operation),
            pool.assigned(b.job, b.operation),
        ]
    };
    let before = assigned(&pool);
    assert_eq!(before.iter().flatten().count(), 1);
    drop(pool);
    let pool = Pool::load(&config).unwrap().unwrap();
    let (first, second) = tokio::join!(
        pool.reserve_test_job(owner, &a),
        pool.reserve_test_job(owner, &b)
    );
    assert!(first.unwrap() && second.unwrap());
    assert_eq!(assigned(&pool), before);
}

#[tokio::test]
async fn overflow_expired_grace_starts_once_even_when_creates_race() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::load(&capped_pool(&dir)).unwrap().unwrap();
    let link = FakeLink::new();
    let mut seen = Seen::default();
    let owner = &world.authority;
    let a = submit(owner, "capsule-overflow-v1:waiting").await;
    pass_with_pool(owner, &link, &mut seen, Some(&pool)).await;
    assert!(!pool.has_leases());
    seen.overflow_wait
        .deadlines
        .insert((a.job, a.operation), Instant::now());
    let b = submit(owner, "capsule-overflow-v1:other").await;
    let ((), other) = tokio::join!(
        pass_with_pool(owner, &link, &mut seen, Some(&pool)),
        pool.reserve_test_job(owner, &b),
    );
    assert!(other.unwrap());
    assert_ne!(
        pool.assigned(a.job, a.operation).is_some(),
        pool.assigned(b.job, b.operation).is_some()
    );
}

#[tokio::test]
async fn routing_blocks_unpriced_starts_then_selects_the_only_priced_overflow() {
    use fabric_core::managed::place::{Routing, RunnerRoute};

    let world = World::new();
    let mut owner = world.authority.clone();
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::load(&capped_pool(&dir)).unwrap().unwrap();
    let effect = submit(&owner, "capsule-overflow-v1:pricing").await;
    let mut policy = Routing {
        strict_price: true,
        runners: std::collections::BTreeMap::new(),
    };
    owner.routing = Some(Arc::new(policy));
    assert!(!pool.reserve_test_job(&owner, &effect).await.unwrap());
    assert!(!pool.has_leases());
    let priced = NodeId::from_bytes([31; 32]);
    policy = Arc::try_unwrap(owner.routing.take().unwrap()).unwrap();
    policy.runners.insert(
        priced,
        RunnerRoute {
            estimated_cost_microusd: Some(800),
            ..RunnerRoute::default()
        },
    );
    owner.routing = Some(Arc::new(policy));
    assert!(pool.reserve_test_job(&owner, &effect).await.unwrap());
    assert_eq!(pool.assigned(effect.job, effect.operation), Some(priced));
}

async fn planned(authority: &Authority, index: usize, eligible: bool) -> PendingEffect {
    let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
    let mut acceptance = vec![format!("{DIRECT_CODEX_MODEL}provider/model")];
    if eligible {
        policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
        acceptance.push(format!("{DIRECT_CAPSULE_AUTO}{REMOTE}:1"));
    }
    let key = format!("direct-fleet-v1:{}:{index}", ChunkId::of(b"mixed"));
    submit_intent(authority, &key, policy, acceptance).await
}

#[tokio::test]
async fn automatic_placement_uses_the_approved_primary_in_either_goal_order() {
    for eligible_first in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let owner = single_slot(&dir);
        let pool = Pool::load(&capped_pool(&dir)).unwrap().unwrap();
        let first = planned(&owner, 0, eligible_first).await;
        let second = planned(&owner, 1, !eligible_first).await;
        let (public, private) = if eligible_first {
            (first, second)
        } else {
            (second, first)
        };
        let link = FakeLink::new();
        *link.place_on.lock().unwrap() = Some(OWN);
        let mut seen = Seen::default();
        pass_with_pool(&owner, &link, &mut seen, Some(&pool)).await;
        assert!(!pool.has_leases());
        assert_eq!(link.launches().len(), 1);
        assert_eq!(link.launches()[0].1.token.job, private.job);
        let waiting = (public.job, public.operation);
        assert!(seen.overflow_wait.deadlines[&waiting] > Instant::now());
        seen.overflow_wait.deadlines.insert(waiting, Instant::now());
        pass_with_pool(&owner, &link, &mut seen, Some(&pool)).await;
        assert!(pool.owns(REMOTE, public.job, public.operation));
        assert_eq!(pool.assigned(private.job, private.operation), None);
        *link.place_on.lock().unwrap() = Some(REMOTE);
        seen.probe_again.clear();
        pass_with_pool(&owner, &link, &mut seen, Some(&pool)).await;
        let launches = link.launches();
        assert_eq!(launches.len(), 2);
        assert_eq!(
            (launches[1].0, launches[1].1.token.job),
            (REMOTE, public.job)
        );
        for (_, launch) in launches {
            assert_eq!(
                launch.intent.acceptance[0],
                format!("{DIRECT_CODEX_MODEL}provider/model")
            );
            assert!(
                launch
                    .intent
                    .acceptance
                    .iter()
                    .any(|s| s == crate::launch::OUTPUT_CRITERION)
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn automatic_placement_ten_job_burst_spends_once_across_competition_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let owner = single_slot(&dir);
    let config = capped_pool(&dir);
    let calls = dir.path().join("calls");
    // The actuator records each request, loses the start reply and accepts drains.
    let contents = fs::read_to_string(&config).unwrap().replace(
        r#""cat >/dev/null", "pool-test""#,
        &format!(
            r#"'echo "$FABRIC_CAPSULE_DRAIN $*" >> "$0"; test "$FABRIC_CAPSULE_DRAIN" = 1', '{}'"#,
            calls.display()
        ),
    );
    fs::write(&config, contents).unwrap();
    let pool = Arc::new(Pool::load(&config).unwrap().unwrap());
    let mut jobs = Vec::new();
    for index in 0..10 {
        jobs.push(planned(&owner, index, true).await);
    }

    // Even the eligible jobs must try the steady slot before spending.
    let link = FakeLink::new();
    *link.place_on.lock().unwrap() = Some(OWN);
    let mut seen = Seen::default();
    pass_with_pool(&owner, &link, &mut seen, Some(&pool)).await;
    let launches = link.launches();
    assert_eq!(launches.len(), 1);
    assert_eq!(launches[0].0, OWN);
    assert!(!pool.has_leases());
    assert!(next_wake(&mut seen, false).unwrap() <= Instant::now());
    let waiting = owner.pending().await.unwrap();
    assert_eq!(waiting.len(), 9);
    assert!(waiting.iter().all(|e| e.job != launches[0].1.token.job));

    // Race the nine denied creates at admission instead of dispatching in order.
    let barrier = Arc::new(tokio::sync::Barrier::new(waiting.len()));
    let mut race = tokio::task::JoinSet::new();
    for effect in waiting {
        let (owner, pool, barrier) = (owner.clone(), pool.clone(), barrier.clone());
        race.spawn(async move {
            barrier.wait().await;
            pool.reserve_test_job(&owner, &effect).await.unwrap()
        });
    }
    let admitted = race.join_all().await;
    assert_eq!(admitted.iter().filter(|&&ok| ok).count(), 1);
    let assigned: Vec<_> = jobs
        .iter()
        .filter_map(|e| pool.assigned(e.job, e.operation).map(|node| (node, e)))
        .collect();
    let [(node, winner)] = assigned.as_slice() else {
        panic!("expected one assignment, got {assigned:?}");
    };
    assert_eq!(*node, REMOTE);
    tokio::time::timeout(Duration::from_secs(5), pool.wait_for_exit())
        .await
        .unwrap();
    drop(pool);

    // Reload, drain and free the route so capacity cannot mask a second spend.
    let pool = Pool::load(&config).unwrap().unwrap();
    pool.reap(&owner).await;
    tokio::time::timeout(Duration::from_secs(5), pool.wait_for_exit())
        .await
        .unwrap();
    pool.reap(&owner).await;
    assert!(pool.released(REMOTE, winner.job));
    assert!(!pool.has_leases());
    for (index, effect) in jobs.iter().enumerate() {
        assert_eq!(planned(&owner, index, true).await, *effect);
        assert!(!pool.reserve_test_job(&owner, effect).await.unwrap());
    }
    assert!(!pool.has_leases());
    let log = fs::read_to_string(calls).unwrap();
    let lines: Vec<_> = log.lines().collect();
    assert_eq!(lines.len(), 2);
    assert!(lines[0].starts_with(&format!("0 {REMOTE} {} {} ", winner.job, winner.operation)));
    assert_eq!(lines[0].strip_prefix("0 "), lines[1].strip_prefix("1 "));
}

#[tokio::test]
async fn automatic_placement_does_not_spend_if_a_steady_slot_opens_during_grace() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::load(&capped_pool(&dir)).unwrap().unwrap();
    let effect = planned(&world.authority, 0, true).await;
    let link = FakeLink::new();
    let mut seen = Seen::default();
    pass_with_pool(&world.authority, &link, &mut seen, Some(&pool)).await;
    assert!(seen.overflow_wait.wake.is_some());
    *link.place_on.lock().unwrap() = Some(OWN);
    pass_with_pool(&world.authority, &link, &mut seen, Some(&pool)).await;
    assert_eq!(link.launches()[0].0, OWN);
    assert!(!pool.has_leases());
    assert!(!pool.batch_spent(&world.state(effect.job).await));
}

#[tokio::test]
async fn automatic_placement_rechecks_the_owner_model_and_exact_primary() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::load(&pool_config(&dir)).unwrap().unwrap();
    let effect = planned(&world.authority, 0, true).await;
    let state = world.state(effect.job).await;
    assert!(check_pending_route(&state, Some(&pool)).is_ok());
    assert!(check_pending_route(&state, None).is_err());
    let model = &state.job.intent.acceptance[0];
    let marker = &state.job.intent.acceptance[1];
    for criteria in [
        vec![marker.clone()],
        vec![model.clone(), format!("{DIRECT_CAPSULE_AUTO}{OTHER}:1")],
        vec![model.clone(), format!("{DIRECT_CAPSULE_AUTO}{REMOTE}:2")],
        vec![format!("{DIRECT_CODEX_MODEL}--bad"), marker.clone()],
        vec![model.clone(), model.clone(), marker.clone()],
    ] {
        let mut bad = state.clone();
        bad.job.intent.acceptance = criteria;
        assert!(check_pending_route(&bad, Some(&pool)).is_err());
    }
    let mut bad = state.clone();
    bad.job.policy.placement.pin = Some(REMOTE);
    assert!(check_pending_route(&bad, Some(&pool)).is_err());
    bad.job.policy.placement.pin = None;
    bad.job.policy.placement.disk_bytes = u64::MAX;
    assert!(check_pending_route(&bad, Some(&pool)).is_err());
    let mut bad = state.clone();
    bad.operations[0].key =
        OperationKey::parse(&format!("facade:user:{}", state.operations[0].key)).unwrap();
    assert!(check_pending_route(&bad, Some(&pool)).is_err());
    assert!(!pool.has_leases());
}

#[tokio::test]
async fn automatic_recovery_waits_for_release_then_uses_only_steady_capacity() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let pool = Pool::load(&pool_config(&dir)).unwrap().unwrap();
    let effect = planned(&world.authority, 0, true).await;
    assert!(
        pool.reserve_test_job(&world.authority, &effect)
            .await
            .unwrap()
    );
    let (recover, checkpoint) = super::tests::recover_from_remote(&world, effect.job).await;
    let state = world.state(effect.job).await;
    let first = token_of(&state, state.attempts[0].id).unwrap();
    assert!(pool.batch_spent(&state));
    assert_eq!(
        capsule_replacement(&pool, &state, state.job.primary, REMOTE),
        None
    );
    let link = FakeLink::new();
    *link.place_on.lock().unwrap() = Some(OWN);
    pass_with_pool(&world.authority, &link, &mut Seen::default(), Some(&pool)).await;
    assert!(link.placed_pins.lock().unwrap().is_empty());
    assert!(link.launches().is_empty());
    assert_eq!(decisions(&world.authority, effect.job).await.len(), 1);
    tokio::time::timeout(Duration::from_secs(5), async {
        while pool.has_leases() {
            pool.reap(&world.authority).await;
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert!(pool.released(REMOTE, effect.job));
    pass_with_pool(&world.authority, &link, &mut Seen::default(), Some(&pool)).await;
    let history = decisions(&world.authority, effect.job).await;
    assert_eq!(history.len(), 2);
    assert_eq!(history[1].kind, PlacementKind::Failover);
    assert_eq!(history[1].chosen, Some(OWN));
    let state = world.state(effect.job).await;
    assert_eq!(state.attempts.len(), 2);
    let next = &state.attempts[1];
    assert_eq!(next.granted_by, recover);
    assert_eq!(next.initial_checkpoint, Some(checkpoint));
    assert!(next.generation > first.generation);
    assert!(pool.batch_spent(&state));
    assert!(!pool.has_leases());
    let refused = world
        .authority
        .report(
            first,
            Some(REMOTE),
            Observation::Exited {
                attempt: first.attempt,
                generation: first.generation,
                outcome: ExitOutcome::Succeeded,
            },
        )
        .await
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        refused,
        fabric_core::managed::FenceVerdict::Superseded { .. }
    ));
}

fn forecast_pool(dir: &tempfile::TempDir) -> Pool {
    let pool = pool_config(dir);
    let original = fs::read_to_string(&pool).unwrap();
    for invalid in ["", ".", "/tmp/evidence", "../estimate", "data/file", "foo/"] {
        fs::write(&pool, format!("{original}forecast_file = \"{invalid}\"\n")).unwrap();
        assert!(Pool::load(&pool).is_err(), "{invalid}");
    }
    fs::write(
        &pool,
        format!("{original}forecast_file = \"forecast.json\"\n"),
    )
    .unwrap();
    Pool::load(&pool).unwrap().unwrap()
}

fn observation() -> serde_json::Value {
    serde_json::json!({
        "schema": 1, "batch_id": ChunkId::of(b"mixed").to_string(),
        "goal_index": 2, "model": "provider/model", "comparable": true,
        "observed_at_ms": crate::clock::now_ms(), "valid_for_ms": 60_000,
        "private_remaining_ms": 50_000, "trusted_slot_ms": 50_000,
        "local_ms": [14_000,15_000,14_000], "cloud_ms": [28_000,26_000,27_000],
        "estimated_cost_microusd": 500, "max_estimated_capsule_microusd": 500
    })
}

fn update(dir: &tempfile::TempDir, input: &serde_json::Value) {
    let path = dir.path().join("next.json");
    fs::write(&path, serde_json::to_vec(input).unwrap()).unwrap();
    fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
    fs::rename(path, dir.path().join("forecast.json")).unwrap();
}

#[tokio::test]
async fn forecast_waits_for_a_short_queue_then_spends_once_for_a_later_slot() {
    let dir = tempfile::tempdir().unwrap();
    let owner = single_slot(&dir);
    let pool = forecast_pool(&dir);
    let link = FakeLink::new();
    *link.place_on.lock().unwrap() = Some(OWN);
    let mut seen = Seen::default();
    let private = planned(&owner, 0, false).await;
    let public = planned(&owner, 1, true).await;
    // A quick local grant would leave the pair waiting on the private job
    // either way. No evidence and a predicted tie both keep the queue local.
    pass_with_pool(&owner, &link, &mut seen, Some(&pool)).await;
    assert_eq!(link.launches()[0].1.token.job, private.job);
    assert!(!pool.has_leases());
    assert!(next_wake(&mut seen, false).is_some());
    let mut input = observation();
    input["trusted_slot_ms"] = 5000.into();
    update(&dir, &input);
    pass_with_pool(&owner, &link, &mut seen, Some(&pool)).await;
    assert!(!pool.has_leases());
    assert!(seen.probe_again.is_empty());
    // A delayed slot pushes the pair to 65 seconds. A 50 second cloud
    // finish saves 15 seconds, so no deadline is necessary to justify it.
    update(&dir, &observation());
    pass_with_pool(&owner, &link, &mut seen, Some(&pool)).await;
    assert!(pool.owns(REMOTE, public.job, public.operation));
    let sibling = planned(&owner, 2, true).await;
    let other = owner.job(sibling.job).await.unwrap().unwrap();
    assert!(pool.batch_spent(&other));
}

#[tokio::test]
async fn forecast_never_overrides_a_stricter_price_and_rechecks_steady_slots() {
    use fabric_core::managed::place::{Routing, RunnerRoute};

    let dir = tempfile::tempdir().unwrap();
    let mut owner = single_slot(&dir);
    let pool = forecast_pool(&dir);
    let effect = planned(&owner, 1, true).await;
    update(&dir, &observation());
    let mut policy = Routing {
        strict_price: true,
        ..Routing::default()
    };
    owner.routing = Some(Arc::new(policy));
    assert!(!pool.reserve_test_job(&owner, &effect).await.unwrap());
    assert!(!pool.has_leases());
    policy = Arc::try_unwrap(owner.routing.take().unwrap()).unwrap();
    policy.runners.insert(
        REMOTE,
        RunnerRoute {
            estimated_cost_microusd: Some(501),
            ..RunnerRoute::default()
        },
    );
    owner.routing = Some(Arc::new(policy));
    let link = FakeLink::new();
    let mut seen = Seen::default();
    pass_with_pool(&owner, &link, &mut seen, Some(&pool)).await;
    assert!(!pool.has_leases());
    assert!(seen.overflow_wait.wake.is_some());
    owner.routing = None;
    *link.place_on.lock().unwrap() = Some(OWN);
    pass_with_pool(&owner, &link, &mut seen, Some(&pool)).await;
    assert_eq!(link.launches()[0].0, OWN);
    assert!(!pool.has_leases());
}

#[tokio::test]
async fn forecast_rejects_untrusted_or_mismatched_inputs_without_spending() {
    use serde_json::json;
    use std::os::unix::fs::{PermissionsExt, symlink};

    let dir = tempfile::tempdir().unwrap();
    let owner = single_slot(&dir);
    let pool = forecast_pool(&dir);
    let job = planned(&owner, 1, true).await;
    let path = dir.path().join("forecast.json");
    for (field, value) in [
        ("schema", json!(2)),
        ("goal_index", json!(1)),
        ("batch_id", json!("wrong")),
        ("model", json!("wrong")),
        ("comparable", json!(false)),
        ("extra", json!(true)),
        ("observed_at_ms", json!(0)),
        ("observed_at_ms", json!(u64::MAX)),
        ("valid_for_ms", json!(60_001)),
        ("valid_for_ms", json!(0)),
        ("local_ms", json!([10, 20])),
        ("cloud_ms", json!([10, 20, 0])),
        ("cloud_ms", json!([10, 20, 120_000])),
        ("cloud_ms", json!(vec![1; 1025])),
        ("estimated_cost_microusd", json!(501)),
        ("estimated_cost_microusd", json!(null)),
        ("max_estimated_capsule_microusd", json!(null)),
        ("min_savings_ms", json!(15_001)),
        ("min_savings_ms", json!(0)),
        ("deadline_ms", json!(null)),
        ("deadline_ms", json!(65_000)),
        ("deadline_ms", json!(49_999)),
    ] {
        let mut input = observation();
        input[field] = value;
        update(&dir, &input);
        assert!(
            pool.reserve_test_job(&owner, &job).await.unwrap(),
            "{field}"
        );
        assert!(!pool.has_leases(), "{field}");
    }
    update(&dir, &observation());
    let other = dir.path().join("other");
    fs::rename(&path, &other).unwrap();
    symlink(&other, &path).unwrap();
    assert!(pool.reserve_test_job(&owner, &job).await.unwrap());
    assert!(!pool.has_leases());
    update(&dir, &observation());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(pool.reserve_test_job(&owner, &job).await.unwrap());
    assert!(!pool.has_leases());
    let mut input = observation();
    input["min_savings_ms"] = 15_000.into();
    input["deadline_ms"] = 55_000.into();
    update(&dir, &input);
    assert!(pool.reserve_test_job(&owner, &job).await.unwrap());
    assert!(pool.owns(REMOTE, job.job, job.operation));
}
