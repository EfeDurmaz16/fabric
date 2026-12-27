//! The placement function (ADR 0026): hard filters, then a deterministic
//! rank of what is left.
//!
//! Invariant: `place` is a pure function of its input. The same probes in
//! any order give the same decision: every node is judged on its own
//! facts alone, the eligible set is ordered by a total key whose last part
//! is the node's identity, and the excluded set keeps the order it was
//! probed in. No warmth, load or pin ever admits a node a filter excluded;
//! a rank reason is only ever given to a node that passed every filter.

use std::collections::BTreeMap;
use std::num::{NonZeroU16, NonZeroU32};

use super::placement::{
    Candidate, CurrentPlacement, Exclusion, MAX_CANDIDATES, NodeAdvert, PROBE_BOUND_MS,
    PlacementDecision, PlacementInput, PlacementKind, Probe, RankReason, Verdict,
};
use super::readiness::Unready;
use crate::harness::HarnessKind;
use crate::id::NodeId;

/// Decides a placement from fresh probes: every exclusion of every node is
/// listed, and a failover excludes the node of the attempt it replaces
/// (`current`, not healthy) whatever that node answers; the eligible nodes are ranked by the current healthy placement,
/// then the fewest running jobs when the authority sampled them, then the
/// bundle chain, then the workspace, then the lowest 1-minute
/// load, then the node identity; the first wins. With no eligible node
/// `chosen` is `None` and the job is parked.
#[must_use]
pub fn place(input: &PlacementInput<'_>) -> PlacementDecision {
    place_with_locality(input, None)
}

/// Authority-local calibration and payload for one placement. A missing
/// snapshot estimate leaves the default ordering intact.
#[derive(Clone, Copy, Debug)]
pub struct Locality {
    /// Compressed object bytes across the complete bundle chain.
    pub cold_bytes: u64,
    /// Operator estimate of effective payload bandwidth in MiB per second.
    pub transfer_mib_per_second: NonZeroU32,
    /// Operator weight in milliseconds per unit of one-minute load.
    pub load_unit_ms: NonZeroU32,
}

#[derive(Clone, Copy)]
struct Estimate {
    transfer_ms: u64,
    load_ms: Option<u64>,
}

impl Estimate {
    fn total(self) -> u64 {
        self.load_ms
            .map_or(u64::MAX, |ms| ms.saturating_add(self.transfer_ms))
    }
}

impl Locality {
    fn estimate(self, advert: &NodeAdvert) -> Estimate {
        let bytes = if advert.warmth.bundle_chain {
            0
        } else {
            self.cold_bytes
        };
        let rate = u128::from(self.transfer_mib_per_second.get()) << 20;
        let transfer = (u128::from(bytes) * 1000).div_ceil(rate);
        let load = advert.capacity.load_1m_milli;
        let penalty = (load != u32::MAX)
            .then(|| (u64::from(load) * u64::from(self.load_unit_ms.get())).div_ceil(1000));
        Estimate {
            transfer_ms: u64::try_from(transfer).unwrap_or(u64::MAX),
            load_ms: penalty,
        }
    }
}

/// Apply hard requirements and healthy current preference before an optional
/// transfer plus load estimate. Equal estimates keep the usual tiebreakers.
#[must_use]
pub fn place_with_locality(
    input: &PlacementInput<'_>,
    locality: Option<Locality>,
) -> PlacementDecision {
    place_with_runner_rates(input, locality, &BTreeMap::new())
}

/// Estimate a snapshot transfer with the authority's calibrated rates for
/// individual paths. Unlisted runners inherit the common payload rate.
/// No rate takes effect when the snapshot size or locality policy is absent.
#[must_use]
pub fn place_with_runner_rates(
    input: &PlacementInput<'_>,
    locality: Option<Locality>,
    rates: &BTreeMap<NodeId, NonZeroU32>,
) -> PlacementDecision {
    place_with_routing(input, locality, rates, None, &BTreeMap::new())
}

/// Operator estimates per attempt. Costs are advisory, not billing limits.
#[derive(Debug, Default, Clone, Copy, serde::Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct RunnerRoute {
    /// Wait before new work can begin.
    pub wait_ms: u32,
    /// Setup delay before the agent is ready.
    pub startup_ms: u32,
    /// Unknown prices are distinct from an explicitly free runner.
    pub estimated_cost_microusd: Option<u64>,
    /// Conserve this runner when alternatives are equally fast.
    pub scarce: bool,
}

/// Optional authority policy, keyed by the authenticated identity.
#[derive(Debug, Default)]
pub struct Routing {
    /// Exclude unpriced runners from ranked placement.
    pub strict_price: bool,
    /// User supplied estimates. Absent nodes have unknown cost.
    pub runners: BTreeMap<NodeId, RunnerRoute>,
}

impl Routing {
    /// Unpriced nodes are forbidden even before a paid provisioning request.
    #[must_use]
    pub fn excludes(&self, node: NodeId) -> bool {
        self.strict_price && self.allowed_profile(node).is_none()
    }

    fn allowed_profile(&self, node: NodeId) -> Option<RunnerRoute> {
        let profile = self.runners.get(&node).copied().unwrap_or_default();
        if self.strict_price && profile.estimated_cost_microusd.is_none() {
            None
        } else {
            Some(profile)
        }
    }

    /// Rank unstarted overflow routes using their declared estimates. Preserve
    /// operator order on ties. Live placement repeats the full eligibility test.
    pub fn order_overflow(&self, candidates: &mut Vec<NodeId>) {
        candidates.retain(|node| !self.excludes(*node));
        candidates.sort_by_key(|node| {
            let r = self.runners.get(node).copied().unwrap_or_default();
            (
                u64::from(r.wait_ms) + u64::from(r.startup_ms),
                RouteKey::of((r, None)),
            )
        });
    }
}

/// Occupied grant counts and configured limits sampled by the authority.
pub type SlotUsage = BTreeMap<NodeId, (u64, NonZeroU16)>;

// A prefix miss proves this identity is new. On a hit, check the full
// authenticated identity. The first probe wins, including a silent one.
fn unique_probes(probes: &[Probe]) -> impl Iterator<Item = &Probe> {
    let mut seen_prefix = [false; 256];
    probes
        .iter()
        .take(MAX_CANDIDATES)
        .enumerate()
        .filter_map(move |(i, probe)| {
            let prefix = usize::from(probe.node.to_bytes()[0]);
            if seen_prefix[prefix] && probes[..i].iter().any(|p| p.node == probe.node) {
                return None;
            }
            seen_prefix[prefix] = true;
            Some(probe)
        })
}

/// Unranked candidates that pass the same hard filters as live placement.
/// Use only to decide whether to probe additional peers. An eligible node
/// still requires an idle check and an authoritative grant before launch.
#[must_use]
pub fn eligible_nodes(input: &PlacementInput<'_>, routing: Option<&Routing>) -> Vec<NodeId> {
    unique_probes(&input.candidates)
        .filter(|probe| {
            !routing.is_some_and(|policy| policy.excludes(probe.node))
                && passes_requirements(input, probe, None)
        })
        .map(|probe| probe.node)
        .collect()
}

/// Rank live candidates. Slot counts are hints, never authorization for a grant.
#[must_use]
pub fn place_with_routing(
    input: &PlacementInput<'_>,
    locality: Option<Locality>,
    rates: &BTreeMap<NodeId, NonZeroU32>,
    routing: Option<&Routing>,
    usage: &SlotUsage,
) -> PlacementDecision {
    place_with_running(input, locality, rates, routing, usage, &BTreeMap::new())
}

/// The jobs that hold a grant on each node, sampled by the authority.
pub type Running = BTreeMap<NodeId, u64>;

/// Rank live candidates and spread work: without an operator's routing, the
/// node that runs fewer jobs wins before warmth, load and identity. A node
/// that is not in `running` counts as idle.
#[must_use]
pub fn place_with_running(
    input: &PlacementInput<'_>,
    locality: Option<Locality>,
    rates: &BTreeMap<NodeId, NonZeroU32>,
    routing: Option<&Routing>,
    usage: &SlotUsage,
    running: &Running,
) -> PlacementDecision {
    let mut eligible: Vec<(Key, Candidate)> = Vec::new();
    let mut excluded: Vec<Candidate> = Vec::new();
    for probe in unique_probes(&input.candidates) {
        let mut reasons = Vec::new();
        passes_requirements(input, probe, Some(&mut reasons));
        let profile = routing.and_then(|policy| {
            if !policy.strict_price && !reasons.is_empty() {
                return None;
            }
            let allowed = policy.allowed_profile(probe.node);
            if allowed.is_none() {
                reasons.push(Exclusion::UnknownPrice);
            }
            allowed
        });
        if reasons.is_empty() {
            // Only an answered probe can pass the hard filters.
            if let Some(advert) = &probe.advert {
                let cost = locality.map(|mut model| {
                    // Use the authenticated peer, never the identity in the advert.
                    if let Some(rate) = rates.get(&probe.node) {
                        model.transfer_mib_per_second = *rate;
                    }
                    model.estimate(advert)
                });
                let route = profile.map(|profile| (profile, usage.get(&probe.node).copied()));
                let jobs = match routing {
                    Some(_) => 0,
                    None => running.get(&probe.node).copied().unwrap_or(0),
                };
                let key = Key::of(input.current, probe.node, advert, cost, route, jobs);
                eligible.push((
                    key,
                    Candidate {
                        node: probe.node,
                        verdict: Verdict::Eligible {
                            rank: key.reasons(cost, route),
                        },
                    },
                ));
            }
        } else {
            excluded.push(Candidate {
                node: probe.node,
                verdict: Verdict::Excluded { reasons },
            });
        }
    }
    // The authenticated identity makes each key unique.
    eligible.sort_unstable_by_key(|(key, _)| *key);
    let chosen = eligible.first().map(|(_, c)| c.node);
    let mut candidates: Vec<Candidate> = eligible.into_iter().map(|(_, c)| c).collect();
    candidates.extend(excluded);
    PlacementDecision {
        kind: input.kind,
        decided_at_ms: input.now_ms,
        candidates,
        chosen,
    }
}

/// Collect every failure for a decision, or stop at the first failure
/// for the advisory check without allocating its diagnostic payload.
fn passes_requirements(
    input: &PlacementInput<'_>,
    probe: &Probe,
    mut reasons: Option<&mut Vec<Exclusion>>,
) -> bool {
    macro_rules! exclude {
        ($reason:expr) => {
            if let Some(out) = &mut reasons {
                out.push($reason);
            } else {
                return false;
            }
        };
    }
    let Some(advert) = &probe.advert else {
        // A silent probe has exactly one requirement failure. A first
        // push would reserve four large Exclusion values for every miss.
        if let Some(out) = reasons {
            *out = vec![Exclusion::NoAnswer {
                within_ms: PROBE_BOUND_MS,
            }];
        }
        return false;
    };
    let age_ms = input.now_ms.saturating_sub(advert.measured_at_ms);
    if age_ms > u64::from(PROBE_BOUND_MS) {
        exclude!(Exclusion::Stale { age_ms });
    }
    let policy = &input.job.policy.placement;
    if let Some(need) = &policy.platform
        && *need != advert.platform
    {
        exclude!(Exclusion::Platform {
            need: need.clone(),
            have: advert.platform.clone(),
        });
    }
    let harness = &input.job.intent.harness;
    if !advert
        .harnesses
        .iter()
        .any(|have| same_harness(&have.kind, harness))
    {
        let unready = advert
            .unready
            .iter()
            .find(|(kind, _)| same_harness(kind, harness));
        let kind = harness.clone();
        exclude!(match unready {
            None => Exclusion::HarnessMissing { kind },
            Some((_, Unready::SignedOut)) => Exclusion::HarnessSignedOut { kind },
            Some((_, Unready::Limited { until_ms })) => Exclusion::HarnessLimited {
                kind,
                until_ms: *until_ms,
            },
        });
    }
    if let Some(need) = &input.required_layout
        && *need != advert.layout
    {
        exclude!(Exclusion::Layout {
            need: need.clone(),
            have: advert.layout.clone(),
        });
    }
    for name in &probe.secrets_unresolved {
        exclude!(Exclusion::Secret { name: name.clone() });
    }
    if advert.capacity.free_disk_bytes < policy.disk_bytes {
        exclude!(Exclusion::Disk {
            need: policy.disk_bytes,
            free: advert.capacity.free_disk_bytes,
        });
    }
    if let Some(pinned) = policy.pin
        && pinned != probe.node
    {
        exclude!(Exclusion::Pin { pinned });
    }
    if input.kind == PlacementKind::Failover
        && input
            .current
            .is_some_and(|c| !c.healthy && c.node == probe.node)
    {
        exclude!(Exclusion::Unavailable);
    }
    reasons.is_none_or(|out| out.is_empty())
}

/// Whether an installed harness is the one a job runs under: the same
/// adapter, and for an ACP agent the same program; the arguments are the
/// job's, not the installation's.
fn same_harness(have: &HarnessKind, need: &HarnessKind) -> bool {
    match (have, need) {
        (HarnessKind::ClaudeCode, HarnessKind::ClaudeCode)
        | (HarnessKind::Codex, HarnessKind::Codex) => true,
        (HarnessKind::Acp { program: a, .. }, HarnessKind::Acp { program: b, .. }) => a == b,
        _ => false,
    }
}

type Route = (RunnerRoute, Option<(u64, NonZeroU16)>);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RouteKey {
    scarce: bool,
    unpriced: bool,
    price: u64,
    idle_or_unmeasured: bool,
    pressure: u64,
}

impl RouteKey {
    fn of((profile, slots): Route) -> Self {
        let active = slots.filter(|(used, limit)| *used > 0 && *used < u64::from(limit.get()));
        Self {
            scarce: profile.scarce,
            unpriced: profile.estimated_cost_microusd.is_none(),
            price: profile.estimated_cost_microusd.unwrap_or_default(),
            idle_or_unmeasured: active.is_none(),
            // Fractions with u16 denominators differ by at least 1 / 65535².
            pressure: active.map_or(0, |(used, limit)| (used << 32) / u64::from(limit.get())),
        }
    }
}

/// The total order of the eligible set, lowest first. Booleans are stored
/// inverted so that `true` sorts first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    not_current_healthy: bool,
    // Reserve the higher bucket for occupied runners so an idle one can win.
    delay: (bool, u64),
    route: Option<RouteKey>,
    running: u64,
    no_bundle_chain: bool,
    no_workspace: bool,
    load_1m_milli: u32,
    node: crate::id::NodeId,
}

impl Key {
    /// The key of `node`'s advert. `node` is the node the probe reached,
    /// the authenticated identity; the id the advert claims is never used,
    /// so a peer that names another node can take neither its current
    /// rank nor its place in the identity order.
    fn of(
        current: Option<CurrentPlacement>,
        node: crate::id::NodeId,
        advert: &NodeAdvert,
        cost: Option<Estimate>,
        route: Option<Route>,
        running: u64,
    ) -> Key {
        let current_healthy = current.is_some_and(|c| c.healthy && c.node == node);
        Key {
            not_current_healthy: !current_healthy,
            delay: (
                route
                    .and_then(|(_, slots)| slots)
                    .is_some_and(|(used, limit)| used >= u64::from(limit.get())),
                cost.map_or(0, Estimate::total).saturating_add(
                    route.map_or(0, |(r, _)| u64::from(r.wait_ms) + u64::from(r.startup_ms)),
                ),
            ),
            route: route.map(RouteKey::of),
            running,
            no_bundle_chain: !advert.warmth.bundle_chain,
            no_workspace: !advert.warmth.workspace,
            load_1m_milli: advert.capacity.load_1m_milli,
            node,
        }
    }

    /// The rank reasons, in the order of weight.
    fn reasons(self, cost: Option<Estimate>, route: Option<Route>) -> Vec<RankReason> {
        let mut out = Vec::with_capacity(6 + usize::from(cost.is_some()));
        if !self.not_current_healthy {
            out.push(RankReason::CurrentHealthy);
        }
        if let Some(Estimate {
            transfer_ms,
            load_ms,
        }) = cost
        {
            out.push(RankReason::Locality {
                transfer_ms,
                load_ms,
            });
        }
        if let Some((r, slots)) = route {
            out.push(RankReason::Routing {
                wait_ms: r.wait_ms,
                startup_ms: r.startup_ms,
                estimated_cost_microusd: r.estimated_cost_microusd,
                scarce: r.scarce,
                slots: slots.map(|(used, limit)| (used, limit.get())),
            });
        }
        if self.running > 0 {
            out.push(RankReason::Running { jobs: self.running });
        }
        if !self.no_bundle_chain {
            out.push(RankReason::BundleChain);
        }
        if !self.no_workspace {
            out.push(RankReason::Workspace);
        }
        out.push(RankReason::Load {
            milli: self.load_1m_milli,
        });
        out.push(RankReason::Identity);
        out
    }
}
