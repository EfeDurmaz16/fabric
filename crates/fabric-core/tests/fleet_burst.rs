//! Deterministic burst replay through the production placement function.
//! The clock, slot releases and runner adverts belong to this test.

use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId, SnapshotId};
use fabric_core::managed::placement::{
    Capacity, HarnessInventory, PathLayout, PlacementInput, PlacementKind, Probe, Verdict, Warmth,
};
use fabric_core::managed::{
    Generation, Intent, JobPolicy, JobState, ManagedJob, NodeAdvert, RestartPolicy, SourceBinding,
    TaskId, WorkRevision, place,
};
use fabric_core::path::AbsPath;
use fabric_core::snapshot::Platform;
use fabric_core::version::HarnessVersion;

const RUNNERS: usize = 10;
const SLOTS: usize = 2;

#[derive(Clone, Copy, Debug)]
enum Policy {
    Fabric,
    RoundRobin,
    LeastLoaded,
}

const POLICIES: [Policy; 3] = [Policy::Fabric, Policy::RoundRobin, Policy::LeastLoaded];

fn platform(i: usize) -> Platform {
    Platform {
        os: "linux".into(),
        arch: if i < 2 { "aarch64" } else { "x86_64" }.into(),
    }
}

fn job(i: u32) -> ManagedJob {
    let id = u128::from(i + 1).to_be_bytes();
    let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
    if i.is_multiple_of(5) {
        policy.placement.platform = Some(platform(0));
    }
    ManagedJob {
        id: JobId::from_bytes(id),
        revision: WorkRevision::FIRST,
        generation: Generation::FIRST,
        intent: Intent {
            goal: "run tests".into(),
            harness: HarnessKind::Codex,
            acceptance: Vec::new(),
        },
        source: SourceBinding::Snapshot {
            snapshot: SnapshotId::of(&id),
        },
        policy,
        state: JobState::Active,
        primary: TaskId::from_bytes(id),
    }
}

#[derive(Default, Debug, PartialEq)]
struct Burst {
    waits: Vec<u32>,
    finishes: Vec<u32>,
    completed: [u32; RUNNERS],
    busy_ms: u32,
    hits: u32,
}

impl Burst {
    fn fairness(&self) -> Result<f64, std::num::TryFromIntError> {
        let counts = self.completed.map(f64::from);
        let total = counts.iter().sum::<f64>();
        let squares = counts.iter().map(|n| n * n).sum::<f64>();
        let runners = f64::from(u32::try_from(RUNNERS)?);
        Ok(total * total / (runners * squares))
    }
}

type Slots = [[u32; SLOTS]; RUNNERS];

fn input<'a>(
    job: &'a ManagedJob,
    slots: &Slots,
    now: u32,
    warm: usize,
) -> Result<PlacementInput<'a>, Box<dyn std::error::Error>> {
    let version = HarnessVersion::parse("0.50.0")?;
    let layout = PathLayout {
        home: AbsPath::parse("/home/fabric")?,
        root: AbsPath::parse("/home/fabric/project")?,
    };
    let mut candidates = Vec::with_capacity(RUNNERS);
    for (n, ends) in slots.iter().enumerate() {
        let node = NodeId::from_bytes([u8::try_from(n)?; 32]);
        let load = u32::try_from(ends.iter().filter(|&&end| end > now).count())?;
        candidates.push(Probe {
            node,
            advert: Some(NodeAdvert {
                node,
                platform: platform(n),
                harnesses: vec![HarnessInventory {
                    kind: HarnessKind::Codex,
                    version: version.clone(),
                }],
                unready: Vec::new(),
                layout: layout.clone(),
                capacity: Capacity {
                    load_1m_milli: load * 1000,
                    free_disk_bytes: 1 << 40,
                },
                warmth: Warmth {
                    bundle_chain: n == warm,
                    workspace: false,
                },
                measured_at_ms: u64::from(now),
            }),
            secrets_unresolved: vec![],
            probe_ms: 0,
        });
    }
    Ok(PlacementInput {
        job,
        task: job.primary,
        kind: PlacementKind::Initial,
        required_layout: None,
        current: None,
        candidates,
        now_ms: u64::from(now),
    })
}

fn replay(policy: Policy, jobs: u32, cold_ms: u32) -> Result<Burst, Box<dyn std::error::Error>> {
    let mut burst = Burst::default();
    let mut slots = [[0_u32; SLOTS]; RUNNERS];
    let mut cursor = 0;
    let mut now = 0;
    for i in 0..jobs {
        let job = job(i);
        // The same fixed cache and service trace feed all three policies.
        let warm = usize::try_from(i * 7 + i / 11)? % RUNNERS;
        let runner = loop {
            let decision = place(&input(&job, &slots, now, warm)?);
            let eligible = decision
                .candidates
                .iter()
                .filter(|c| matches!(c.verdict, Verdict::Eligible { .. }))
                .map(|c| usize::from(c.node.to_bytes()[0]));
            let mut free = eligible
                .clone()
                .filter(|&n| slots[n].iter().any(|&t| t <= now));
            let selected = match policy {
                Policy::Fabric => free.next(),
                Policy::RoundRobin => free.min_by_key(|&n| (n + RUNNERS - cursor) % RUNNERS),
                Policy::LeastLoaded => {
                    free.min_by_key(|&n| (slots[n].iter().filter(|&&t| t > now).count(), n))
                }
            };
            if let Some(n) = selected {
                break n;
            }
            now = eligible
                .flat_map(|n| slots[n])
                .min()
                .ok_or("no eligible runner")?;
        };
        assert!(!i.is_multiple_of(5) || runner < 2);
        cursor = (runner + 1) % RUNNERS;
        let slot = slots[runner]
            .iter_mut()
            .find(|t| **t <= now)
            .ok_or("no free slot")?;
        let hit = runner == warm;
        let duration = 100 + (i * 73) % 401 + if hit { 0 } else { cold_ms };
        *slot = now + duration;
        burst.busy_ms += duration;
        burst.hits += u32::from(hit);
        burst.completed[runner] += 1;
        burst.waits.push(now);
        burst.finishes.push(*slot);
    }
    burst.finishes.sort_unstable();
    Ok(burst)
}

fn quantiles<T: Copy>(sorted: &[T]) -> [T; 3] {
    [50, 95, 99].map(|pct| sorted[(sorted.len() * pct).div_ceil(100) - 1])
}

#[test]
fn cache_penalty_only_applies_to_misses() {
    // Jobs 0 and 1 have warm runners 0 and 7. Both baselines select 0 then 1.
    let warm = replay(Policy::Fabric, 2, 400).unwrap();
    assert_eq!(warm.hits, 2);
    assert_eq!(warm.finishes, [100, 173]);
    for policy in [Policy::RoundRobin, Policy::LeastLoaded] {
        let cold = replay(policy, 2, 400).unwrap();
        assert_eq!(cold.hits, 1);
        assert_eq!(cold.finishes, [100, 573]);
        assert_eq!(replay(policy, 2, 0).unwrap().finishes, warm.finishes);
    }
}

#[test]
fn burst_accounting() {
    assert_eq!(quantiles(&[1, 2, 3, 4]), [2, 4, 4]);
    for policy in POLICIES {
        let burst = replay(policy, 100, 400).unwrap();
        assert_eq!(burst, replay(policy, 100, 400).unwrap());
        assert_eq!(burst.completed.iter().sum::<u32>(), 100);
        assert_eq!(burst.waits.len(), 100);
        assert_eq!(burst.finishes.len(), 100);
        assert!(burst.waits.is_sorted());
        assert!(burst.busy_ms <= u32::try_from(RUNNERS * SLOTS).unwrap() * burst.finishes[99]);
        assert!((0.1..=1.0).contains(&burst.fairness().unwrap()));
    }
}

#[test]
#[ignore = "opt-in placement policy comparison on a virtual clock"]
fn placement_burst() {
    let capacity = u32::try_from(RUNNERS * SLOTS).unwrap();
    for jobs in [100, 1000] {
        for cold_ms in [0, 400] {
            for policy in POLICIES {
                let burst = replay(policy, jobs, cold_ms).unwrap();
                let drain = *burst.finishes.last().unwrap();
                println!(
                    "FLEET_MODEL jobs={jobs} runners={RUNNERS} slots={SLOTS} cold_ms={cold_ms} policy={policy:?} wait_ms={:?} finish_ms={:?} drain_ms={drain} jobs_s={:.2} slot_util={:.4} jain={:.4} hits={} completed={:?}",
                    quantiles(&burst.waits),
                    quantiles(&burst.finishes),
                    1000.0 * f64::from(jobs) / f64::from(drain),
                    f64::from(burst.busy_ms) / f64::from(capacity * drain),
                    burst.fairness().unwrap(),
                    burst.hits,
                    burst.completed
                );
            }
        }
    }
}

#[test]
#[ignore = "wall time of place() on prepared probes, run in release mode"]
fn placement_cost() {
    let mut slots = [[0; SLOTS]; RUNNERS];
    let mut samples = Vec::with_capacity(1000);
    for i in 0..1100 {
        let runner = usize::try_from(i).unwrap() % RUNNERS;
        slots[runner] = [i + 7, i + 3];
        let job = job(i);
        let probes = input(&job, &slots, i, runner).unwrap();
        let start = std::time::Instant::now();
        let decision = std::hint::black_box(place(std::hint::black_box(&probes)));
        let elapsed = start.elapsed().as_nanos();
        assert!(decision.chosen.is_some());
        if i >= 100 {
            samples.push(elapsed);
        }
    }
    samples.sort_unstable();
    println!(
        "FLEET_PLACE runners={RUNNERS} samples={} debug_assertions={} place_ns={:?}",
        samples.len(),
        cfg!(debug_assertions),
        quantiles(&samples)
    );
}
