//! Placement among registered nodes (ADR 0026): what this node advertises
//! for a job, how the authority probes candidates within the bound, and
//! the decision the pure `place` function makes from the probes.
//!
//! Invariant: only local initial placement may reuse a version hint for
//! the same freshly checked executable, and a sign-in is reused only as
//! `readiness.rs` says. All other facts are measured now;
//! a short-lived index may defer unlikely peers on unpinned initial
//! placements but never supplies facts to a decision. A silent peer stays
//! in the peer book. A secret is checked on the node that would run the
//! job, by the same two sources the executor's resolver reads, so a node
//! that cannot resolve one is excluded before anything launches.

mod capacity;
pub(crate) mod readiness;
mod versions;

pub(crate) use capacity::CapacityIndex;
pub(crate) use readiness::Readiness;
use versions::Listing;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use fabric_client::api::{PlacementMeasurement, PlacementPlan, PlacementPlanCandidate, Reason};
use fabric_core::BoxFuture;
use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId, SnapshotId};
use fabric_core::managed::place::{Locality, Routing, Running, SlotUsage, place_with_running};
use fabric_core::managed::placement::{
    Candidate, Capacity, CurrentPlacement, Exclusion, HarnessInventory, MAX_CANDIDATES,
    PROBE_BOUND_MS, PathLayout, PlacementInput, PlacementKind, Probe, Verdict, Warmth,
};
use fabric_core::managed::readiness::HarnessState;
use fabric_core::managed::{
    ManagedJob, NodeAdvert, OperationId, PlacementDecision, SecretName, SecretRef, SecretScope,
    SourceBinding, TaskId,
};
use fabric_core::path::AbsPath;
use fabric_core::snapshot::Platform;
use fabric_core::version::HarnessVersion;
use fabric_net::rpc::Advertise;
use fabric_net::wire::{AdvertWire, BoundedList, PlatformText, SecretNameText, VersionText};

use crate::clock::now_ms;
use crate::error::NodeError;
use crate::facade::preview_candidate_wire;
use crate::facts::{NodeFacts, Probes, Tool, find_on_path, name};
use crate::node::Node;
use crate::secrets::LocalResolver;
use crate::transfer::is_complete;

/// The probe bound as a duration.
pub(crate) const PROBE_BOUND: Duration = Duration::from_millis(PROBE_BOUND_MS as u64);

/// The version an ACP agent advertises: the agent reports none, and the
/// known-writer rule does not apply to it, so a found agent is listed as
/// present at this placeholder.
const UNVERSIONED: &str = "0.0.0";

/// What a placement is for, beside the probes: the pure input without
/// candidates, and what the probes ask each node about.
#[derive(Debug, Clone)]
pub(crate) struct PlacementAsk {
    /// The task placed.
    pub(crate) task: TaskId,
    /// Why.
    pub(crate) kind: PlacementKind,
    /// The captured layout a native session needs; `None` when any layout does.
    pub(crate) required_layout: Option<PathLayout>,
    /// Where the live attempt runs, if one does, and whether it is healthy.
    pub(crate) current: Option<CurrentPlacement>,
    /// The snapshot the attempt would start from or continue, for warmth.
    pub(crate) snapshot: Option<SnapshotId>,
    /// A pool runner this specific job and placement operation leased.
    pub(crate) capsule_lease: Option<(NodeId, OperationId)>,
    /// A separately managed, paired spare admitted only for this failover.
    pub(crate) prewarmed_replacement: Option<NodeId>,
    /// The nodes where a turn of this task already met a usage limit. A
    /// failover never asks one again, so a job runs at most once on each.
    pub(crate) tried: Vec<NodeId>,
}

struct RouteEstimate<'a> {
    model: Locality,
    rates: &'a BTreeMap<NodeId, std::num::NonZeroU32>,
}

struct Weights<'a> {
    locality: Option<RouteEstimate<'a>>,
    routing: Option<&'a Routing>,
    slots: SlotUsage,
    running: Running,
}

impl PlacementAsk {
    /// The primary task's initial placement request, if the source uses placement.
    pub(crate) fn initial(job: &ManagedJob) -> Option<Self> {
        let snapshot = match &job.source {
            SourceBinding::Repository { .. } => return None,
            SourceBinding::Snapshot { snapshot } => Some(*snapshot),
            SourceBinding::Git { .. } | SourceBinding::Empty => None,
        };
        Some(Self {
            task: job.primary,
            kind: PlacementKind::Initial,
            required_layout: None,
            current: None,
            snapshot,
            capsule_lease: None,
            prewarmed_replacement: None,
            tried: Vec::new(),
        })
    }

    fn decide(
        &self,
        job: &ManagedJob,
        candidates: Vec<Probe>,
        now_ms: u64,
        weights: Weights<'_>,
    ) -> PlacementDecision {
        // A busy writer may have delayed the advisory slot read. Never
        // extend the original freshness window of a probe to compensate.
        let now_ms = if weights.routing.is_some() {
            now_ms.max(crate::clock::now_ms())
        } else {
            now_ms
        };
        let input = PlacementInput {
            job,
            task: self.task,
            kind: self.kind,
            required_layout: self.required_layout.clone(),
            current: self.current,
            candidates,
            now_ms,
        };
        let empty = BTreeMap::new();
        let (model, rates) = weights
            .locality
            .map_or((None, &empty), |r| (Some(r.model), r.rates));
        place_with_running(
            &input,
            model,
            rates,
            weights.routing,
            &weights.slots,
            &weights.running,
        )
    }
}

#[derive(Clone, Copy)]
enum ProbePeers {
    ExistingSessions,
    DialIfNeeded,
}

type PendingProbe = (NodeId, BoxFuture<'static, Option<AdvertWire>>);

/// A node excluded before it is asked, by a pin or because the job already
/// met a usage limit there, never contributes an advert or a timeout.
struct Round {
    probes: Vec<Probe>,
    decided_at_ms: u64,
    excluded: Vec<Candidate>,
}

/// The secrets of `names` this node cannot resolve now, asked of the
/// executor's own resolver (`secrets::LocalResolver`), which reads anew
/// every call: the environment, else a file under the node's config
/// directory that is this user's alone (ADR 0025).
pub(crate) fn unresolved_secrets(config_dir: &Path, names: &[SecretName]) -> Vec<SecretName> {
    let refs: Vec<SecretRef> = names
        .iter()
        .map(|name| SecretRef {
            name: name.clone(),
            scope: SecretScope::node_any(),
        })
        .collect();
    LocalResolver::open(config_dir).unresolved(&refs)
}

/// The 1-minute load average in thousandths, as the kernel reports it;
/// `u32::MAX` when it cannot be read, so an unmeasurable node ranks last.
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the value is rounded, finite, non-negative and below u32::MAX before the cast"
)]
async fn load_1m_milli() -> u32 {
    let text = if cfg!(target_os = "linux") {
        tokio::fs::read_to_string("/proc/loadavg").await.ok()
    } else {
        let output = tokio::time::timeout(
            Duration::from_secs(1),
            tokio::process::Command::new("sysctl")
                .args(["-n", "vm.loadavg"])
                .output(),
        )
        .await;
        match output {
            Ok(Ok(output)) if output.status.success() => {
                Some(String::from_utf8_lossy(&output.stdout).into_owned())
            }
            _ => None,
        }
    };
    text.as_deref()
        .and_then(|text| {
            text.split_whitespace().find_map(|token| {
                token
                    .trim_matches(|c| c == '{' || c == '}')
                    .parse::<f64>()
                    .ok()
            })
        })
        .filter(|load| load.is_finite() && *load >= 0.0)
        .map_or(u32::MAX, |load| {
            // Thousandths of a load average fit a u32 for any load a node survives.
            let milli = (load * 1000.0).round();
            if milli >= f64::from(u32::MAX) {
                u32::MAX
            } else {
                milli as u32
            }
        })
}

/// The free bytes of the volume that holds `path`.
fn free_disk_bytes(path: &Path) -> u64 {
    rustix::fs::statvfs(path).map_or(0, |stat| stat.f_bavail.saturating_mul(stat.f_frsize))
}

impl Node {
    /// This node's advert for one job, measured now (ADR 0026): what it
    /// answers a peer's `Advertise` and what it enters as a candidate
    /// for its own placements.
    pub(crate) async fn own_advert(&self, ask: &Advertise) -> AdvertWire {
        self.measure_advert(ask, Listing::Asked(&ask.harness)).await
    }

    /// This node's advert with every harness it has installed, for what it
    /// can restore: whether an agent can run a turn is a placement's
    /// question, asked before the job came here.
    pub(crate) async fn installed_advert(&self, ask: &Advertise) -> AdvertWire {
        self.measure_advert(ask, Listing::All).await
    }

    /// The asked agent's sign-in check runs beside its version, so it adds
    /// no wait. Only a local initial placement may use a version hint.
    async fn measure_advert(&self, ask: &Advertise, listing: Listing<'_>) -> AdvertWire {
        let env = self.node_env();
        let initial_local = matches!(listing, Listing::Hinted(_));
        let judged = !matches!(listing, Listing::All)
            && !readiness::own_account(ask.secrets.iter().map(SecretNameText::as_str));
        let inventory = async {
            let (mut inventory, unready) = tokio::join!(
                self.readiness
                    .versions
                    .inventory(&self.cfg.home, &env, listing),
                async {
                    if !judged {
                        return None;
                    }
                    self.readiness
                        .unready(&ask.harness, &self.cfg.home, &env)
                        .await
                }
            );
            if let Some(unready) = unready {
                for (_, version) in inventory.iter_mut().filter(|(k, _)| *k == ask.harness) {
                    *version = VersionText::truncated(&unready.to_string());
                }
            }
            inventory
        };
        let (mut harnesses, early_load) = if initial_local {
            let (inventory, load) = tokio::join!(inventory, load_1m_milli());
            (inventory, Some(load))
        } else {
            (inventory.await, None)
        };
        if let HarnessKind::Acp { program, .. } = &ask.harness
            && find_on_path(program.as_str(), env.path_var()).is_some()
        {
            harnesses.push((ask.harness.clone(), VersionText::truncated(UNVERSIONED)));
        }
        let root = crate::paths::job_root(&self.cfg.home, ask.job);
        let workspace = root.is_dir();
        let bundle_chain = match ask.snapshot {
            Some(snapshot) => is_complete(&self.store, snapshot).await.unwrap_or(false),
            None => false,
        };
        let names: Vec<SecretName> = ask
            .secrets
            .iter()
            .filter_map(|text| SecretName::parse(text.as_str()).ok())
            .collect();
        let unresolved = unresolved_secrets(self.cfg.state.root(), &names);
        let home =
            AbsPath::parse(&self.cfg.home.to_string_lossy()).unwrap_or_else(|_| ask.root.clone());
        let root = AbsPath::parse(&root.to_string_lossy()).unwrap_or_else(|_| ask.root.clone());
        AdvertWire {
            node: self.id,
            os: PlatformText::truncated(std::env::consts::OS),
            arch: PlatformText::truncated(std::env::consts::ARCH),
            harnesses: BoundedList::new(harnesses).unwrap_or_default(),
            home,
            root,
            load_1m_milli: match early_load {
                Some(load) => load,
                None => load_1m_milli().await,
            },
            free_disk_bytes: free_disk_bytes(self.cfg.state.root()),
            bundle_chain,
            workspace,
            measured_at_ms: now_ms(),
            secrets_unresolved: BoundedList::new(
                unresolved
                    .iter()
                    .map(|n| SecretNameText::truncated(n.as_str()))
                    .collect(),
            )
            .unwrap_or_default(),
        }
    }

    /// Probes this node and paired peers for the job in parallel. The preview
    /// can use a kept session but must not dial: registering a new session
    /// writes peer state and starts catch-up.
    async fn probe_candidates(
        self: &Arc<Self>,
        job: &ManagedJob,
        ask: &Advertise,
        peer_scope: ProbePeers,
        placement: &PlacementAsk,
        pin: Option<NodeId>,
    ) -> Round {
        let permits = |candidate| {
            self.capsule_pool.as_ref().is_none_or(|pool| {
                !pool.contains(candidate)
                    || (placement.kind == PlacementKind::Failover
                        && placement.prewarmed_replacement == Some(candidate)
                        && pool.is_prewarmed(candidate))
                    || placement.capsule_lease.is_some_and(|(node, operation)| {
                        candidate == node && pool.owns(node, ask.job, operation)
                    })
            })
        };
        let book = self.peers.snapshot();
        let mut peers: Vec<NodeId> = book
            .iter()
            .map(fabric_net::peers::PeerEntry::node)
            .filter(|peer| permits(*peer))
            .collect();
        peers.sort();
        peers.truncate(MAX_CANDIDATES.saturating_sub(1));
        // Apply the hard pin after lease filtering and the candidate bound.
        // A pin cannot add a peer, bypass the bound or grant access to a pool.
        let mut excluded = Vec::new();
        let mut should_probe = |node| {
            if placement.tried.contains(&node) {
                excluded.push(Candidate {
                    node,
                    verdict: Verdict::Excluded {
                        reasons: vec![Exclusion::Unavailable],
                    },
                });
                return false;
            }
            if let Some(pinned) = pin
                && pinned != node
            {
                excluded.push(Candidate {
                    node,
                    verdict: Verdict::Excluded {
                        reasons: vec![Exclusion::Pin { pinned }],
                    },
                });
                return false;
            }
            true
        };
        let indexed = matches!(peer_scope, ProbePeers::DialIfNeeded)
            && placement.kind == PlacementKind::Initial
            && pin.is_none()
            && placement.capsule_lease.is_none()
            && placement.current.is_none();
        let mut asks: Vec<PendingProbe> = Vec::with_capacity(peers.len() + 1);
        if permits(self.id) && should_probe(self.id) {
            let own = Arc::clone(self);
            let own_ask = ask.clone();
            asks.push((
                self.id,
                Box::pin(async move {
                    let listing = if indexed {
                        Listing::Hinted(&own_ask.harness)
                    } else {
                        Listing::Asked(&own_ask.harness)
                    };
                    Some(own.measure_advert(&own_ask, listing).await)
                }),
            ));
        }
        for peer in peers {
            // As in place(), keep the authority's first observation on self-pair.
            if peer == self.id || !should_probe(peer) {
                continue;
            }
            asks.push((peer, self.peer_probe(peer, ask.clone(), peer_scope)));
        }
        let (probes, decided_at_ms) = if indexed {
            self.indexed_probes(job, placement, &book, asks).await
        } else {
            ProbeWindow::start().run(asks).await
        };
        Round {
            probes,
            decided_at_ms,
            excluded,
        }
    }

    fn peer_probe(
        self: &Arc<Self>,
        peer: NodeId,
        ask: Advertise,
        scope: ProbePeers,
    ) -> BoxFuture<'static, Option<AdvertWire>> {
        let node = Arc::clone(self);
        Box::pin(async move {
            if matches!(scope, ProbePeers::ExistingSessions) {
                let session = node.open_session(peer)?;
                return session.advertise(ask, PROBE_BOUND).await.ok();
            }
            match node
                .call(peer, |session| {
                    let ask = ask.clone();
                    async move { session.advertise(ask, PROBE_BOUND).await }
                })
                .await
            {
                Ok(advert) => Some(advert),
                Err(e) => {
                    tracing::info!(%peer, error = %e, "a peer did not advertise for a placement");
                    None
                }
            }
        })
    }

    /// Read only this authority's catalog. No peer learns a chunk identifier
    /// or answers an additional cache query. Size before probing so slow SQL
    /// cannot extend the lifetime of a fresh advert.
    async fn locality_estimate(&self, ask: &PlacementAsk) -> Option<RouteEstimate<'_>> {
        let config = self.locality.as_ref()?;
        let snapshot = ask.snapshot?;
        let cold_bytes =
            crate::transfer::with_store(&self.store, move |store| Ok(store.cold_bytes(snapshot)?))
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "could not estimate snapshot transfer cost");
                    None
                })?;
        Some(RouteEstimate {
            model: Locality {
                cold_bytes,
                transfer_mib_per_second: config.transfer_mib_per_second,
                load_unit_ms: config.load_unit_ms,
            },
            rates: &config.runner_mib_per_second,
        })
    }

    async fn weights<'a>(
        &'a self,
        locality: Option<RouteEstimate<'a>>,
        round: &Round,
        batch: Option<&mut crate::dispatch::batch::Slots>,
    ) -> Weights<'a> {
        let routing = self.authority.routing.as_deref();
        let slots = if routing.is_some() {
            let nodes = round.probes.iter().map(|p| p.node).collect();
            crate::dispatch::batch::Slots::read(batch, &self.authority, nodes)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        %error,
                        "slot estimates unavailable, retaining atomic admission checks"
                    );
                    SlotUsage::default()
                })
        } else {
            SlotUsage::default()
        };
        // Read again for every job: the grant the last one took must count.
        let running = if routing.is_none() {
            let nodes = round.probes.iter().map(|p| p.node).collect();
            self.authority
                .running_jobs(nodes)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(%error, "running jobs unknown, ranking without them");
                    Running::default()
                })
        } else {
            Running::default()
        };
        Weights {
            locality,
            routing,
            slots,
            running,
        }
    }

    /// Decides where `job`'s task runs: one probe round, then `place`.
    pub(crate) async fn place_job(
        self: &Arc<Self>,
        job: &ManagedJob,
        ask: &PlacementAsk,
    ) -> PlacementDecision {
        self.place_with_peers(job, ask, ProbePeers::DialIfNeeded, None)
            .await
    }

    /// A session arrival can offer an idle runner to a queued job. Never dial
    /// during this probe: a dial can itself signal another arrival.
    pub(crate) async fn backfill_job(
        self: &Arc<Self>,
        job: &ManagedJob,
        ask: &PlacementAsk,
    ) -> PlacementDecision {
        self.place_with_peers(job, ask, ProbePeers::ExistingSessions, None)
            .await
    }

    /// Refresh eligibility on every create, sharing only slot pressure hints.
    pub(crate) async fn place_in_batch(
        self: &Arc<Self>,
        job: &ManagedJob,
        ask: &PlacementAsk,
        batch: &mut crate::dispatch::batch::Slots,
    ) -> PlacementDecision {
        self.place_with_peers(job, ask, ProbePeers::DialIfNeeded, Some(batch))
            .await
    }

    async fn place_with_peers(
        self: &Arc<Self>,
        job: &ManagedJob,
        ask: &PlacementAsk,
        peers: ProbePeers,
        batch: Option<&mut crate::dispatch::batch::Slots>,
    ) -> PlacementDecision {
        let locality = self.locality_estimate(ask).await;
        let round = self.placement_probes(job, ask, peers).await;
        let weights = self.weights(locality, &round, batch).await;
        let mut decision = ask.decide(job, round.probes, round.decided_at_ms, weights);
        if !round.excluded.is_empty() {
            decision.candidates.extend(round.excluded);
            if decision.chosen.is_none() {
                // All excluded: retain the original authority-first peer order.
                decision
                    .candidates
                    .sort_by_key(|c| (c.node != self.id, c.node));
            }
        }
        decision
    }

    /// Read the job and probe its registered candidates without making a grant or recording a decision.
    pub(crate) async fn placement_plan(
        self: &Arc<Self>,
        id: JobId,
    ) -> Result<PlacementPlan, NodeError> {
        let state = self
            .authority
            .job(id)
            .await?
            .ok_or(NodeError::UnknownJob(id))?;
        let job = &state.job;
        let ask = PlacementAsk::initial(job).ok_or_else(|| NodeError::Managed {
            reason: Box::new(Reason::BadRequest),
            message: "a job bound to a local repository does not use runner placement".into(),
        })?;
        let locality = self.locality_estimate(&ask).await;
        let round = self
            .placement_probes(job, &ask, ProbePeers::ExistingSessions)
            .await;
        let weights = self.weights(locality, &round, None).await;
        Ok(preview(
            job,
            &ask,
            round.probes,
            round.decided_at_ms,
            weights,
        ))
    }

    async fn placement_probes(
        self: &Arc<Self>,
        job: &ManagedJob,
        ask: &PlacementAsk,
        peer_scope: ProbePeers,
    ) -> Round {
        let root = crate::paths::job_root(&self.cfg.home, job.id);
        let root = AbsPath::parse(&root.to_string_lossy())
            .ok()
            .or_else(|| AbsPath::parse("/").ok());
        let Some(root) = root else {
            // No absolute root to name: no probe can be made, so the job parks.
            return Round {
                probes: Vec::new(),
                decided_at_ms: now_ms(),
                excluded: Vec::new(),
            };
        };
        let advertise = Advertise {
            job: job.id,
            harness: job.intent.harness.clone(),
            root,
            snapshot: ask.snapshot,
            secrets: job
                .policy
                .secrets
                .iter()
                .map(|s| SecretNameText::truncated(s.name.as_str()))
                .collect(),
        };
        // Pin the spare without narrowing the caller's scope. Failover may
        // reconnect that paired peer within the probe deadline. Preview and
        // backfill still use existing sessions only.
        let pin = ask.prewarmed_replacement.or(match (peer_scope, ask.kind) {
            (ProbePeers::DialIfNeeded, PlacementKind::Initial) => job.policy.placement.pin,
            _ => None,
        });
        self.probe_candidates(job, &advertise, peer_scope, ask, pin)
            .await
    }
}

#[expect(
    clippy::expect_used,
    reason = "place returns only node IDs from these probes"
)]
fn preview(
    job: &ManagedJob,
    ask: &PlacementAsk,
    probes: Vec<Probe>,
    decided_at_ms: u64,
    weights: Weights<'_>,
) -> PlacementPlan {
    let mut observations = BTreeMap::new();
    for probe in &probes {
        // The scheduler judges the first probe if an ID appears twice.
        observations.entry(probe.node).or_insert_with(|| {
            let measurement = probe.advert.as_ref().map(|advert| PlacementMeasurement {
                os: advert.platform.os.clone(),
                arch: advert.platform.arch.clone(),
                free_disk_bytes: advert.capacity.free_disk_bytes,
                load_1m_milli: (advert.capacity.load_1m_milli != u32::MAX)
                    .then_some(advert.capacity.load_1m_milli),
                measured_at_ms: advert.measured_at_ms,
            });
            (probe.probe_ms, measurement)
        });
    }
    let decision = ask.decide(job, probes, decided_at_ms, weights);
    PlacementPlan {
        job: job.id,
        revision: job.revision,
        decided_at_ms: decision.decided_at_ms,
        recommended: decision.chosen,
        candidates: decision
            .candidates
            .iter()
            .map(|candidate| {
                let (probe_ms, measurement) = observations
                    .remove(&candidate.node)
                    .expect("each ranked candidate came from one probe");
                PlacementPlanCandidate {
                    candidate: preview_candidate_wire(candidate),
                    probe_ms,
                    measurement,
                }
            })
            .collect(),
    }
}

/// Both batches share one deadline. Each batch runs its asks in parallel
/// and returns one probe per node in request order and the decision time.
///
/// Every advert is stamped with this node's clock when its answer
/// arrived, never with the time the answering node wrote in it: a peer's
/// clock may be far from this one, and freshness is this node's to judge.
/// The decision's time is now, but never later than the round's bound,
/// so a peer that stays silent for the whole bound makes no answer that
/// came within it stale; it is `no_answer` alone.
#[derive(Clone, Copy)]
struct ProbeWindow {
    started: tokio::time::Instant,
    round_start_ms: u64,
}

impl ProbeWindow {
    fn start() -> Self {
        Self {
            started: tokio::time::Instant::now(),
            round_start_ms: now_ms(),
        }
    }

    async fn run(self, asks: Vec<PendingProbe>) -> (Vec<Probe>, u64) {
        let Self {
            started,
            round_start_ms,
        } = self;
        let answers = futures_join_all(asks.into_iter().map(|(node, ask)| async move {
            let advert = tokio::time::timeout_at(started + PROBE_BOUND, ask)
                .await
                .ok()
                .flatten();
            let received_ms = now_ms();
            (node, advert, elapsed_ms(started), received_ms)
        }))
        .await;
        let probes = answers
            .iter()
            .map(|(node, advert, probe_ms, received_ms)| {
                let mut probe = probe_of(*node, advert.as_ref(), *probe_ms);
                if let Some(advert) = probe.advert.as_mut() {
                    advert.measured_at_ms = (*received_ms).max(round_start_ms);
                }
                probe
            })
            .collect();
        let decided_ms = now_ms().min(round_start_ms.saturating_add(u64::from(PROBE_BOUND_MS)));
        (probes, decided_ms.max(round_start_ms))
    }
}

fn elapsed_ms(started: tokio::time::Instant) -> u32 {
    u32::try_from(started.elapsed().as_millis()).unwrap_or(u32::MAX)
}

/// Runs every future at once and collects the answers in order.
async fn futures_join_all<F>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let handles: Vec<_> = futures.into_iter().map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(handles.len());
    for handle in handles {
        if let Ok(value) = handle.await {
            out.push(value);
        }
    }
    out
}

/// A probe from a peer's answer, or its silence.
pub(crate) fn probe_of(node: NodeId, advert: Option<&AdvertWire>, probe_ms: u32) -> Probe {
    let secrets_unresolved = advert
        .map(|a| {
            a.secrets_unresolved
                .as_slice()
                .iter()
                .filter_map(|text| SecretName::parse(text.as_str()).ok())
                .collect()
        })
        .unwrap_or_default();
    Probe {
        node,
        advert: advert.map(advert_from_wire),
        secrets_unresolved,
        probe_ms,
    }
}

/// The version a harness's `--version` output names, as the advert
/// carries it: `codex-cli 0.155.1` is `0.155.1`, the form the asking node
/// parses. Output with no version in it is carried as it came, and the
/// asking node then lists the harness as absent.
fn advertised_version(output: &str) -> VersionText {
    HarnessVersion::from_output(output).map_or_else(
        |_| VersionText::truncated(output),
        |version| VersionText::truncated(&version.to_string()),
    )
}

/// The advert in the core's form; a harness whose text is neither a
/// version nor a state this release knows is left out, as if not
/// installed, so no node is admitted on a version nobody can compare.
pub(crate) fn advert_from_wire(wire: &AdvertWire) -> NodeAdvert {
    let (mut harnesses, mut unready) = (Vec::new(), Vec::new());
    for (kind, text) in wire.harnesses.as_slice() {
        let kind = kind.clone();
        match HarnessState::parse(text.as_str()) {
            Some(HarnessState::Ready(version)) => {
                harnesses.push(HarnessInventory { kind, version });
            }
            Some(HarnessState::Unready(state)) => unready.push((kind, state)),
            None => {}
        }
    }
    NodeAdvert {
        node: wire.node,
        platform: Platform {
            os: wire.os.as_str().to_owned(),
            arch: wire.arch.as_str().to_owned(),
        },
        harnesses,
        unready,
        layout: PathLayout {
            home: wire.home.clone(),
            root: wire.root.clone(),
        },
        capacity: Capacity {
            load_1m_milli: wire.load_1m_milli,
            free_disk_bytes: wire.free_disk_bytes,
        },
        warmth: Warmth {
            bundle_chain: wire.bundle_chain,
            workspace: wire.workspace,
        },
        measured_at_ms: wire.measured_at_ms,
    }
}

#[cfg(test)]
mod tests {
    use fabric_core::id::JobId;
    use fabric_core::managed::placement::{Exclusion, Verdict};
    use fabric_core::managed::{
        Generation, Intent, JobPolicy, JobState, PlacementPolicy, RestartPolicy, SourceBinding,
        WorkRevision,
    };

    use super::*;
    use crate::ops::tests::node;
    use crate::tool_env::ToolEnv;
    use fabric_core::managed::readiness::Unready;

    fn job_on(node: &Node, pin: Option<NodeId>) -> ManagedJob {
        let _ = node;
        ManagedJob {
            id: JobId::from_bytes([1; 16]),
            revision: WorkRevision::FIRST,
            generation: Generation::FIRST,
            intent: Intent {
                goal: "fix the test".into(),
                harness: HarnessKind::Acp {
                    program: fabric_core::harness::ProgramName::parse("sh").unwrap(),
                    args: Vec::new(),
                },
                acceptance: Vec::new(),
            },
            source: SourceBinding::Empty,
            policy: JobPolicy {
                placement: PlacementPolicy {
                    pin,
                    ..PlacementPolicy::DEFAULT
                },
                ..JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly)
            },
            state: JobState::Active,
            primary: TaskId::from_bytes([2; 16]),
        }
    }

    fn ask(task: TaskId) -> PlacementAsk {
        PlacementAsk {
            task,
            kind: PlacementKind::Initial,
            required_layout: None,
            current: None,
            snapshot: None,
            capsule_lease: None,
            prewarmed_replacement: None,
            tried: Vec::new(),
        }
    }

    /// A node advertises what it measures now: its platform, the harness
    /// the job names when it is on the PATH, the job's root as it would be
    /// here, and the secrets it cannot resolve; nothing is cached, so a
    /// secret set between two adverts shows in the second alone.
    #[tokio::test]
    async fn an_advert_is_measured_now_and_names_the_unresolved_secrets() {
        let (_dir, node) = node();
        let job = job_on(&node, None);
        let advertise = Advertise {
            job: job.id,
            harness: job.intent.harness.clone(),
            root: AbsPath::parse("/elsewhere").unwrap(),
            snapshot: None,
            secrets: vec![SecretNameText::truncated("PLACEMENT_TEST_SECRET")],
        };
        let advert = node.own_advert(&advertise).await;
        assert_eq!(advert.node, node.id);
        assert!(!advert.os.as_str().is_empty() && !advert.arch.as_str().is_empty());
        assert!(
            advert
                .harnesses
                .as_slice()
                .iter()
                .any(|(kind, _)| *kind == job.intent.harness),
            "sh is on the PATH: {:?}",
            advert.harnesses
        );
        assert_eq!(
            advert.root.as_str(),
            crate::paths::job_root(&node.cfg.home, job.id).to_string_lossy()
        );
        assert!(!advert.workspace, "no workspace yet");
        assert!(!advert.bundle_chain, "no snapshot asked about");
        assert_eq!(
            advert.secrets_unresolved.as_slice()[0].as_str(),
            "PLACEMENT_TEST_SECRET"
        );
        // A file under <state>/secrets resolves it when it is this user's alone.
        let secrets = node.cfg.state.root().join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        let file = secrets.join("PLACEMENT_TEST_SECRET");
        std::fs::write(&file, "value").unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .unwrap();
        let name = SecretName::parse("PLACEMENT_TEST_SECRET").unwrap();
        assert_eq!(
            unresolved_secrets(node.cfg.state.root(), std::slice::from_ref(&name)),
            vec![name.clone()],
            "a file others can read does not resolve"
        );
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        assert!(unresolved_secrets(node.cfg.state.root(), std::slice::from_ref(&name)).is_empty());
        let again = node.own_advert(&advertise).await;
        assert!(again.secrets_unresolved.as_slice().is_empty());
        assert!(again.measured_at_ms >= advert.measured_at_ms);
    }

    /// A signed-out agent travels as text a node before this release reads
    /// as not installed. An advert starts at most two processes, what it
    /// started when it asked both agents their version, and one while a
    /// sign-in is kept.
    #[tokio::test]
    async fn an_advert_says_who_is_signed_out_and_starts_no_more_processes() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let bin = root.join("bin");
        std::fs::create_dir(&bin).unwrap();
        for tool in ["codex", "claude"] {
            let log = root.display();
            crate::fake_tool::write(
                &bin.join(tool),
                &format!(
                    "#!/bin/sh\n{}echo \"{tool} $1\" >> '{log}/runs'\n\
                     if [ \"$1\" = --version ]; then echo 'codex-cli 0.155.1'; exit 0; fi\n\
                     [ ! -f '{log}/signed-out' ]\n",
                    crate::fake_tool::WARM_GUARD
                ),
            );
        }
        let path = std::env::join_paths([bin, "/bin".into(), "/usr/bin".into()]).unwrap();
        let env = ToolEnv::from_vars(|name| (name == "PATH").then(|| path.clone()));
        let node = crate::ops::tests::node_at(&root.join("home"), &root.join("state"), env);
        let runs = || {
            let text = std::fs::read_to_string(root.join("runs")).unwrap_or_default();
            let _ = std::fs::remove_file(root.join("runs"));
            let mut runs: Vec<_> = text.lines().map(str::to_owned).collect();
            runs.sort();
            runs
        };
        let advertise = Advertise {
            job: JobId::from_bytes([1; 16]),
            harness: HarnessKind::Codex,
            root: AbsPath::parse("/elsewhere").unwrap(),
            snapshot: None,
            secrets: Vec::new(),
        };
        std::fs::write(root.join("signed-out"), "").unwrap();
        let wire = node.own_advert(&advertise).await;
        assert_eq!(runs(), ["codex --version", "codex login"]);
        let advert = advert_from_wire(&wire);
        assert!(advert.harnesses.is_empty());
        assert_eq!(advert.unready, [(HarnessKind::Codex, Unready::SignedOut)]);
        assert!(HarnessVersion::parse(wire.harnesses.as_slice()[0].1.as_str()).is_err());

        std::fs::remove_file(root.join("signed-out")).unwrap();
        for started in [
            &["codex --version", "codex login"][..],
            &["codex --version"],
        ] {
            let advert = advert_from_wire(&node.own_advert(&advertise).await);
            assert_eq!(advert.harnesses.len(), 1);
            assert_eq!(advert.unready, []);
            assert_eq!(runs(), started);
        }
        // A job with an account of its own asks nothing of this node's.
        let own = Advertise {
            secrets: vec![SecretNameText::truncated("OPENAI_API_KEY")],
            ..advertise
        };
        std::fs::write(root.join("signed-out"), "").unwrap();
        node.readiness.turn_ended(&HarnessKind::Codex, false).await;
        let advert = advert_from_wire(&node.own_advert(&own).await);
        assert_eq!(advert.harnesses.len(), 1);
        assert_eq!(runs(), ["codex --version"]);
    }

    /// A probe round over this node alone: the node is its own candidate,
    /// a job it can run is placed on it, a pin to another node parks the
    /// job with the pin named, and an unresolvable secret excludes it
    /// before anything launches.
    #[tokio::test]
    async fn a_node_alone_places_on_itself_or_parks_with_the_reason() {
        let (_dir, node) = node();
        let job = job_on(&node, None);
        let decision = node.place_job(&job, &ask(job.primary)).await;
        assert_eq!(decision.chosen, Some(node.id), "{decision:?}");
        assert_eq!(decision.candidates.len(), 1);

        let pinned = job_on(&node, Some(NodeId::from_bytes([9; 32])));
        let decision = node.place_job(&pinned, &ask(job.primary)).await;
        assert_eq!(decision.chosen, None);
        assert!(matches!(
            &decision.candidates[0].verdict,
            Verdict::Excluded { reasons } if reasons == &[Exclusion::Pin { pinned: NodeId::from_bytes([9; 32]) }]
        ));

        let mut needs_secret = job_on(&node, None);
        needs_secret.policy.secrets = vec![fabric_core::managed::SecretRef {
            name: SecretName::parse("NEVER_SET_FOR_THIS_TEST").unwrap(),
            scope: fabric_core::managed::SecretScope::node_any(),
        }];
        let decision = node.place_job(&needs_secret, &ask(job.primary)).await;
        assert_eq!(decision.chosen, None);
        assert!(matches!(
            &decision.candidates[0].verdict,
            Verdict::Excluded { reasons } if matches!(reasons[0], Exclusion::Secret { .. })
        ));
    }

    #[tokio::test]
    async fn hard_pin_keeps_real_silence_and_only_skips_unrelated_initial_probes() {
        let (_dir, node) = node();
        let target = NodeId::from_bytes([7; 32]);
        let unrelated = NodeId::from_bytes([8; 32]);
        node.peers
            .update(|book| {
                for id in [node.id, target, unrelated] {
                    book.pair(id, None);
                }
            })
            .unwrap();
        let job = job_on(&node, Some(target));
        let mut request = ask(job.primary);
        let round = node
            .placement_probes(&job, &request, ProbePeers::DialIfNeeded)
            .await;
        assert_eq!(round.probes.len(), 1);
        assert_eq!(round.probes[0].node, target);
        assert!(round.probes[0].advert.is_none());
        let decision = node.place_job(&job, &request).await;
        assert!(decision.chosen.is_none());
        assert_eq!(
            decision
                .candidates
                .iter()
                .map(|c| c.node)
                .collect::<Vec<_>>(),
            [node.id, target, unrelated]
        );
        assert!(
            matches!(&decision.candidates[1].verdict, Verdict::Excluded { reasons } if matches!(reasons[..], [Exclusion::NoAnswer { .. }]))
        );
        for kind in [PlacementKind::Failover, PlacementKind::PlannedHandoff] {
            request.kind = kind;
            let round = node
                .placement_probes(&job, &request, ProbePeers::DialIfNeeded)
                .await;
            assert!(round.excluded.is_empty());
            assert!(round.probes.iter().any(|p| p.node == unrelated));
        }
    }

    /// A wire advert for `node` that can run `job_on`'s job, measured at `at_ms`.
    fn runnable(node: NodeId, at_ms: u64) -> AdvertWire {
        AdvertWire {
            node,
            os: PlatformText::truncated("macos"),
            arch: PlatformText::truncated("arm64"),
            harnesses: BoundedList::new(vec![(
                HarnessKind::Acp {
                    program: fabric_core::harness::ProgramName::parse("sh").unwrap(),
                    args: Vec::new(),
                },
                VersionText::truncated(UNVERSIONED),
            )])
            .unwrap(),
            home: AbsPath::parse("/Users/me").unwrap(),
            root: AbsPath::parse("/Users/me/fabric/j").unwrap(),
            load_1m_milli: 120,
            free_disk_bytes: 1 << 40,
            bundle_chain: false,
            workspace: false,
            measured_at_ms: at_ms,
            secrets_unresolved: BoundedList::default(),
        }
    }

    fn decide(job: &ManagedJob, probes: Vec<Probe>, decided_ms: u64) -> PlacementDecision {
        fabric_core::managed::place(&PlacementInput {
            job,
            task: job.primary,
            kind: PlacementKind::Initial,
            required_layout: None,
            current: None,
            candidates: probes,
            now_ms: decided_ms,
        })
    }

    #[tokio::test]
    async fn capacity_hints_expire_and_follow_the_endpoint_and_requested_resources() {
        use capacity::Endpoint;
        use tokio::time::Instant;
        let (_dir, node) = node();
        let mut job = job_on(&node, None);
        let peer = NodeId::from_bytes([5; 32]);
        let index = &node.capacity_index;
        let now = Instant::now();
        let endpoint = || Endpoint::new(&[], None);
        let defer = |job: &ManagedJob| index.defer(peer, &endpoint(), job, now);
        let mut wire = runnable(NodeId::from_bytes([8; 32]), 0);
        wire.free_disk_bytes = job.policy.placement.disk_bytes;
        let probe = probe_of(peer, Some(&wire), 1);
        index.record(&probe, &job.intent.harness, endpoint(), now);
        assert!(!defer(&job));
        job.policy.placement.disk_bytes += 1;
        assert!(defer(&job));
        assert!(!index.defer(wire.node, &endpoint(), &job, now));
        assert!(!index.defer(peer, &endpoint(), &job, now + PROBE_BOUND));
        let moved = Endpoint::new(&["127.0.0.1:8000".parse().unwrap()], None);
        assert!(!index.defer(peer, &moved, &job, now));
        job.policy.placement.disk_bytes -= 1;
        job.policy.placement.platform = Some(Platform {
            os: "linux".into(),
            arch: "arm64".into(),
        });
        assert!(defer(&job));
        job.policy.placement.platform = None;
        // A late completion of an older round cannot erase a newer answer.
        index.record(
            &probe_of(peer, None, 1),
            &job.intent.harness,
            endpoint(),
            now - Duration::from_millis(1),
        );
        assert!(!defer(&job));
        let later = now + Duration::from_millis(1);
        index.record(&probe, &HarnessKind::Codex, endpoint(), later);
        assert!(!index.defer(peer, &endpoint(), &job, later));
        job.intent.harness = HarnessKind::Codex;
        assert!(index.defer(peer, &endpoint(), &job, later));
        let missed = later + Duration::from_millis(1);
        index.record(
            &probe_of(peer, None, 1),
            &job.intent.harness,
            endpoint(),
            missed,
        );
        assert!(index.defer(peer, &endpoint(), &job, missed));
        job.intent.harness = HarnessKind::ClaudeCode;
        assert!(!index.defer(peer, &endpoint(), &job, missed));
    }

    #[tokio::test]
    async fn silent_peer_is_skipped_across_jobs_but_not_pins_failover_or_preview() {
        let (_dir, node) = node();
        let peer = NodeId::from_bytes([7; 32]);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        node.peers
            .update(|book| book.pair(peer, Some(addr.into())))
            .unwrap();
        let mut job = job_on(&node, None);
        let mut request = ask(job.primary);
        let first = node.place_job(&job, &request).await;
        assert_eq!(first.chosen, Some(node.id));
        assert_eq!(first.candidates.len(), 2);
        let (_stalled, _) = tokio::time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .unwrap()
            .unwrap();
        job.id = JobId::from_bytes([5; 16]);
        let second = node.place_job(&job, &request).await;
        assert_eq!(second.chosen, Some(node.id));
        assert_eq!(second.candidates.len(), 1, "no fabricated second timeout");
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
        drop(listener);
        assert_eq!(node.backfill_job(&job, &request).await.candidates.len(), 2);
        job.policy.placement.pin = Some(peer);
        let pinned = node.place_job(&job, &request).await;
        assert_eq!(pinned.chosen, None);
        assert!(pinned.candidates.iter().any(|c| c.node == peer &&
            matches!(&c.verdict, Verdict::Excluded { reasons } if matches!(reasons[..], [Exclusion::NoAnswer { .. }]))));
        job.policy.placement.pin = None;
        request.kind = PlacementKind::Failover;
        assert_eq!(node.place_job(&job, &request).await.candidates.len(), 2);
    }

    #[tokio::test]
    async fn deferred_runner_is_reprobed_when_the_live_candidate_lacks_a_secret() {
        let (_dir, authority) = node();
        let (_worker_dir, worker) = node();
        crate::ops::tests::paired(&authority, &worker).await;
        let session = authority.session(worker.id).await.unwrap();
        let book = authority.peers.snapshot();
        let addresses = book.get(worker.id).unwrap().addrs();
        let mut job = job_on(&authority, None);
        let request = ask(job.primary);
        let absent = probe_of(worker.id, None, 1);
        let endpoint = capacity::Endpoint::new(addresses, Some(&session));
        authority.capacity_index.record(
            &absent,
            &job.intent.harness,
            endpoint,
            tokio::time::Instant::now(),
        );
        assert!(!authority.capacity_index.defer(
            worker.id,
            &capacity::Endpoint::new(addresses, None),
            &job,
            tokio::time::Instant::now()
        ));
        let fast = authority.place_job(&job, &request).await;
        assert_eq!(fast.candidates.len(), 1);
        let name = "FABRIC_TEST_INDEX_WORKER_ONLY";
        job.policy.secrets = vec![SecretRef {
            name: SecretName::parse(name).unwrap(),
            scope: SecretScope::node_any(),
        }];
        let secrets = worker.cfg.state.root().join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        let file = secrets.join(name);
        std::fs::write(&file, "test").unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let recovered = authority.place_job(&job, &request).await;
        assert_eq!(recovered.chosen, Some(worker.id), "{recovered:?}");
        std::fs::remove_file(file).unwrap();
        assert_eq!(
            authority.place_job(&job, &request).await.chosen,
            None,
            "a positive observation cannot grant after the secret disappears"
        );
    }

    /// A peer that never answers (a laptop asleep) costs the round its
    /// bound and nothing more: the node that answered at once is placed,
    /// not excluded as stale, and the silent one is `no_answer`.
    #[tokio::test]
    async fn a_silent_peer_does_not_make_the_answering_nodes_stale() {
        let (_dir, node) = node();
        let job = job_on(&node, None);
        let (me, asleep) = (node.id, NodeId::from_bytes([9; 32]));
        let own = runnable(me, now_ms());
        let (probes, decided_ms) = ProbeWindow::start()
            .run(vec![
                (me, Box::pin(async move { Some(own) })),
                (asleep, Box::pin(std::future::pending())),
            ])
            .await;
        let decision = decide(&job, probes, decided_ms);
        assert_eq!(decision.chosen, Some(me), "{decision:?}");
        assert!(matches!(
            &decision.candidates[1].verdict,
            Verdict::Excluded { reasons } if matches!(reasons[..], [Exclusion::NoAnswer { .. }])
        ));
    }

    /// A peer whose clock is a minute behind this node's is judged by when
    /// its answer arrived here, not by the time it wrote in the advert.
    #[tokio::test]
    async fn a_peer_with_a_skewed_clock_is_not_stale() {
        let (_dir, node) = node();
        let job = job_on(&node, None);
        let peer = NodeId::from_bytes([4; 32]);
        let behind = runnable(peer, now_ms().saturating_sub(60_000));
        let (probes, decided_ms) = ProbeWindow::start()
            .run(vec![(peer, Box::pin(async move { Some(behind) }))])
            .await;
        let decision = decide(&job, probes, decided_ms);
        assert_eq!(decision.chosen, Some(peer), "{decision:?}");
    }

    /// A harness's `--version` output is advertised as the version in it,
    /// so the asking node admits a real Codex or Claude Code.
    #[test]
    fn a_version_output_is_advertised_as_its_version() {
        assert_eq!(advertised_version("codex-cli 0.155.1").as_str(), "0.155.1");
        assert_eq!(advertised_version("2.1.3 (Claude Code)").as_str(), "2.1.3");
        assert!(HarnessVersion::parse(advertised_version("codex-cli 0.155.1").as_str()).is_ok());
        assert_eq!(
            advertised_version("no version here").as_str(),
            "no version here"
        );
    }

    /// A wire advert whose harness version does not parse lists that
    /// harness as absent, and a silent peer is a probe without an advert.
    #[test]
    fn a_wire_advert_reads_back_without_an_unparsable_version() {
        let wire = AdvertWire {
            node: NodeId::from_bytes([3; 32]),
            os: PlatformText::truncated("macos"),
            arch: PlatformText::truncated("arm64"),
            harnesses: BoundedList::new(vec![
                (HarnessKind::Codex, VersionText::truncated("0.50.0")),
                (
                    HarnessKind::ClaudeCode,
                    VersionText::truncated("not a version"),
                ),
            ])
            .unwrap(),
            home: AbsPath::parse("/Users/me").unwrap(),
            root: AbsPath::parse("/Users/me/fabric/j").unwrap(),
            load_1m_milli: 120,
            free_disk_bytes: 1 << 40,
            bundle_chain: true,
            workspace: false,
            measured_at_ms: 5,
            secrets_unresolved: BoundedList::new(vec![SecretNameText::truncated("API_TOKEN")])
                .unwrap(),
        };
        let probe = probe_of(wire.node, Some(&wire), 7);
        let advert = probe.advert.unwrap();
        assert_eq!(advert.harnesses.len(), 1);
        assert_eq!(advert.harnesses[0].kind, HarnessKind::Codex);
        assert_eq!(probe.secrets_unresolved[0].as_str(), "API_TOKEN");
        assert_eq!(probe.probe_ms, 7);
        let silent = probe_of(
            wire.node,
            None,
            u32::try_from(PROBE_BOUND.as_millis()).unwrap(),
        );
        assert!(silent.advert.is_none());
    }
}
