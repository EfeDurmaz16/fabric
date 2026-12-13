//! A timing hint can only veto a paid start already approved by the owner.
//! Keep prompts in the journal. Compare exact direct goals in memory only.
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use fabric_core::harness::HarnessKind;
use fabric_core::managed::launch::{AutomaticPlacement, DIRECT_CODEX_MODEL, direct_fleet_batch};
use fabric_core::managed::{SourceBinding, TaskClass};
use fabric_journal::{Journal, SuccessfulGrant};
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;

use super::{
    AttemptStatus, ChunkId, CommandKind, Intent, JobId, ManagedState, NodeId, ResourceRef,
    check_owner,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Start {
    node: NodeId,
    intent: Intent,
}

// Account for provisioning from the durable debit, excluding prior queue time.
// An exit without a matching receipt cannot tell us the cost of a cold start.
fn cloud_ms(
    path: &Path,
    job: JobId,
    batch: ChunkId,
    node: NodeId,
    row: &SuccessfulGrant,
) -> Option<u64> {
    const MAX: u64 = 4096;
    let path = path.join(format!("{batch}.start"));
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let file = File::from(rustix::fs::open(&path, flags, Mode::empty()).ok()?);
    let meta = file.metadata().ok()?;
    check_owner(&path, &meta, false).ok()?;
    if meta.nlink() != 1 || meta.len() > MAX {
        return None;
    }
    let start: Start = serde_json::from_reader(file.take(MAX + 1)).ok()?;
    let intent = start.intent;
    (start.node == node
        && intent.job == job
        && intent.batch == Some(batch)
        && !intent.closed
        && intent.operation == row.operation
        && row.requested_ms <= intent.requested_at_ms
        && intent.requested_at_ms <= row.granted_ms)
        .then_some(())?;
    row.ended_ms.checked_sub(intent.requested_at_ms)
}

fn direct(state: &ManagedState, model: &str, primary: NodeId) -> Option<ChunkId> {
    let job = &state.job;
    let op = state
        .operations
        .iter()
        .find(|op| op.kind == CommandKind::CreateJob)?;
    let entries = &job.intent.acceptance;
    let auto = state.automatic_placement();
    (state.requires_final_output(job.primary)
        && job.intent.harness == HarnessKind::Codex
        && state.task(job.primary)?.class == TaskClass::Harness
        && job.policy.placement.pin.is_none()
        && job.policy.placement.platform.is_none()
        && entries.first()? == model
        && (entries.len() == 1 || auto.is_some_and(|a| a.primary == primary)))
    .then_some(())?;
    direct_fleet_batch(op.key.as_str())
}

// Keep the slowest match per distinct batch so one highly parallel run
// cannot manufacture enough evidence. Nearest rank matches the manual gate.
#[derive(Default)]
struct Samples(HashMap<ChunkId, u64>);

impl Samples {
    fn record(&mut self, batch: ChunkId, ms: u64) {
        let current = self.0.entry(batch).or_default();
        *current = (*current).max(ms);
    }

    fn p95(self) -> Option<u64> {
        let mut values: Vec<_> = self.0.into_values().collect();
        (values.len() >= 3).then_some(())?;
        let rank = (values.len() * 95).div_ceil(100);
        Some(*values.select_nth_unstable(rank - 1).1)
    }
}

fn estimate(
    journal: &Journal,
    job: JobId,
    primary: NodeId,
    now_ms: u64,
    leases: &Path,
) -> Option<(Option<u64>, Option<u64>, u64)> {
    let local = journal.authority().ok()?;
    let request = journal.job(job).ok()??;
    let auto = request.automatic_placement()?;
    let model = request.job.intent.acceptance.first()?;
    model.strip_prefix(DIRECT_CODEX_MODEL)?;
    let slots = journal.routing_slots(vec![local]).ok()?;
    let (used, limit) = slots.get(&local)?;
    (primary == auto.primary
        && primary != local
        && *used == 1
        && limit.get() == 1
        && !journal.runner_draining(local).ok()?
        && journal.fits_empty_runner(local, &request))
    .then_some(())?;
    let blockers = journal.runner_blockers(local).ok()?;
    let [(busy, attempt, _)] = blockers.as_slice() else {
        return None;
    };
    let sibling = journal.job(*busy).ok()??;
    let rows = journal.attempt_rows(*busy).ok()?;
    let [active] = rows.as_slice() else {
        return None;
    };
    (direct(&sibling, model, primary)? == auto.batch
        && active.attempt == *attempt
        && active.task == sibling.job.primary
        && matches!(
            sibling.attempt(*attempt)?.status,
            AttemptStatus::Granted | AttemptStatus::Running
        ))
    .then_some(())?;
    let elapsed = now_ms.checked_sub(active.granted_ms)?;

    let mut private = Samples::default();
    let mut steady = Samples::default();
    let mut cloud = Samples::default();
    let matches = journal
        .recent_successes(now_ms, |intent| {
            intent.harness == HarnessKind::Codex
                && intent.acceptance.first() == Some(model)
                && (intent.goal == request.job.intent.goal
                    || intent.goal == sibling.job.intent.goal)
        })
        .ok()?;
    for grant in matches {
        let Some(batch) = direct_fleet_batch(&grant.key) else {
            continue;
        };
        let policy = &grant.policy;
        let route =
            AutomaticPlacement::from_create(&grant.key, policy, &grant.intent, &grant.source);
        if batch == auto.batch
            || policy.placement.pin.is_some()
            || policy.placement.platform.is_some()
            || !policy.secrets.is_empty()
            || !policy.export_allowlist.is_empty()
            || !matches!(grant.source, SourceBinding::Snapshot { .. })
            || (grant.intent.acceptance.len() != 1 && route.is_none_or(|a| a.primary != primary))
        {
            continue;
        }
        let target = grant.intent.goal == request.job.intent.goal
            && policy.placement == request.job.policy.placement;
        let partner = grant.intent.goal == sibling.job.intent.goal
            && policy.placement == sibling.job.policy.placement;
        let ms = grant.ended_ms.saturating_sub(grant.granted_ms);
        if ms == 0 {
            continue;
        }
        let ResourceRef::Node { node } = grant.resource;
        if node == local {
            if target {
                steady.record(batch, ms);
            }
            if partner {
                private.record(batch, ms);
            }
        } else if target
            && node == primary
            && route.is_some()
            && let Some(duration) = cloud_ms(leases, grant.job, batch, node, &grant)
        {
            cloud.record(batch, duration);
        }
    }
    // Do not assume an overrun will finish immediately.
    let remaining = private.p95().and_then(|ms| ms.checked_sub(elapsed));
    Some((remaining, steady.p95(), cloud.p95()?))
}

pub(super) fn allows(
    journal: &Journal,
    job: JobId,
    primary: NodeId,
    now_ms: u64,
    ttl_ms: u64,
    leases: &Path,
) -> bool {
    let Some((remaining, local, cloud)) = estimate(journal, job, primary, now_ms, leases) else {
        return true;
    };
    if cloud >= ttl_ms {
        tracing::info!(%job, cloud, ttl_ms, "estimated cloud duration exceeds the lease");
        return false;
    }
    let (Some(remaining), Some(local)) = (remaining, local) else {
        return true;
    };
    let local_ms = remaining.saturating_add(local);
    let cloud_ms = remaining.max(cloud);
    let allow = cloud_ms < local_ms;
    tracing::info!(%job, local_ms, cloud_ms, allow, "estimated pair finish from direct fleet history");
    allow
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::fixture::{OWN, REMOTE};
    use fabric_core::id::SnapshotId;
    use fabric_core::managed::launch::DIRECT_CAPSULE_AUTO;
    use fabric_core::managed::{
        AttemptId, CheckpointAck, Command, Envelope, ExitOutcome, Generation, GrantToken,
        JobPolicy, NewIds, Observation, OperationId, OperationKey, PlacementDecision,
        PlacementKind, RecoveryPolicy, RestartPolicy, SourceBinding, TaskId,
    };
    use std::fs;
    use std::num::NonZeroU16;
    use std::sync::Arc;

    fn submit(j: &mut Journal, n: u8, batch: ChunkId, goal: &str, automatic: bool) -> NewIds {
        let ids = NewIds {
            job: JobId::from_bytes([n; 16]),
            task: TaskId::from_bytes([n; 16]),
            attempt: AttemptId::from_bytes([n; 16]),
            operation: OperationId::from_bytes([n; 16]),
            at_ms: 1_000,
        };
        let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
        let mut acceptance = vec![format!("{DIRECT_CODEX_MODEL}provider/model")];
        if automatic {
            policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
            acceptance.push(format!("{DIRECT_CAPSULE_AUTO}{REMOTE}:1"));
        }
        let request = Envelope {
            key: OperationKey::parse(&format!("direct-fleet-v1:{batch}:{n}")).unwrap(),
            job: None,
            expected: None,
            body: Command::CreateJob {
                intent: fabric_core::managed::Intent {
                    goal: goal.into(),
                    harness: HarnessKind::Codex,
                    acceptance,
                },
                source: SourceBinding::Snapshot {
                    snapshot: SnapshotId::of(&[n]),
                },
                policy,
            },
        };
        j.submit(&request, ids).unwrap();
        ids
    }

    fn place(j: &mut Journal, ids: NewIds, node: NodeId, grant_ms: u64, duration: Option<u64>) {
        let grant = Observation::Placed {
            operation: ids.operation,
            task: ids.task,
            decision: PlacementDecision {
                kind: PlacementKind::Initial,
                decided_at_ms: grant_ms,
                chosen: Some(node),
                candidates: Vec::new(),
            },
        };
        j.observe_authority(ids.job, &grant, grant_ms).unwrap();
        if let Some(ms) = duration {
            let attempt = j.job(ids.job).unwrap().unwrap().attempts[0].id;
            let generation = Generation::FIRST;
            let token = GrantToken {
                job: ids.job,
                attempt,
                generation,
            };
            let snapshot = SnapshotId::of(b"result");
            let cut = token.output_digest(snapshot);
            let capture = Observation::Captured {
                attempt,
                generation,
                snapshot,
                cut,
            };
            j.observe(&token, Some(node), &capture, grant_ms + 1)
                .unwrap()
                .unwrap();
            let ack = CheckpointAck {
                attempt,
                generation,
                snapshot,
                cut,
                manifests: 1,
                chunks: 1,
                bytes: 6,
                fetched_from: node,
            };
            j.acknowledge(ids.job, &ack, grant_ms + 2).unwrap();
            let exit = Observation::Exited {
                attempt,
                generation,
                outcome: ExitOutcome::Succeeded,
            };
            j.observe_authority(ids.job, &exit, grant_ms + ms).unwrap();
        }
    }

    fn seed(j: &mut Journal, path: &Path, base: u64, scale: u64) -> (NewIds, NewIds) {
        for n in 1..=3 {
            let batch = ChunkId::of(&[n]);
            let sibling = submit(j, n, batch, "compile", false);
            place(j, sibling, OWN, base + 1_000 * scale, Some(1_000 * scale));
            let target = submit(j, n + 3, ChunkId::of(&[n + 3]), "test", false);
            place(j, target, OWN, base + 2_000 * scale, Some(800 * scale));
            let cloud = submit(j, n + 6, batch, "test", true);
            place(j, cloud, REMOTE, base + 2_500 * scale, Some(500 * scale));
            let intent = Intent {
                job: cloud.job,
                operation: cloud.operation,
                batch: Some(batch),
                requested_at_ms: base + 1_500 * scale,
                ttl_ms: 30_000 * scale,
                closed: false,
            };
            let receipt = serde_json::json!({"node": REMOTE, "intent": intent});
            fs::write(path.join(format!("{batch}.start")), receipt.to_string()).unwrap();
        }
        let current = ChunkId::of(b"current");
        let sibling = submit(j, 10, current, "compile", false);
        place(j, sibling, OWN, base + 5_000 * scale, None);
        let target = submit(j, 11, current, "test", true);
        j.set_runner_limits(Some(Arc::new(HashMap::from([(OWN, NonZeroU16::MIN)]))));
        (sibling, target)
    }

    #[tokio::test]
    async fn slower_cloud_does_not_spend_a_start_or_invoke_the_actuator() {
        use super::super::{PendingEffect, Pool};
        use crate::launch::fixture::{OTHER, World};
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("pool.toml");
        fs::write(
            &config,
            format!(
                r#"
command = ["/usr/bin/false", "test"]
ttl_ms = 300000
[routes]
"{REMOTE}" = "{OTHER}"
[overflow]
primaries = ["{REMOTE}"]
disk_bytes = 4294967296
"#
            ),
        )
        .unwrap();
        let pool = Pool::load(&config).unwrap().unwrap();
        let path = pool.directory.clone();
        let world = World::new();
        let target = world
            .authority
            .with_journal(true, move |j| {
                let now = crate::clock::now_ms();
                // Local finish in 130s, cloud finish in 150s, lease 300s.
                Ok(seed(j, &path, now - 550_000, 100).1)
            })
            .await
            .unwrap();
        let effect = PendingEffect {
            job: target.job,
            operation: target.operation,
            kind: CommandKind::CreateJob,
            create_pin: None,
        };
        let request = world.state(target.job).await;
        assert!(
            pool.reserve_overflow(&world.authority, &effect, &request)
                .await
                .unwrap()
        );
        assert!(!pool.has_leases());
        assert!(!pool.batch_spent(&request));
    }

    #[test]
    fn reads_actual_grants_and_counts_provisioning_but_not_time_already_queued() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let mut j = Journal::create(&path.join(fabric_journal::FILE_NAME), OWN, 1).unwrap();
        let (sibling, target) = seed(&mut j, path, 0, 1);
        let job = target.job;
        let current = ChunkId::of(b"current");
        assert_eq!(
            estimate(&j, job, REMOTE, 5_100, path),
            Some((Some(900), Some(800), 1_500))
        );
        let witness = j.job(sibling.job).unwrap().unwrap();
        assert_eq!(
            direct(
                &witness,
                &format!("{DIRECT_CODEX_MODEL}different/model"),
                REMOTE
            ),
            None
        );
        assert!(allows(&j, job, REMOTE, 5_100, 30_000, path));
        assert!(!allows(&j, job, REMOTE, 5_100, 1_500, path));
        assert!(!allows(&j, job, REMOTE, 5_300, 30_000, path));
        assert!(!allows(&j, job, REMOTE, 5_750, 30_000, path));
        assert!(allows(&j, job, REMOTE, 6_001, 30_000, path));
        assert!(!allows(&j, job, REMOTE, 6_001, 1_500, path));
        let other = submit(&mut j, 12, current, "unrelated", true).job;
        assert!(allows(&j, other, REMOTE, 5_300, 30_000, path));

        // Another batch's receipt cannot count as a third cloud sample.
        let receipt = |n| path.join(format!("{}.start", ChunkId::of(&[n])));
        fs::copy(receipt(1), receipt(2)).unwrap();
        assert!(allows(&j, job, REMOTE, 5_300, 30_000, path));
    }

    #[test]
    fn repeated_goals_in_one_batch_are_not_independent_samples() {
        let mut durations = Samples::default();
        for ms in [10, 11, 12] {
            durations.record(ChunkId::of(b"one"), ms);
        }
        assert_eq!(durations.p95(), None);
    }
}
