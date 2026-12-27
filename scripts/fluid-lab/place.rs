//! Production placement with synthetic adverts supplied by kernel v1.
#![forbid(unsafe_code)]

mod workload;

use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId};
use fabric_core::managed::placement::{
    Capacity, HarnessInventory, MAX_CANDIDATES, PROBE_BOUND_MS, PathLayout, PlacementInput,
    PlacementKind, Probe, Verdict, Warmth,
};
use fabric_core::managed::{
    Generation, Intent, JobPolicy, JobState, ManagedJob, NodeAdvert, RestartPolicy, SourceBinding,
    TaskId, WorkRevision, place,
};
use fabric_core::path::AbsPath;
use fabric_core::snapshot::Platform;
use fabric_core::version::HarnessVersion;
use std::hint::black_box;
use workload::{CASES, measure, required, row, scalar};

const NOW: u64 = PROBE_BOUND_MS as u64 + 1;
const _: () = assert!(MAX_CANDIDATES == 64);

fn job(j: usize) -> ManagedJob {
    let id = (j as u128 + 1).to_be_bytes();
    let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
    policy.placement.disk_bytes = u64::from(required(j)) << 30;
    ManagedJob {
        id: JobId::from_bytes(id),
        revision: WorkRevision::FIRST,
        generation: Generation::FIRST,
        intent: Intent {
            goal: "run tests".into(),
            harness: HarnessKind::Codex,
            acceptance: vec![],
        },
        source: SourceBinding::Empty,
        policy,
        state: JobState::Active,
        primary: TaskId::from_bytes(id),
    }
}

fn probe(c: usize, x: u32) -> Probe {
    // Include first-byte collisions. The last byte maps results back to lanes.
    let mut bytes = [c as u8; 32];
    bytes[0] = ((x >> 16) ^ (x >> 24)) as u8;
    let node = NodeId::from_bytes(bytes);
    let advert = (x & 1 == 0).then(|| NodeAdvert {
        node,
        platform: Platform {
            os: "linux".into(),
            arch: "aarch64".into(),
        },
        harnesses: vec![HarnessInventory {
            kind: if x & 4 == 0 {
                HarnessKind::Codex
            } else {
                HarnessKind::ClaudeCode
            },
            version: HarnessVersion::parse("0.50.0").unwrap(),
        }],
        unready: Vec::new(),
        layout: PathLayout {
            home: AbsPath::parse("/home/fabric").unwrap(),
            root: AbsPath::parse("/home/fabric/project").unwrap(),
        },
        capacity: Capacity {
            load_1m_milli: x >> 16,
            free_disk_bytes: u64::from((x >> 8) & 15) << 30,
        },
        warmth: Warmth {
            bundle_chain: x & 64 != 0,
            workspace: x & 128 != 0,
        },
        measured_at_ms: if x & 2 == 0 { NOW } else { 0 },
    });
    Probe {
        node,
        advert,
        secrets_unresolved: vec![],
        probe_ms: 0,
    }
}

fn input(j: usize, job: &ManagedJob) -> PlacementInput<'_> {
    PlacementInput {
        job,
        task: job.primary,
        kind: PlacementKind::Initial,
        required_layout: None,
        current: None,
        now_ms: NOW,
        candidates: row(j)
            .into_iter()
            .enumerate()
            .map(|(c, x)| probe(c, x))
            .collect(),
    }
}

fn decide(input: &PlacementInput<'_>) -> u64 {
    let decision = black_box(place(black_box(input)));
    let mut mask = 0;
    for c in &decision.candidates {
        if matches!(c.verdict, Verdict::Eligible { .. }) {
            mask |= 1u64 << c.node.to_bytes()[31];
        }
    }
    mask
}

fn main() {
    // Separate processes with identical setup isolate allocation counts.
    if let Some(reps) = std::env::args().nth(1) {
        let jobs: Vec<_> = (0..100).map(job).collect();
        let inputs: Vec<_> = jobs
            .iter()
            .enumerate()
            .map(|(j, job)| input(j, job))
            .collect();
        for _ in 0..reps.parse::<usize>().unwrap() {
            for x in &inputs {
                black_box(decide(x));
            }
        }
        return;
    }

    for (n, _) in CASES {
        let jobs: Vec<_> = (0..n).map(job).collect();
        let inputs: Vec<_> = jobs
            .iter()
            .enumerate()
            .map(|(j, job)| input(j, job))
            .collect();
        let expected: Vec<_> = (0..n).map(|j| scalar(&row(j), required(j))).collect();
        measure("fabric-place", &expected, |masks| {
            for (out, input) in masks.iter_mut().zip(&inputs) {
                *out = decide(input);
            }
        });
    }
}
