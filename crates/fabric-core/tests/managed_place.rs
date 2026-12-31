//! `place` (ADR 0026) is a pure function of its input: the same probes in
//! any order give the same decision, every exclusion is listed, no warmth
//! or load admits an excluded node, and the rank is total.

#![allow(
    clippy::unwrap_used,
    reason = "the helpers here are test code; a failed unwrap is the test failing"
)]

use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId};
use fabric_core::managed::placement::{
    Capacity, CurrentPlacement, Exclusion, HarnessInventory, PathLayout, PlacementInput,
    PlacementKind, Probe, RankReason, Verdict, Warmth,
};
use fabric_core::managed::readiness::Unready;
use fabric_core::managed::{
    Generation, Intent, JobPolicy, JobState, ManagedJob, NodeAdvert, PlacementPolicy,
    RestartPolicy, SecretName, SourceBinding, TaskId, WorkRevision, place,
};
use fabric_core::path::AbsPath;
use fabric_core::snapshot::Platform;
use fabric_core::version::HarnessVersion;
use proptest::prelude::*;

const NOW: u64 = 1_762_128_000_000;

fn node(n: u8) -> NodeId {
    NodeId::from_bytes([n; 32])
}

fn macos() -> Platform {
    Platform {
        os: "macos".into(),
        arch: "arm64".into(),
    }
}

fn layout() -> PathLayout {
    PathLayout {
        home: AbsPath::parse("/Users/me").unwrap(),
        root: AbsPath::parse("/Users/me/fabric/j").unwrap(),
    }
}

fn job(placement: PlacementPolicy) -> ManagedJob {
    ManagedJob {
        id: JobId::from_bytes([1; 16]),
        revision: WorkRevision::FIRST,
        generation: Generation::FIRST,
        intent: Intent {
            goal: "fix the test".into(),
            harness: HarnessKind::Codex,
            acceptance: Vec::new(),
        },
        source: SourceBinding::Empty,
        policy: JobPolicy {
            placement,
            ..JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly)
        },
        state: JobState::Active,
        primary: TaskId::from_bytes([2; 16]),
    }
}

fn advert(n: u8, load: u32, free: u64, warmth: Warmth) -> NodeAdvert {
    NodeAdvert {
        node: node(n),
        platform: macos(),
        harnesses: vec![HarnessInventory {
            kind: HarnessKind::Codex,
            version: HarnessVersion::parse("0.50.0").unwrap(),
        }],
        unready: Vec::new(),
        layout: layout(),
        capacity: Capacity {
            load_1m_milli: load,
            free_disk_bytes: free,
        },
        warmth,
        measured_at_ms: NOW,
    }
}

fn probe(advert: NodeAdvert) -> Probe {
    Probe {
        node: advert.node,
        advert: Some(advert),
        secrets_unresolved: Vec::new(),
        probe_ms: 10,
    }
}

const COLD: Warmth = Warmth {
    bundle_chain: false,
    workspace: false,
};
const WARM: Warmth = Warmth {
    bundle_chain: true,
    workspace: true,
};

fn input(
    job: &ManagedJob,
    current: Option<CurrentPlacement>,
    candidates: Vec<Probe>,
) -> PlacementInput<'_> {
    PlacementInput {
        job,
        task: job.primary,
        kind: PlacementKind::Initial,
        required_layout: Some(layout()),
        current,
        candidates,
        now_ms: NOW,
    }
}

fn reasons(decision: &fabric_core::managed::PlacementDecision, n: u8) -> Vec<Exclusion> {
    match &decision
        .candidates
        .iter()
        .find(|c| c.node == node(n))
        .unwrap()
        .verdict
    {
        Verdict::Excluded { reasons } => reasons.clone(),
        Verdict::Eligible { .. } => Vec::new(),
    }
}

#[test]
fn prefix_collisions_keep_distinct_nodes_and_only_the_first_answer() {
    let job = job(PlacementPolicy::DEFAULT);
    let mut silent = probe(advert(3, 0, 1 << 40, WARM));
    silent.advert = None;
    let repeated = probe(advert(3, 0, 1 << 40, WARM));
    let mut other = advert(3, 1, 1 << 40, COLD);
    let mut bytes = other.node.to_bytes();
    bytes[31] = 4;
    other.node = NodeId::from_bytes(bytes);
    let expected = other.node;
    let request = input(&job, None, vec![silent, probe(other), repeated]);
    assert_eq!(
        fabric_core::managed::place::eligible_nodes(&request, None),
        vec![expected]
    );
    let decision = place(&request);
    assert_eq!(decision.chosen, Some(expected));
    assert_eq!(decision.candidates.len(), 2);
    assert!(matches!(
        reasons(&decision, 3).as_slice(),
        [Exclusion::NoAnswer { .. }]
    ));
}

/// Compare only the preliminary peer filter. Dispatch still ranks the final candidates.
#[test]
#[ignore = "local paired router timings, no latency threshold"]
fn measure_eligibility_precheck() {
    use fabric_core::managed::place::eligible_nodes;
    use std::hint::black_box;
    use std::time::Instant;

    let job = job(PlacementPolicy::DEFAULT);
    for n in [1u8, 8, 32, 64] {
        let probes = (1..=n)
            .map(|i| probe(advert(i, u32::from(n - i), 1 << 40, COLD)))
            .collect();
        let request = input(&job, None, probes);
        let ranked = || {
            place(&input(&job, None, black_box(&request.candidates).clone()))
                .candidates
                .into_iter()
                .filter(|c| matches!(c.verdict, Verdict::Eligible { .. }))
                .map(|c| c.node)
                .collect::<Vec<_>>()
        };
        let filtered = || eligible_nodes(black_box(&request), None);
        let mut samples = [Vec::new(), Vec::new()];
        for round in 0..420 {
            let mut results = [Vec::new(), Vec::new()];
            for mode in [round % 2, 1 - round % 2] {
                let start = Instant::now();
                let result = if mode == 0 { ranked() } else { filtered() };
                let elapsed = start.elapsed().as_nanos();
                if round >= 20 {
                    samples[mode].push(elapsed);
                }
                results[mode] = result;
                results[mode].sort_unstable();
            }
            assert_eq!(results[0], results[1]);
            assert_eq!(results[0].len(), usize::from(n));
        }
        for (method, mut times) in ["rank", "filter"].into_iter().zip(samples) {
            times.sort_unstable();
            println!(
                "peers={n} method={method} p50_ns={} p95_ns={}",
                times[199], times[379]
            );
        }
    }
}

#[test]
fn two_eligible_nodes_rank_by_warmth_then_load_then_identity() {
    let job = job(PlacementPolicy::DEFAULT);
    let a = probe(advert(5, 900, 1 << 40, COLD));
    let b = probe(advert(3, 100, 1 << 40, COLD));
    let c = probe(advert(9, 2_000, 1 << 40, WARM));
    let decision = place(&input(&job, None, vec![a.clone(), b.clone(), c.clone()]));
    assert_eq!(decision.chosen, Some(node(9)), "warmth beats load");
    let order: Vec<NodeId> = decision.candidates.iter().map(|c| c.node).collect();
    assert_eq!(order, vec![node(9), node(3), node(5)]);
    assert_eq!(
        decision.candidates[0].verdict,
        Verdict::Eligible {
            rank: vec![
                RankReason::BundleChain,
                RankReason::Workspace,
                RankReason::Load { milli: 2_000 },
                RankReason::Identity,
            ]
        }
    );
    // Equal nodes order by identity.
    let d = probe(advert(7, 100, 1 << 40, COLD));
    let decision = place(&input(&job, None, vec![d, b]));
    assert_eq!(decision.chosen, Some(node(3)));
}

#[test]
fn a_healthy_current_placement_is_never_moved_for_a_warmer_node() {
    let job = job(PlacementPolicy::DEFAULT);
    let current = probe(advert(4, 5_000, 1 << 40, COLD));
    let warmer = probe(advert(2, 10, 1 << 40, WARM));
    let healthy = Some(CurrentPlacement {
        node: node(4),
        healthy: true,
    });
    let decision = place(&input(&job, healthy, vec![warmer.clone(), current.clone()]));
    assert_eq!(decision.chosen, Some(node(4)));
    assert_eq!(
        decision.candidates[0].verdict,
        Verdict::Eligible {
            rank: vec![
                RankReason::CurrentHealthy,
                RankReason::Load { milli: 5_000 },
                RankReason::Identity,
            ]
        }
    );
    let unhealthy = Some(CurrentPlacement {
        node: node(4),
        healthy: false,
    });
    let decision = place(&input(&job, unhealthy, vec![warmer, current]));
    assert_eq!(
        decision.chosen,
        Some(node(2)),
        "an unhealthy current wins nothing"
    );
}

#[test]
fn no_eligible_node_parks_the_submit_with_every_exclusion() {
    let job = job(PlacementPolicy {
        platform: Some(macos()),
        disk_bytes: 4 << 30,
        pin: None,
    });
    let mut linux = advert(1, 100, 1 << 40, COLD);
    linux.platform = Platform {
        os: "linux".into(),
        arch: "x86_64".into(),
    };
    linux.harnesses.clear();
    linux.layout.home = AbsPath::parse("/home/me").unwrap();
    let mut poor = probe(advert(2, 100, 1 << 30, COLD));
    poor.secrets_unresolved = vec![SecretName::parse("API_TOKEN").unwrap()];
    let silent = Probe {
        node: node(3),
        advert: None,
        secrets_unresolved: Vec::new(),
        probe_ms: 5_000,
    };
    let decision = place(&input(&job, None, vec![probe(linux), poor, silent]));
    assert_eq!(decision.chosen, None);
    assert_eq!(
        decision.candidates.len(),
        3,
        "every probe is in the decision"
    );
    let linux = reasons(&decision, 1);
    assert!(matches!(linux[0], Exclusion::Platform { .. }), "{linux:?}");
    assert!(
        matches!(linux[1], Exclusion::HarnessMissing { .. }),
        "{linux:?}"
    );
    assert!(matches!(linux[2], Exclusion::Layout { .. }), "{linux:?}");
    assert_eq!(
        reasons(&decision, 2),
        vec![
            Exclusion::Secret {
                name: SecretName::parse("API_TOKEN").unwrap()
            },
            Exclusion::Disk {
                need: 4 << 30,
                free: 1 << 30
            },
        ]
    );
    assert_eq!(
        reasons(&decision, 3),
        vec![Exclusion::NoAnswer { within_ms: 5_000 }]
    );
}

#[test]
fn every_placement_requires_fresh_matching_platform_evidence() {
    let job = job(PlacementPolicy {
        platform: Some(macos()),
        ..PlacementPolicy::DEFAULT
    });
    let mut wrong_os = advert(1, 0, 1 << 40, WARM);
    wrong_os.platform.os = "linux".into();
    let mut missing = advert(2, 0, 1 << 40, WARM);
    missing.platform.arch.clear();
    let mut stale = advert(3, 0, 1 << 40, WARM);
    stale.measured_at_ms -= u64::from(fabric_core::managed::placement::PROBE_BOUND_MS) + 1;
    let mut ask = input(
        &job,
        None,
        vec![probe(wrong_os), probe(missing), probe(stale)],
    );
    for kind in [
        PlacementKind::Initial,
        PlacementKind::PlannedHandoff,
        PlacementKind::Failover,
    ] {
        ask.kind = kind;
        let decision = place(&ask);
        assert_eq!(decision.chosen, None);
        for n in [1, 2] {
            assert!(matches!(
                reasons(&decision, n).as_slice(),
                [Exclusion::Platform { .. }]
            ));
        }
        assert!(matches!(
            reasons(&decision, 3).as_slice(),
            [Exclusion::Stale { .. }]
        ));
        ask.candidates.push(probe(advert(4, 500, 1 << 40, COLD)));
        assert_eq!(place(&ask).chosen, Some(node(4)));
        ask.candidates.pop();
    }
}

#[test]
fn a_pin_to_an_ineligible_node_parks_naming_the_pin() {
    let job = job(PlacementPolicy {
        pin: Some(node(8)),
        ..PlacementPolicy::DEFAULT
    });
    let fine = probe(advert(1, 10, 1 << 40, WARM));
    let pinned = probe(advert(8, 10, 1 << 20, COLD));
    let decision = place(&input(&job, None, vec![fine, pinned]));
    assert_eq!(decision.chosen, None);
    assert_eq!(
        reasons(&decision, 1),
        vec![Exclusion::Pin { pinned: node(8) }]
    );
    assert!(matches!(reasons(&decision, 8)[0], Exclusion::Disk { .. }));
    // The pinned node, once eligible, is the one chosen whatever the rest offers.
    let decision = place(&input(
        &job,
        None,
        vec![
            probe(advert(1, 10, 1 << 40, WARM)),
            probe(advert(8, 9_000, 1 << 40, COLD)),
        ],
    ));
    assert_eq!(decision.chosen, Some(node(8)));
}

#[test]
fn a_silent_or_stale_node_is_excluded_for_this_placement_only() {
    let job = job(PlacementPolicy::DEFAULT);
    let mut stale = advert(1, 10, 1 << 40, WARM);
    stale.measured_at_ms = NOW - 6_000;
    let fresh = probe(advert(2, 500, 1 << 40, COLD));
    let decision = place(&input(
        &job,
        None,
        vec![probe(stale.clone()), fresh.clone()],
    ));
    assert_eq!(decision.chosen, Some(node(2)));
    assert_eq!(
        reasons(&decision, 1),
        vec![Exclusion::Stale { age_ms: 6_000 }]
    );
    // The next placement reads fresh facts and the node is back.
    stale.measured_at_ms = NOW;
    let decision = place(&input(&job, None, vec![probe(stale), fresh]));
    assert_eq!(decision.chosen, Some(node(1)));
}

#[test]
fn warmth_never_admits_an_incompatible_node() {
    let job = job(PlacementPolicy::DEFAULT);
    let mut warm = advert(1, 0, 1 << 40, WARM);
    warm.layout.root = AbsPath::parse("/elsewhere").unwrap();
    let cold = probe(advert(2, 9_999, 1 << 40, COLD));
    let decision = place(&input(&job, None, vec![probe(warm), cold]));
    assert_eq!(decision.chosen, Some(node(2)));
    assert!(matches!(reasons(&decision, 1)[0], Exclusion::Layout { .. }));
    // Without a required layout (no native session allowed) the root does not matter.
    let mut no_layout = input(&job, None, vec![probe(advert(1, 0, 1 << 40, WARM))]);
    no_layout.required_layout = None;
    let mut other = no_layout.candidates[0].advert.clone().unwrap();
    other.layout.root = AbsPath::parse("/elsewhere").unwrap();
    no_layout.candidates[0].advert = Some(other);
    assert_eq!(place(&no_layout).chosen, Some(node(1)));
}

fn arbitrary_probe() -> impl Strategy<Value = Probe> {
    (
        1..=16_u8,
        any::<bool>(),
        any::<u32>(),
        any::<u64>(),
        any::<bool>(),
        any::<bool>(),
        0..=10_000_u64,
        any::<bool>(),
    )
        .prop_map(
            |(n, answers, load, free, chain, workspace, age, secret)| Probe {
                node: node(n),
                advert: answers.then(|| {
                    let mut a = advert(
                        n,
                        load,
                        free,
                        Warmth {
                            bundle_chain: chain,
                            workspace,
                        },
                    );
                    a.measured_at_ms = NOW - age;
                    a
                }),
                secrets_unresolved: if secret {
                    vec![SecretName::parse("S").unwrap()]
                } else {
                    Vec::new()
                },
                probe_ms: 1,
            },
        )
}

#[test]
fn advisory_and_ranked_placement_both_limit_probes_before_deduplication() {
    use fabric_core::managed::place::eligible_nodes;
    use fabric_core::managed::placement::MAX_CANDIDATES;
    let job = job(PlacementPolicy::DEFAULT);
    let mut probes = vec![probe(advert(1, 1, 0, COLD)); MAX_CANDIDATES];
    probes.push(probe(advert(2, 0, 1 << 40, WARM)));
    let request = input(&job, None, probes);
    assert!(eligible_nodes(&request, None).is_empty());
    assert_eq!(place(&request).chosen, None);
}

proptest! {
    #[test]
    fn advisory_eligibility_matches_full_placement(
        probes in proptest::collection::vec(arbitrary_probe(), 0..70),
        strict_price in any::<bool>(),
        failover in any::<bool>(),
        pin in prop::option::of(1..=16_u8),
    ) {
        use fabric_core::managed::place::{Routing, RunnerRoute, eligible_nodes, place_with_routing};
        use std::collections::BTreeMap;
        let job = job(PlacementPolicy {
            pin: pin.map(node),
            ..PlacementPolicy::DEFAULT
        });
        let lost = CurrentPlacement { node: node(1), healthy: false };
        let mut request = input(&job, failover.then_some(lost), probes);
        if failover {
            request.kind = PlacementKind::Failover;
        }
        let routing = Routing {
            strict_price,
            runners: (1..=12).map(|id| (node(id), RunnerRoute {
                estimated_cost_microusd: (id % 2 != 0).then_some(0),
                ..RunnerRoute::default()
            })).collect(),
        };
        for policy in [None, Some(&routing)] {
            let ranked = place_with_routing(&request, None, &BTreeMap::new(), policy, &BTreeMap::new());
            let mut expected: Vec<_> = ranked.candidates.iter()
                .filter(|candidate| matches!(candidate.verdict, Verdict::Eligible { .. }))
                .map(|candidate| candidate.node)
                .collect();
            let mut actual = eligible_nodes(&request, policy);
            expected.sort_unstable();
            actual.sort_unstable();
            prop_assert_eq!(actual, expected);
        }
    }

    /// The decision is a function of the set of probes, not their order:
    /// the chosen node, the eligible ranking and every verdict are the
    /// same under any permutation, and a chosen node is always the first
    /// eligible one.
    #[test]
    fn place_is_a_pure_function_of_its_input(
        drawn in proptest::collection::vec(arbitrary_probe(), 0..12),
        shuffle in any::<prop::sample::Index>(),
    ) {
        // One probe per node, as a placement round makes them.
        let mut probes: Vec<Probe> = Vec::new();
        for probe in drawn {
            if !probes.iter().any(|p| p.node == probe.node) {
                probes.push(probe);
            }
        }
        let job = job(PlacementPolicy::DEFAULT);
        let first = place(&input(&job, None, probes.clone()));
        prop_assert_eq!(&first, &place(&input(&job, None, probes.clone())));
        let mut rotated = probes.clone();
        if !rotated.is_empty() {
            let by = shuffle.index(rotated.len());
            rotated.rotate_left(by);
        }
        let second = place(&input(&job, None, rotated));
        prop_assert_eq!(first.chosen, second.chosen);
        let eligible = |d: &fabric_core::managed::PlacementDecision| -> Vec<NodeId> {
            d.candidates
                .iter()
                .filter(|c| matches!(c.verdict, Verdict::Eligible { .. }))
                .map(|c| c.node)
                .collect()
        };
        prop_assert_eq!(eligible(&first), eligible(&second));
        prop_assert_eq!(first.chosen, eligible(&first).first().copied());
        for candidate in &first.candidates {
            let same = second.candidates.iter().find(|c| c.node == candidate.node).unwrap();
            prop_assert_eq!(&candidate.verdict, &same.verdict);
            if let Verdict::Excluded { reasons } = &candidate.verdict {
                prop_assert!(!reasons.is_empty());
            }
        }
    }
}

/// The rank keys on the node the probe authenticated, never on the id the
/// advert claims: a peer that advertises another node's id neither takes
/// that node's current healthy rank nor its place in the identity order.
#[test]
fn the_rank_keys_on_the_probed_node_not_the_advertised_one() {
    let job = job(PlacementPolicy::DEFAULT);
    let honest = probe(advert(4, 5_000, 1 << 40, COLD));
    // Node 3 answers with node 4's id and a lower load.
    let mut claim = advert(4, 10, 1 << 40, COLD);
    claim.node = node(4);
    let liar = Probe {
        node: node(3),
        ..probe(claim)
    };
    let healthy = Some(CurrentPlacement {
        node: node(4),
        healthy: true,
    });
    let decision = place(&input(&job, healthy, vec![liar.clone(), honest.clone()]));
    assert_eq!(decision.chosen, Some(node(4)));
    let rank_of = |n: u8| match &decision
        .candidates
        .iter()
        .find(|c| c.node == node(n))
        .unwrap()
        .verdict
    {
        Verdict::Eligible { rank } => rank.clone(),
        Verdict::Excluded { .. } => Vec::new(),
    };
    assert!(!rank_of(3).contains(&RankReason::CurrentHealthy));
    // Two nodes alike but for the claimed id: the identity tiebreak is the
    // probed one, so node 3 sorts before node 5 whatever 3 claims.
    let five = probe(advert(5, 10, 1 << 40, COLD));
    let mut claim = advert(9, 10, 1 << 40, COLD);
    claim.node = node(9);
    let three = Probe {
        node: node(3),
        ..probe(claim)
    };
    let decision = place(&input(&job, None, vec![five, three]));
    assert_eq!(decision.chosen, Some(node(3)));
}

/// A failover never chooses the node of the attempt it replaces, however
/// well that node answers and ranks: the attempt may still run there
/// (ADR 0028). Any other placement kind keeps the M5 rank.
#[test]
fn a_failover_excludes_the_unavailable_node_whatever_it_offers() {
    let job = job(PlacementPolicy::DEFAULT);
    let lost = CurrentPlacement {
        node: node(1),
        healthy: false,
    };
    let best = probe(advert(1, 10, 1 << 40, WARM));
    let other = probe(advert(2, 9_000, 1 << 40, COLD));
    let mut failover = input(&job, Some(lost), vec![best.clone(), other.clone()]);
    failover.kind = PlacementKind::Failover;
    let decision = place(&failover);
    assert_eq!(decision.chosen, Some(node(2)));
    assert_eq!(reasons(&decision, 1), vec![Exclusion::Unavailable]);
    // Alone, the lost node parks the failover.
    failover.candidates = vec![best.clone()];
    assert_eq!(place(&failover).chosen, None);
    // A planned handoff from the same node may stay there.
    let mut handoff = input(&job, Some(lost), vec![best, other]);
    handoff.kind = PlacementKind::PlannedHandoff;
    assert_eq!(place(&handoff).chosen, Some(node(1)));
}

#[test]
fn locality_trades_load_for_bytes_without_overriding_eligibility_or_current() {
    use fabric_core::managed::place::{Locality, place_with_locality};
    let job = job(PlacementPolicy::DEFAULT);
    let cold = probe(advert(1, 0, 1 << 40, COLD));
    let busy = probe(advert(2, 2000, 1 << 40, WARM));
    let ineligible = probe(advert(3, 0, 0, WARM));
    let unknown = probe(advert(4, u32::MAX, 1 << 40, WARM));
    let mut request = input(&job, None, vec![busy, cold, ineligible, unknown]);
    let plan = |request: &PlacementInput<'_>, bytes| {
        place_with_locality(
            request,
            Some(Locality {
                cold_bytes: bytes,
                transfer_mib_per_second: 10_u32.try_into().unwrap(),
                load_unit_ms: 500_u32.try_into().unwrap(),
            }),
        )
    };
    assert_eq!(place(&request), place_with_locality(&request, None));
    assert_eq!(place(&request).chosen, Some(node(2)));
    let small = plan(&request, 1 << 20);
    assert_eq!(small.chosen, Some(node(1)));
    assert!(
        matches!(&small.candidates[0].verdict, Verdict::Eligible { rank }
        if rank[0] == (RankReason::Locality { transfer_ms: 100, load_ms: Some(0) }))
    );
    assert_eq!(small.candidates[2].node, node(4));
    assert!(!reasons(&small, 3).is_empty());
    request.candidates.reverse();
    assert_eq!(plan(&request, 1 << 20), small);
    assert_eq!(
        plan(&request, 10 << 20).chosen,
        Some(node(2)),
        "warm wins tie"
    );
    assert_eq!(plan(&request, u64::MAX).chosen, Some(node(2)));
    request.current = Some(CurrentPlacement {
        node: node(1),
        healthy: true,
    });
    assert_eq!(plan(&request, u64::MAX).chosen, Some(node(1)));
}

#[test]
fn locality_rates_follow_authenticated_runners_and_cannot_relax_filters() {
    use fabric_core::managed::place::{Locality, place_with_locality, place_with_runner_rates};
    use std::collections::BTreeMap;
    let job = job(PlacementPolicy::DEFAULT);
    // Node 1 claims node 2's identity, but only the true node 2 has a fast link.
    let slow = Probe {
        node: node(1),
        ..probe(advert(2, 0, 1 << 40, COLD))
    };
    let fast = probe(advert(2, 1000, 1 << 40, COLD));
    let excluded = probe(advert(3, 0, 0, COLD));
    let mut request = input(&job, None, vec![slow, fast, excluded]);
    let model = Locality {
        cold_bytes: 10 << 20,
        transfer_mib_per_second: 5_u32.try_into().unwrap(),
        load_unit_ms: 500_u32.try_into().unwrap(),
    };
    let rates = BTreeMap::from([
        (node(2), 100_u32.try_into().unwrap()),
        (node(3), 1000_u32.try_into().unwrap()),
    ]);
    assert_eq!(
        place_with_runner_rates(&request, None, &rates),
        place(&request)
    );
    assert_eq!(
        place_with_locality(&request, Some(model)).chosen,
        Some(node(1))
    );
    let choose =
        |request: &PlacementInput<'_>| place_with_runner_rates(request, Some(model), &rates);
    let actual = choose(&request);
    assert_eq!(actual.chosen, Some(node(2)));
    assert!(
        matches!(&actual.candidates[0].verdict, Verdict::Eligible {rank}
        if rank[0] == (RankReason::Locality {transfer_ms:100, load_ms:Some(500)}))
    );
    assert!(
        matches!(&actual.candidates[1].verdict, Verdict::Eligible {rank}
        if rank[0] == (RankReason::Locality {transfer_ms:2000, load_ms:Some(0)}))
    );
    assert!(!reasons(&actual, 3).is_empty());
    request.candidates.reverse();
    assert_eq!(choose(&request), actual);
    request.current = Some(CurrentPlacement {
        node: node(1),
        healthy: true,
    });
    assert_eq!(choose(&request).chosen, Some(node(1)));
    request.current = None;
    request.candidates.push(probe(advert(4, 0, 1 << 40, WARM)));
    assert_eq!(choose(&request).chosen, Some(node(4)));
}

#[test]
fn routing_estimates_are_scoped_to_identity_and_subordinate_to_requirements() {
    use fabric_core::managed::place::{Routing, RunnerRoute, place_with_routing};
    use std::collections::BTreeMap;
    let route = |startup_ms, price, scarce| RunnerRoute {
        startup_ms,
        wait_ms: 5,
        estimated_cost_microusd: Some(price),
        scarce,
    };
    let mut policy = Routing {
        strict_price: true,
        runners: BTreeMap::from([
            (node(1), route(0, 0, true)),
            (node(2), route(0, 9, false)),
            (node(3), route(0, 4, false)),
            (node(4), route(500, 0, false)),
            (node(5), route(0, 0, false)),
        ]),
    };
    let mut job = job(PlacementPolicy::DEFAULT);
    let candidates = (1..=6)
        .map(|id| {
            let mut p = probe(advert(id, 0, if id == 5 { 0 } else { 1 << 40 }, COLD));
            if id == 6 {
                p.advert.as_mut().unwrap().node = node(1);
            }
            p
        })
        .collect::<Vec<_>>();
    let choose = |policy: &Routing, job: &ManagedJob, candidates: Vec<Probe>| {
        place_with_routing(
            &input(job, None, candidates),
            None,
            &BTreeMap::new(),
            Some(policy),
            &BTreeMap::new(),
        )
    };
    let first = choose(&policy, &job, candidates.clone());
    assert_eq!(first.chosen, Some(node(3)));
    assert_eq!(reasons(&first, 6), vec![Exclusion::UnknownPrice]);
    assert!(matches!(reasons(&first, 5)[..], [Exclusion::Disk { .. }]));
    let mut reversed = candidates.clone();
    reversed.reverse();
    assert_eq!(choose(&policy, &job, reversed).chosen, first.chosen);
    let mut overflow = vec![node(6), node(4), node(2), node(3), node(1)];
    policy.order_overflow(&mut overflow);
    assert_eq!(overflow, vec![node(3), node(2), node(1), node(4)]);
    job.policy.placement.pin = Some(node(1));
    assert_eq!(
        choose(&policy, &job, candidates.clone()).chosen,
        Some(node(1))
    );
    job.policy.placement.pin = Some(node(6));
    assert_eq!(choose(&policy, &job, candidates.clone()).chosen, None);
    policy.strict_price = false;
    let unpriced = choose(&policy, &job, candidates);
    assert!(
        matches!(&unpriced.candidates[0].verdict,Verdict::Eligible{rank}
        if matches!(rank[0],RankReason::Routing{estimated_cost_microusd:None,..}))
    );
}

#[test]
fn routing_reuses_slots_with_headroom_and_prefers_lower_fraction() {
    use fabric_core::managed::place::{Locality, Routing, SlotUsage, place_with_routing};
    let job = job(PlacementPolicy::DEFAULT);
    let make = |n, load| probe(advert(n, load, 1 << 40, COLD));
    let request = input(
        &job,
        None,
        vec![make(1, 0), make(2, 100), make(3, 250), make(4, 0)],
    );
    let policy = Routing::default();
    let mut slots = SlotUsage::from([
        (node(1), (0, 2_u16.try_into().unwrap())),
        (node(2), (1, 2_u16.try_into().unwrap())),
        (node(3), (2, 8_u16.try_into().unwrap())),
        (node(4), (1, 1_u16.try_into().unwrap())),
    ]);
    let choose = |usage: &SlotUsage, model| {
        place_with_routing(
            &request,
            model,
            &std::collections::BTreeMap::new(),
            Some(&policy),
            usage,
        )
    };
    let decision = choose(&slots, None);
    assert_eq!(decision.chosen, Some(node(3)));
    assert!(
        matches!(&decision.candidates[0].verdict, Verdict::Eligible{rank}
        if matches!(rank[0], RankReason::Routing { slots:Some((2,8)),.. }))
    );
    let model = Locality {
        cold_bytes: 0,
        transfer_mib_per_second: 5_u32.try_into().unwrap(),
        load_unit_ms: 500_u32.try_into().unwrap(),
    };
    assert_eq!(choose(&slots, Some(model)).chosen, Some(node(1)));
    slots.insert(node(3), (8, 8_u16.try_into().unwrap()));
    assert_eq!(choose(&slots, None).chosen, Some(node(2)));
    slots.insert(node(2), (2, 2_u16.try_into().unwrap()));
    assert_eq!(choose(&slots, None).chosen, Some(node(1)));
}

/// Without an operator's routing the node that runs fewer jobs wins before
/// warmth and load, so a batch does not pile up on the machine that has the
/// project. A healthy current placement still stays, and routing keeps its
/// own order.
#[test]
fn a_busy_node_yields_to_an_idle_one_however_warm_it_is() {
    use fabric_core::managed::place::{Routing, Running, place_with_running};
    use std::collections::BTreeMap;
    let job = job(PlacementPolicy::DEFAULT);
    let warm = probe(advert(1, 0, 1 << 40, WARM));
    let cold = probe(advert(2, 9_000, 1 << 40, COLD));
    let mut request = input(&job, None, vec![warm, cold]);
    let none = BTreeMap::new();
    let priced = Routing::default();
    let choose = |request: &PlacementInput<'_>, routing, running: &Running| {
        place_with_running(request, None, &none, routing, &BTreeMap::new(), running)
    };
    let busy = Running::from([(node(1), 1), (node(2), 0)]);
    assert_eq!(
        choose(&request, None, &Running::new()).chosen,
        Some(node(1))
    );
    let spread = choose(&request, None, &busy);
    assert_eq!(spread.chosen, Some(node(2)));
    let level = Running::from([(node(1), 1), (node(2), 1)]);
    assert_eq!(choose(&request, None, &level).chosen, Some(node(1)));
    assert_eq!(choose(&request, Some(&priced), &busy).chosen, Some(node(1)));
    request.current = Some(CurrentPlacement {
        node: node(1),
        healthy: true,
    });
    assert_eq!(choose(&request, None, &busy).chosen, Some(node(1)));
}

/// An installed harness that cannot run a turn is excluded with its own
/// reason, and only for a job that needs it.
#[test]
fn an_unready_harness_excludes_with_its_reason() {
    let job = job(PlacementPolicy::DEFAULT);
    let until_ms = NOW + 60_000;
    let unready = |n, kind, state| {
        let mut advert = advert(n, 0, 1 << 40, WARM);
        advert.harnesses.clear();
        advert.unready = vec![(kind, state)];
        probe(advert)
    };
    let decision = place(&input(
        &job,
        None,
        vec![
            unready(1, HarnessKind::Codex, Unready::SignedOut),
            unready(2, HarnessKind::Codex, Unready::Limited { until_ms }),
            unready(3, HarnessKind::ClaudeCode, Unready::SignedOut),
            probe(advert(4, 9_000, 1 << 40, COLD)),
        ],
    ));
    assert_eq!(decision.chosen, Some(node(4)));
    let kind = HarnessKind::Codex;
    assert_eq!(
        reasons(&decision, 1),
        [Exclusion::HarnessSignedOut { kind: kind.clone() }]
    );
    assert_eq!(
        reasons(&decision, 2),
        [Exclusion::HarnessLimited {
            kind: kind.clone(),
            until_ms
        }]
    );
    assert_eq!(reasons(&decision, 3), [Exclusion::HarnessMissing { kind }]);
}

/// A journal keeps a decision as postcard, which names a reason by its
/// place in the enum: a new reason goes at the end, so old rows read as
/// they were written.
#[test]
fn an_exclusion_keeps_its_place_in_the_journal() {
    let missing = HarnessKind::Codex;
    let kind = missing.clone();
    for (place, reason) in [
        (3, Exclusion::HarnessMissing { kind: missing }),
        (9, Exclusion::Unavailable),
        (14, Exclusion::UnknownPrice),
        (15, Exclusion::HarnessSignedOut { kind: kind.clone() }),
        (16, Exclusion::HarnessLimited { kind, until_ms: 7 }),
    ] {
        let bytes = postcard::to_stdvec(&reason).unwrap();
        assert_eq!(bytes[0], place, "{reason:?}");
        assert_eq!(postcard::from_bytes::<Exclusion>(&bytes).unwrap(), reason);
    }
}
