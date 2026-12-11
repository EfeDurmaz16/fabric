//! Resource admission under the same immediate write lock as the grant.
//! Reconstruct charges from immutable job inputs, including pre-policy grants.
use std::collections::HashMap;
use std::num::NonZeroU16;

use fabric_core::harness::HarnessKind;
use fabric_core::id::NodeId;
use fabric_core::managed::placement::{Exclusion, ResourceDimension, Verdict};
use fabric_core::managed::{
    EffectRequest, Intent, JobPolicy, ManagedEvent, ManagedState, Observation, PlacementDecision,
    ResourceRef, StoredPart, Transition,
};
use rusqlite::Transaction;

use crate::CommitError;

/// Operator-defined CPU, memory and GPU reservation for one attempt.
#[derive(Clone, Copy, Debug)]
pub struct Workload {
    /// Thousandths of a CPU.
    pub cpu_millis: u32,
    /// Memory in MiB.
    pub memory_mib: u32,
    /// Whole GPUs.
    pub gpus: u16,
}

/// Strict pool. Runners outside this map cannot receive a managed grant.
#[derive(Debug)]
pub struct ResourceLimits {
    /// Per-runner compute and disk budgets in bytes.
    pub runners: HashMap<NodeId, (Workload, u64)>,
    /// Charge for an initial harness class without a specific profile.
    pub default: Workload,
    /// Per-class charges. The initial class is stable across continuations.
    pub profiles: HashMap<String, Workload>,
}

/// Opaque resource charge for a single grant or a sum of active grants.
#[derive(Clone, Copy, Debug, Default)]
pub struct Usage([u64; 4]);

impl Usage {
    fn new(compute: Workload, disk: u64) -> Self {
        Self([
            compute.cpu_millis.into(),
            compute.memory_mib.into(),
            compute.gpus.into(),
            disk,
        ])
    }

    fn add(&mut self, other: Self) {
        for (total, charge) in self.0.iter_mut().zip(other.0) {
            *total = total.saturating_add(charge);
        }
    }
}

impl super::Journal {
    /// Preview a yield. Only the exact running source may currently hold
    /// the runner. Superseded claims count until confirmed release.
    /// Grant admission repeats the capacity checks after the cut.
    #[doc(hidden)]
    pub fn can_yield_runner(
        &self,
        node: NodeId,
        source: &ManagedState,
        urgent: &ManagedState,
    ) -> Result<bool, CommitError> {
        if self.runner_draining(node)? {
            return Ok(false);
        }
        let Some(live) = source.live_attempt() else {
            return Ok(false);
        };
        let claims = self.runner_blockers(node)?;
        Ok(matches!(claims.as_slice(), [(job, attempt, status)]
            if *job == source.job.id && *attempt == live.id && status == "running")
            && self.fits_empty_runner(node, source)
            && self.fits_empty_runner(node, urgent))
    }
}

impl ResourceLimits {
    /// Calculate a charge using the local workload profile.
    pub fn charge(&self, intent: &Intent, policy: &JobPolicy) -> Usage {
        let class = match &intent.harness {
            HarnessKind::Acp { .. } => "acp".to_owned(),
            other => other.to_string(),
        };
        Usage::new(
            *self.profiles.get(&class).unwrap_or(&self.default),
            policy.placement.disk_bytes,
        )
    }

    /// Check a new charge against already admitted work on this node.
    pub fn admits(&self, node: NodeId, active: impl Iterator<Item = Usage>, charge: Usage) -> bool {
        let mut used = Usage::default();
        for item in active {
            used.add(item);
        }
        self.shortage(node, used, charge).is_none()
    }

    fn usage(&self, tx: &rusqlite::Connection) -> Result<HashMap<NodeId, Usage>, CommitError> {
        let mut used = HashMap::<NodeId, Usage>::new();
        let mut stmt = tx.prepare_cached(
            "SELECT a.resource, j.intent, j.policy FROM runner_claims a
             JOIN jobs j ON j.job_id = a.job_id",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let ResourceRef::Node { node } = decode(&row.get::<_, Vec<u8>>(0)?)?;
            if self.runners.contains_key(&node) {
                let intent = decode(&row.get::<_, Vec<u8>>(1)?)?;
                let policy = decode(&row.get::<_, Vec<u8>>(2)?)?;
                used.entry(node)
                    .or_default()
                    .add(self.charge(&intent, &policy));
            }
        }
        Ok(used)
    }

    pub(super) fn fits(
        &self,
        conn: &rusqlite::Connection,
        node: NodeId,
        state: &ManagedState,
    ) -> Result<bool, CommitError> {
        let used = self.usage(conn)?.get(&node).copied().unwrap_or_default();
        let charge = self.charge(&state.job.intent, &state.job.policy);
        Ok(self.shortage(node, used, charge).is_none())
    }

    /// A static pool exclusion, independent of temporary reservations and drains.
    pub fn empty_exclusion(
        &self,
        node: NodeId,
        job: &fabric_core::managed::ManagedJob,
    ) -> Option<Exclusion> {
        let charge = self.charge(&job.intent, &job.policy);
        self.shortage(node, Usage::default(), charge)
    }

    fn shortage(&self, node: NodeId, used: Usage, charge: Usage) -> Option<Exclusion> {
        use ResourceDimension::{CpuMillis, DiskBytes, Gpus, MemoryMib};
        let Some(&(compute, disk)) = self.runners.get(&node) else {
            return Some(Exclusion::OutsideResourcePool);
        };
        let budget = Usage::new(compute, disk);
        for (i, dimension) in [CpuMillis, MemoryMib, Gpus, DiskBytes]
            .into_iter()
            .enumerate()
        {
            let limit = budget.0[i];
            let occupied = used.0[i];
            let need = charge.0[i];
            if occupied > limit || need > limit - occupied {
                return Some(Exclusion::RunnerResource {
                    dimension,
                    limit,
                    occupied,
                    need,
                });
            }
        }
        None
    }

    pub(super) fn check(
        &self,
        tx: &Transaction<'_>,
        state: Option<&ManagedState>,
        transition: &Transition,
    ) -> Result<(), CommitError> {
        let mut grants = transition
            .events
            .iter()
            .filter_map(|e| match e {
                ManagedEvent::AttemptGranted {
                    resource: ResourceRef::Node { node },
                    ..
                } => Some(*node),
                _ => None,
            })
            .peekable();
        if grants.peek().is_none() {
            return Ok(());
        }
        let job = &state
            .ok_or_else(|| CommitError::Corrupt {
                job: None,
                reason: "grant without existing job".into(),
            })?
            .job;
        let charge = self.charge(&job.intent, &job.policy);
        let mut usage = self.usage(tx)?;
        for node in grants {
            let used = usage.entry(node).or_default();
            if let Some(reason) = self.shortage(node, *used, charge) {
                return Err(CommitError::RunnerResources {
                    node,
                    reason: Box::new(reason),
                });
            }
            used.add(charge);
        }
        Ok(())
    }

    pub(super) fn place(
        &self,
        tx: &Transaction<'_>,
        state: &ManagedState,
        observation: &Observation,
        slots: Option<&HashMap<NodeId, NonZeroU16>>,
        at_ms: u64,
    ) -> Result<Transition, CommitError> {
        if let Observation::Placed {
            operation,
            task,
            decision,
        } = observation
        {
            // Reject an invalid proposal before considering another candidate.
            fabric_core::managed::apply_observation(state, observation)?;
            let pin = match state.request(*operation) {
                Some(
                    EffectRequest::Continue { pin: Some(pin), .. }
                    | EffectRequest::ContinueWithHarness { pin: Some(pin), .. },
                ) => Some(*pin),
                _ => state.job.policy.placement.pin,
            };
            if let Some(decision) = self.filter(tx, state, decision, pin)? {
                let adjusted = Observation::Placed {
                    operation: *operation,
                    task: *task,
                    decision,
                };
                return crate::choose_placement(tx, state, &adjusted, slots, at_ms);
            }
        }
        let transition = crate::choose_placement(tx, state, observation, slots, at_ms)?;
        self.check(tx, Some(state), &transition)?;
        Ok(transition)
    }

    /// Intersect with hard eligibility, preserving rank. Impossible requests
    /// park with evidence. A temporarily saturated pool waits for capacity.
    fn filter(
        &self,
        tx: &Transaction<'_>,
        state: &ManagedState,
        decision: &PlacementDecision,
        pin: Option<NodeId>,
    ) -> Result<Option<PlacementDecision>, CommitError> {
        let Some(chosen) = decision.chosen else {
            return Ok(None);
        };
        if pin.is_some_and(|n| n != chosen)
            || decision
                .candidates
                .iter()
                .find(|c| matches!(c.verdict, Verdict::Eligible { .. }))
                .map(|c| c.node)
                != Some(chosen)
        {
            return Ok(None);
        }
        let usage = self.usage(tx)?;
        let charge = self.charge(&state.job.intent, &state.job.policy);
        let mut adjusted = decision.clone();
        let mut waiting = None;
        for c in &mut adjusted.candidates {
            if !matches!(c.verdict, Verdict::Eligible { .. }) {
                continue;
            }
            if let Some(pinned) = pin
                && pinned != c.node
            {
                c.verdict = Verdict::Excluded {
                    reasons: vec![Exclusion::Pin { pinned }],
                };
                continue;
            }
            let used = usage.get(&c.node).copied().unwrap_or_default();
            if let Some(reason) = self.shortage(c.node, used, charge) {
                if self.shortage(c.node, Usage::default(), charge).is_none() && waiting.is_none() {
                    waiting = Some(CommitError::RunnerResources {
                        node: c.node,
                        reason: Box::new(reason.clone()),
                    });
                }
                c.verdict = Verdict::Excluded {
                    reasons: vec![reason],
                };
            }
        }
        if adjusted == *decision {
            return Ok(Some(adjusted));
        }
        adjusted
            .candidates
            .sort_by_key(|c| matches!(c.verdict, Verdict::Excluded { .. }));
        adjusted.chosen = adjusted
            .candidates
            .first()
            .filter(|c| matches!(c.verdict, Verdict::Eligible { .. }))
            .map(|c| c.node);
        if adjusted.chosen.is_none()
            && let Some(error) = waiting
        {
            return Err(error);
        }
        Ok(Some(adjusted))
    }
}

fn decode<T: StoredPart>(bytes: &[u8]) -> Result<T, CommitError> {
    T::from_stored(bytes).map_err(|e| CommitError::Corrupt {
        job: None,
        reason: format!("runner reservation: {e}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Journal;
    use crate::tests::{Fixture, NODE, accepted, create, envelope, ids, start};
    use fabric_core::id::JobId;
    use fabric_core::managed::placement::{Candidate, PlacementKind, ResourceDimension};
    use fabric_core::managed::{Command, ExitOutcome};
    use std::sync::{Arc, Barrier};

    const COST: Workload = Workload {
        cpu_millis: 600,
        memory_mib: 256,
        gpus: 1,
    };
    const SECOND: NodeId = NodeId::from_bytes([8; 32]);

    fn policy() -> ResourceLimits {
        ResourceLimits {
            runners: HashMap::from([(NODE, (COST, u64::MAX)), (SECOND, (COST, u64::MAX))]),
            default: Workload {
                cpu_millis: 100,
                memory_mib: 128,
                gpus: 0,
            },
            profiles: HashMap::from([("codex".into(), COST)]),
        }
    }

    #[test]
    fn budgets_check_every_dimension_and_never_wrap() {
        let limits = policy();
        let cost = Usage::new(COST, 1);
        assert!(limits.shortage(NODE, Usage::default(), cost).is_none());
        for (i, dimension) in [
            ResourceDimension::CpuMillis,
            ResourceDimension::MemoryMib,
            ResourceDimension::Gpus,
            ResourceDimension::DiskBytes,
        ]
        .into_iter()
        .enumerate()
        {
            let mut used = Usage::default();
            used.0[i] = u64::MAX;
            let mut extra = Usage::default();
            extra.0[i] = 1;
            used.add(extra);
            let Some(Exclusion::RunnerResource {
                dimension: actual,
                occupied,
                ..
            }) = limits.shortage(NODE, used, cost)
            else {
                panic!("missing exclusion")
            };
            assert_eq!(actual, dimension);
            assert_eq!(occupied, u64::MAX);
        }
    }

    #[test]
    fn two_writers_racing_for_one_gpu_grant_once_and_retry_after_exit() {
        let mut f = Fixture::new();
        let mut limits = policy();
        limits.runners.insert(
            NODE,
            (
                Workload {
                    cpu_millis: 4000,
                    memory_mib: 4096,
                    gpus: 1,
                },
                u64::MAX,
            ),
        );
        let limits = Arc::new(limits);
        let gate = Arc::new(Barrier::new(2));
        let mut threads = Vec::new();
        for i in 1..=2 {
            let mut identity = ids(i);
            identity.job = JobId::from_bytes([i; 16]);
            f.journal
                .submit(&envelope(&format!("create-{i}"), None, create()), identity)
                .unwrap();
            let mut writer = Journal::open(&f.path()).unwrap();
            writer.set_resource_limits(Some(limits.clone()));
            let barrier = gate.clone();
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                let request = envelope(
                    &format!("start-{i}"),
                    Some(identity.job),
                    start(identity.task),
                );
                (request.clone(), writer.submit(&request, ids(i + 2)))
            }));
        }
        let mut winner = None;
        let mut retry = None;
        for thread in threads {
            let (request, result) = thread.join().unwrap();
            match result {
                Ok(answer) => assert!(winner.replace(accepted(&answer).job).is_none()),
                Err(CommitError::RunnerResources { node: NODE, reason }) => {
                    assert!(matches!(
                        *reason,
                        Exclusion::RunnerResource {
                            dimension: ResourceDimension::Gpus,
                            limit: 1,
                            occupied: 1,
                            need: 1
                        }
                    ));
                    assert!(retry.replace(request).is_none());
                }
                other => panic!("{other:?}"),
            }
        }
        f.reopen();
        f.journal.set_resource_limits(Some(limits));
        let waiting = retry.unwrap();
        assert!(matches!(
            f.journal.submit(&waiting, ids(6)),
            Err(CommitError::RunnerResources { .. })
        ));
        let job = winner.unwrap();
        let attempt = f.journal.job(job).unwrap().unwrap().attempts.remove(0);
        f.journal
            .observe_authority(
                job,
                &Observation::Exited {
                    attempt: attempt.id,
                    generation: attempt.generation,
                    outcome: ExitOutcome::Succeeded,
                },
                3000,
            )
            .unwrap();
        assert!(!f.journal.submit(&waiting, ids(7)).unwrap().replayed);
        assert!(f.journal.submit(&waiting, ids(8)).unwrap().replayed);
        f.journal.verify().unwrap();
    }

    #[test]
    fn preemption_requires_both_workloads_to_fit_after_release() {
        let mut f = Fixture::new();
        let first = accepted(&f.submit("source", None, create())).job;
        let task = f.journal.job(first).unwrap().unwrap().job.primary;
        f.submit("start", Some(first), start(task));
        let (job, _) = crate::tests::second_capacity_job(&mut f, "urgent");
        let attempt = f.journal.job(first).unwrap().unwrap().attempts.remove(0);
        f.journal
            .observe_authority(
                first,
                &Observation::Started {
                    attempt: attempt.id,
                    generation: attempt.generation,
                },
                2_000,
            )
            .unwrap();
        let source = f.journal.job(first).unwrap().unwrap();
        let mut urgent = f.journal.job(job).unwrap().unwrap();
        let mut limits = policy();
        limits.runners.insert(NODE, (COST, 1 << 32));
        f.journal.set_resource_limits(Some(Arc::new(limits)));
        assert!(f.journal.can_yield_runner(NODE, &source, &urgent).unwrap());
        f.journal.set_runner_draining(NODE, true).unwrap();
        assert!(!f.journal.can_yield_runner(NODE, &source, &urgent).unwrap());
        f.journal.set_runner_draining(NODE, false).unwrap();
        let mut stale = source.clone();
        stale.attempts[0].id = ids(38).attempt;
        assert!(!f.journal.can_yield_runner(NODE, &stale, &urgent).unwrap());
        urgent.job.policy.placement.disk_bytes = 1 << 33;
        assert!(!f.journal.can_yield_runner(NODE, &source, &urgent).unwrap());
        assert!(!f.journal.can_yield_runner(NODE, &urgent, &source).unwrap());
        assert!(
            !f.journal
                .can_yield_runner(SECOND, &source, &source)
                .unwrap()
        );
    }

    #[test]
    fn adaptive_load_defers_a_second_grant_until_a_cool_probe_with_spare_memory() {
        second_grant_under_load(true);
    }

    #[test]
    fn fixed_slots_ignore_load_with_spare_memory() {
        second_grant_under_load(false);
    }

    fn second_grant_under_load(adaptive: bool) {
        use crate::tests::second_capacity_job;
        use fabric_core::managed::placement::RankReason;
        use std::num::NonZeroU32;

        let mut f = Fixture::new();
        let first = accepted(&f.submit("active", None, create())).job;
        let task = f.journal.job(first).unwrap().unwrap().job.primary;
        f.submit("start", Some(first), start(task));
        let (job, task) = second_capacity_job(&mut f, "waiting");
        let before = f.journal.job(job).unwrap().unwrap();
        let place = |load: Option<u32>| Observation::Placed {
            operation: before.operations[0].id,
            task,
            decision: PlacementDecision {
                kind: PlacementKind::Initial,
                decided_at_ms: 2000,
                chosen: Some(NODE),
                candidates: vec![Candidate {
                    node: NODE,
                    verdict: Verdict::Eligible {
                        rank: load
                            .into_iter()
                            .map(|milli| RankReason::Load { milli })
                            .collect(),
                    },
                }],
            },
        };
        let budget = |memory_mib| {
            let mut limits = policy();
            limits.runners.insert(
                NODE,
                (
                    Workload {
                        cpu_millis: 2000,
                        memory_mib,
                        gpus: 2,
                    },
                    u64::MAX,
                ),
            );
            Some(Arc::new(limits))
        };
        f.journal.set_runner_limits(Some(Arc::new(HashMap::from([(
            NODE,
            NonZeroU16::new(2).unwrap(),
        )]))));
        f.journal.set_resource_limits(budget(512));
        if !adaptive {
            f.journal
                .observe_authority(job, &place(Some(2500)), 2000)
                .unwrap();
            assert_eq!(f.journal.placements(job).unwrap()[0].1.chosen, Some(NODE));
            f.journal.verify().unwrap();
            return;
        }
        f.journal
            .set_adaptive_load_milli(Some(Arc::new(HashMap::from([(
                NODE,
                NonZeroU32::new(1500).unwrap(),
            )]))));
        for load in [None, Some(u32::MAX), Some(1500), Some(2500)] {
            assert!(matches!(
                f.journal.observe_authority(job, &place(load), 2000),
                Err(CommitError::RunnerCapacity {
                    node: NODE,
                    limit: NonZeroU16::MIN
                })
            ));
        }
        let cool = place(Some(1499));
        f.journal.set_resource_limits(budget(511));
        assert!(matches!(
            f.journal.observe_authority(job, &cool, 2000),
            Err(CommitError::RunnerResources { reason, .. })
                if matches!(*reason, Exclusion::RunnerResource { dimension: ResourceDimension::MemoryMib, .. })
        ));
        assert_eq!(f.journal.job(job).unwrap().unwrap(), before);
        f.journal.set_resource_limits(budget(512));
        f.journal.observe_authority(job, &cool, 2000).unwrap();
        assert_eq!(f.journal.placements(job).unwrap()[0].1.chosen, Some(NODE));
        f.journal.verify().unwrap();
    }

    #[test]
    fn an_existing_grant_is_repriced_and_the_next_fitting_runner_must_have_a_slot() {
        use crate::tests::second_capacity_job;
        let mut f = Fixture::new();
        let first = accepted(&f.submit("existing", None, create())).job;
        let task = f.journal.job(first).unwrap().unwrap().job.primary;
        f.submit("existing-start", Some(first), start(task));
        let (job, task) = second_capacity_job(&mut f, "waiting");
        let operation = f.journal.job(job).unwrap().unwrap().operations[0].id;
        let third = NodeId::from_bytes([9; 32]);
        let mut limits = policy();
        // The existing job has the same profile as the incoming one. NODE has
        // spare CPU but no slots. SECOND has slots but no GPU. Only third fits.
        limits.runners.insert(
            NODE,
            (
                Workload {
                    cpu_millis: 2000,
                    memory_mib: 1024,
                    gpus: 2,
                },
                u64::MAX,
            ),
        );
        limits
            .runners
            .insert(SECOND, (Workload { gpus: 0, ..COST }, u64::MAX));
        limits.runners.insert(third, (COST, u64::MAX));
        f.journal
            .set_runner_limits(Some(Arc::new(HashMap::from([(NODE, NonZeroU16::MIN)]))));
        f.journal.set_resource_limits(Some(Arc::new(limits)));
        let candidates = [NODE, SECOND, third].map(|node| Candidate {
            node,
            verdict: Verdict::Eligible { rank: vec![] },
        });
        let decision = PlacementDecision {
            kind: PlacementKind::Initial,
            decided_at_ms: 2000,
            chosen: Some(NODE),
            candidates: candidates.to_vec(),
        };
        f.journal
            .observe_authority(
                job,
                &Observation::Placed {
                    operation,
                    task,
                    decision,
                },
                2000,
            )
            .unwrap();
        let recorded = f.journal.placements(job).unwrap().remove(0).1;
        assert_eq!(recorded.chosen, Some(third));
        assert_eq!(recorded.candidates[0].node, third);
        f.journal.verify().unwrap();
    }

    #[test]
    fn unlisted_and_undersized_nodes_never_receive_a_grant() {
        for pin in [None, Some(NODE)] {
            let mut f = Fixture::new();
            let mut limits = policy();
            limits.runners.insert(NODE, (COST, 123));
            f.journal.set_resource_limits(Some(Arc::new(limits)));
            let mut command = create();
            let Command::CreateJob { policy, .. } = &mut command else {
                panic!("fixture")
            };
            policy.placement.pin = pin;
            policy.placement.disk_bytes = 124;
            let job = accepted(&f.submit("create", None, command)).job;
            let state = f.journal.job(job).unwrap().unwrap();
            let candidates = [NODE, NodeId::from_bytes([9; 32]), SECOND].map(|node| Candidate {
                node,
                verdict: Verdict::Eligible { rank: Vec::new() },
            });
            f.journal
                .observe_authority(
                    job,
                    &Observation::Placed {
                        operation: state.operations[0].id,
                        task: state.job.primary,
                        decision: PlacementDecision {
                            kind: PlacementKind::Initial,
                            decided_at_ms: 1002,
                            chosen: Some(NODE),
                            candidates: candidates.to_vec(),
                        },
                    },
                    1003,
                )
                .unwrap();
            let decision = f.journal.placements(job).unwrap().remove(0).1;
            assert_eq!(decision.chosen, pin.is_none().then_some(SECOND));
            let reasons: Vec<_> = decision
                .candidates
                .iter()
                .filter_map(|candidate| match &candidate.verdict {
                    Verdict::Excluded { reasons } => reasons.first(),
                    Verdict::Eligible { .. } => None,
                })
                .collect();
            assert!(reasons.contains(&&Exclusion::RunnerResource {
                dimension: ResourceDimension::DiskBytes,
                limit: 123,
                occupied: 0,
                need: 124
            }));
            if pin.is_none() {
                assert!(reasons.contains(&&Exclusion::OutsideResourcePool));
            }
            f.reopen();
            f.journal.verify().unwrap();
        }
    }
}
