//! Exercise the authority journal and a local actuator that loses its first reply.
use super::*;
use crate::durable::{Flush, record};
use crate::launch::fixture::{OTHER, REMOTE, World};
use fabric_core::harness::HarnessKind;
use fabric_core::id::SnapshotId;
use fabric_core::managed::launch::{DIRECT_CAPSULE_AUTO, DIRECT_CODEX_MODEL};
use fabric_core::managed::{JobPolicy, RestartPolicy, SourceBinding};

fn configure(dir: &tempfile::TempDir) -> PathBuf {
    let config = dir.path().join("pool.toml");
    let unapproved = NodeId::from_bytes([1; 32]);
    let spare = NodeId::from_bytes([2; 32]);
    let log = dir.path().join("calls");
    fs::write(
        &config,
        format!(
            r#"
command = ["/bin/sh", "-c", 'echo "$FABRIC_CAPSULE_DRAIN $*" >> "$0"; test "$FABRIC_CAPSULE_REQUIRE_STOP_PROOF" = 1 && exit 42; test "$FABRIC_CAPSULE_DRAIN" = 1', '{}']
ttl_ms = 120000
[routes]
"{unapproved}" = "{spare}"
"{REMOTE}" = "{OTHER}"
[overflow]
primaries = ["{unapproved}", "{REMOTE}"]
disk_bytes = 4294967296
"#,
            log.display()
        ),
    )
    .unwrap();
    config
}

async fn submit(world: &World, batch: ChunkId, index: u16) -> (PendingEffect, ManagedState) {
    let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
    policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
    let answer = world
        .authority
        .submit(Envelope {
            key: OperationKey::parse(&format!("direct-fleet-v1:{batch}:{index}")).unwrap(),
            job: None,
            expected: None,
            body: ManagedCommand::CreateJob {
                intent: fabric_core::managed::Intent {
                    goal: "build".into(),
                    harness: HarnessKind::Codex,
                    acceptance: vec![
                        format!("{DIRECT_CODEX_MODEL}gpt-5"),
                        format!("{DIRECT_CAPSULE_AUTO}{REMOTE}:1"),
                    ],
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
    let state = world.state(created.job).await;
    assert_eq!(state.automatic_placement().unwrap().batch, batch);
    (
        PendingEffect {
            job: created.job,
            operation: created.operation,
            kind: CommandKind::CreateJob,
            create_pin: None,
        },
        state,
    )
}

async fn wait(pool: &Pool) {
    tokio::time::timeout(Duration::from_secs(5), pool.wait_for_exit())
        .await
        .unwrap();
}

#[tokio::test]
async fn one_start_across_retry_restart_cleanup_and_replacement() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let config = configure(&dir);
    let batch = ChunkId::of(b"plan");
    let (effect, first) = submit(&world, batch, 0).await;
    let (other, second) = submit(&world, batch, 1).await;
    let pool = Pool::load(&config).unwrap().unwrap();
    assert!(!pool.batch_spent(&first));
    assert!(
        pool.reserve_overflow(&world.authority, &effect, &first)
            .await
            .unwrap()
    );
    assert_eq!(pool.assigned(effect.job, effect.operation), Some(REMOTE));
    assert!(pool.batch_spent(&second));
    assert!(
        !pool
            .reserve_overflow(&world.authority, &other, &second)
            .await
            .unwrap()
    );
    let original = fs::read(pool.start_receipt(batch)).unwrap();
    wait(&pool).await;
    {
        let mut leases = lock(&pool.leases);
        let lease = leases.get_mut(&REMOTE).unwrap();
        pool.advance(REMOTE, lease, LeaseAction::Maintain);
        lease.retry_at = Instant::now();
        pool.advance(REMOTE, lease, LeaseAction::Maintain);
        assert!(lease.child.is_none());
    }
    assert!(!pool.ensure_for(REMOTE, &first, effect.operation));
    drop(pool);

    let pool = Pool::load(&config).unwrap().unwrap();
    assert!(pool.batch_spent(&first));
    assert_eq!(pool.assigned(effect.job, effect.operation), None);
    assert!(
        !pool
            .reserve_overflow(&world.authority, &effect, &first)
            .await
            .unwrap()
    );
    pool.reap(&world.authority).await;
    wait(&pool).await;
    pool.reap(&world.authority).await;
    assert!(pool.released(REMOTE, effect.job));
    assert!(!pool.ensure_for(OTHER, &first, OperationId::from_bytes([9; 16])));
    assert!(
        !pool
            .reserve_overflow(&world.authority, &other, &second)
            .await
            .unwrap()
    );
    assert_eq!(fs::read(pool.start_receipt(batch)).unwrap(), original);
    let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
    let lines: Vec<_> = calls.lines().collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(
        lines[0].strip_prefix("0 ").unwrap(),
        lines[1].strip_prefix("1 ").unwrap()
    );
}

#[tokio::test]
async fn pre_expiry_checkpoint_requires_the_exact_automatic_grant() {
    let world = World::new();
    let batch = ChunkId::of(b"checkpoint");
    let (effect, _) = submit(&world, batch, 0).await;
    let attempt = world.granted(effect.job, REMOTE).await;
    world.started(effect.job, attempt).await;
    let state = world.state(effect.job).await;
    let intent = Intent {
        job: effect.job,
        operation: effect.operation,
        batch: Some(batch),
        requested_at_ms: crate::clock::now_ms() - 70_000,
        ttl_ms: 120_000,
        closed: false,
    };
    Intent {
        batch: Some(ChunkId::of(b"other")),
        ..intent
    }
    .request_checkpoint(&world.authority, REMOTE, &state)
    .await;
    intent
        .request_checkpoint(&world.authority, OTHER, &state)
        .await;
    assert_eq!(world.state(effect.job).await.operations, state.operations);
    intent
        .request_checkpoint(&world.authority, REMOTE, &state)
        .await;
    let after = world.state(effect.job).await;
    assert_eq!(after.operations.len(), state.operations.len() + 1);
    assert_eq!(
        after.operations.last().unwrap().kind,
        CommandKind::Checkpoint
    );
}

#[tokio::test]
async fn expired_abandoned_grant_drains_once_and_needs_proof_to_fence() {
    for verified in [true, false] {
        let world = World::new();
        let dir = tempfile::tempdir().unwrap();
        let config = configure(&dir);
        let batch = ChunkId::of(b"abandoned");
        let (effect, _) = submit(&world, batch, 0).await;
        let attempt = world.granted(effect.job, REMOTE).await;
        world.started(effect.job, attempt).await;
        let now = crate::clock::mono_ms();
        world.authority.tick(now + 30_000).await.unwrap();
        world.authority.tick(now + 60_000).await.unwrap();
        let state = world.state(effect.job).await;
        assert_eq!(
            state.attempt(attempt).unwrap().status,
            AttemptStatus::Unknown
        );
        assert!(state.acknowledged().is_empty());

        let pool = Pool::load(&config).unwrap().unwrap();
        let intent = Intent {
            job: effect.job,
            operation: effect.operation,
            batch: Some(batch),
            requested_at_ms: crate::clock::now_ms() - pool.ttl_ms,
            ttl_ms: pool.ttl_ms,
            closed: false,
        };
        pool.spend_start(batch, REMOTE, intent).unwrap();
        pool.persist(REMOTE, intent).unwrap();
        drop(pool);
        let mut pool = Pool::load(&config).unwrap().unwrap();
        pool.verified_provider_stop = verified;
        pool.reap(&world.authority).await;
        assert!(lock(&pool.leases)[&REMOTE].child.is_some());
        wait(&pool).await;
        pool.reap(&world.authority).await;
        pool.reap(&world.authority).await;
        assert_eq!(pool.released(REMOTE, effect.job), verified);
        assert_eq!(pool.has_leases(), !verified);
        assert!(pool.batch_spent(&state));
        let stopped = world
            .authority
            .read_journal(move |journal| Ok(journal.unwrap().runner_stop_confirmed(attempt)?))
            .await
            .unwrap();
        assert_eq!(stopped, verified);
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert_eq!(
            calls,
            format!(
                "1 {REMOTE} {} {} {} {}\n",
                intent.job, intent.operation, intent.requested_at_ms, intent.ttl_ms
            )
        );
    }
}

#[tokio::test]
async fn stale_pool_cannot_overwrite_another_admission() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let config = configure(&dir);
    let batch = ChunkId::of(b"racing admissions");
    let (first, a) = submit(&world, batch, 0).await;
    let (second, b) = submit(&world, batch, 1).await;
    let left = Pool::load(&config).unwrap().unwrap();
    let right = Pool::load(&config).unwrap().unwrap();
    let (accepted_a, accepted_b) = tokio::join!(
        left.reserve_overflow(&world.authority, &first, &a),
        right.reserve_overflow(&world.authority, &second, &b),
    );
    assert_ne!(accepted_a.unwrap(), accepted_b.unwrap());
    let (winner, stale) = if left.has_leases() {
        (&left, &right)
    } else {
        (&right, &left)
    };
    wait(winner).await;
    let intent = lock(&winner.leases)[&REMOTE].intent;
    assert_eq!(
        stale.spend_start(batch, REMOTE, intent).unwrap_err().kind(),
        io::ErrorKind::AlreadyExists
    );
    assert!(!stale.has_leases());
    assert_eq!(
        fs::read_to_string(dir.path().join("calls"))
            .unwrap()
            .lines()
            .count(),
        1
    );
}

#[tokio::test]
async fn failed_intent_write_and_partial_receipts_never_restore_a_start() {
    let world = World::new();
    let dir = tempfile::tempdir().unwrap();
    let config = configure(&dir);
    let pool = Pool::load(&config).unwrap().unwrap();
    let batch = ChunkId::of(b"first");
    let (effect, first) = submit(&world, batch, 0).await;
    // Simulate a failure between the reservation and publication of the intent.
    fs::create_dir(pool.directory.join(REMOTE.to_string())).unwrap();
    let (result, log) = record::flushes(|| {
        pool.start_lease(
            &mut lock(&pool.leases),
            REMOTE,
            effect.job,
            effect.operation,
            Some(batch),
        )
    });
    assert!(result.is_err());
    assert_eq!(
        log[0],
        (Flush::Full, record::real(&pool.start_receipt(batch)))
    );
    assert_eq!(log[1], (Flush::Full, record::real(&pool.directory)));
    assert!(pool.batch_spent(&first));
    assert!(
        !pool
            .reserve_overflow(&world.authority, &effect, &first)
            .await
            .unwrap()
    );

    let other_batch = ChunkId::of(b"second");
    let (other, second) = submit(&world, other_batch, 0).await;
    assert!(!pool.batch_spent(&second));
    fs::write(pool.start_receipt(other_batch), b"").unwrap();
    assert!(pool.batch_spent(&second));
    assert!(
        !pool
            .reserve_overflow(&world.authority, &other, &second)
            .await
            .unwrap()
    );
    assert!(!pool.has_leases());
    assert!(!dir.path().join("calls").exists());
}
