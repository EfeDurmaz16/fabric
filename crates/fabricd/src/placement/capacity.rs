//! Short-lived negative hints across jobs on one authority. The index cannot
//! produce a Probe. Every candidate sent to the journal still answered this
//! placement, or is recorded as having failed to answer it.

use std::sync::{Mutex, Weak};

use fabric_net::peers::{HostPort, PeerBook};
use fabric_net::rpc::Session;
use tokio::time::Instant;

use super::{
    Arc, BTreeMap, Duration, HarnessKind, MAX_CANDIDATES, ManagedJob, Node, NodeId, PROBE_BOUND,
    PendingProbe, PlacementAsk, Platform, Probe, ProbeWindow, SlotUsage, Verdict, Weights, now_ms,
};
use crate::node::lock;

#[derive(Default)]
pub(crate) struct CapacityIndex(Mutex<BTreeMap<NodeId, Observation>>);

/// Session identity without keeping a disconnected peer alive. An updated
/// dial address or a new session makes a past failure irrelevant immediately.
pub(super) struct Endpoint {
    addresses: Vec<HostPort>,
    session: Option<Weak<Session>>,
}

impl Endpoint {
    pub(super) fn new(addresses: &[HostPort], session: Option<&Arc<Session>>) -> Self {
        Self {
            addresses: addresses.to_vec(),
            session: session.map(Arc::downgrade),
        }
    }

    fn matches(&self, other: &Self) -> bool {
        self.addresses == other.addresses
            && match (&self.session, &other.session) {
                (None, None) => true,
                (Some(a), Some(b)) => a.ptr_eq(b),
                _ => false,
            }
    }
}

struct Observation {
    at: Instant,
    endpoint: Endpoint,
    // A failure can be specific to one adapter's measurement.
    available: Result<Resources, HarnessKind>,
}

struct Resources {
    platform: Platform,
    disk_bytes: u64,
    missing: Option<HarnessKind>,
}

// The program alone identifies an ACP installation. Never retain arguments,
// secrets, workspace paths, job IDs, snapshot hints or the full wire advert.
fn adapter(kind: &HarnessKind) -> HarnessKind {
    match kind {
        HarnessKind::Acp { program, .. } => HarnessKind::Acp {
            program: program.clone(),
            args: Vec::new(),
        },
        other => other.clone(),
    }
}

impl CapacityIndex {
    pub(super) fn defer(
        &self,
        peer: NodeId,
        endpoint: &Endpoint,
        job: &ManagedJob,
        now: Instant,
    ) -> bool {
        let entries = lock(&self.0);
        let Some(entry) = entries.get(&peer) else {
            return false;
        };
        if !entry.endpoint.matches(endpoint)
            || now
                .checked_duration_since(entry.at)
                .is_none_or(|age| age >= PROBE_BOUND)
        {
            return false;
        }
        let policy = &job.policy.placement;
        let need = adapter(&job.intent.harness);
        match &entry.available {
            Err(unanswered) => unanswered == &need,
            Ok(resources) => {
                policy
                    .platform
                    .as_ref()
                    .is_some_and(|p| p != &resources.platform)
                    || policy.disk_bytes > resources.disk_bytes
                    || resources.missing.as_ref() == Some(&need)
            }
        }
    }

    pub(super) fn record(
        &self,
        probe: &Probe,
        harness: &HarnessKind,
        endpoint: Endpoint,
        at: Instant,
    ) {
        let mut entries = lock(&self.0);
        if entries.get(&probe.node).is_some_and(|e| e.at >= at) {
            return;
        }
        if entries.len() == MAX_CANDIDATES
            && !entries.contains_key(&probe.node)
            && let Some((&oldest, _)) = entries.iter().min_by_key(|(_, e)| e.at)
        {
            entries.remove(&oldest);
        }
        let available = probe
            .advert
            .as_ref()
            .ok_or_else(|| adapter(harness))
            .map(|advert| {
                let need = adapter(harness);
                Resources {
                    platform: advert.platform.clone(),
                    disk_bytes: advert.capacity.free_disk_bytes,
                    missing: (!advert.harnesses.iter().any(|h| adapter(&h.kind) == need))
                        .then_some(need),
                }
            });
        entries.insert(
            probe.node,
            Observation {
                at,
                endpoint,
                available,
            },
        );
    }
}

impl Node {
    /// Defer only after the normal authority, lease, pin and candidate
    /// filters. A slow first batch must still leave time for a recovered
    /// peer to respond, so start the rest at half the shared deadline.
    pub(super) async fn indexed_probes(
        &self,
        job: &ManagedJob,
        ask: &PlacementAsk,
        book: &PeerBook,
        requests: Vec<PendingProbe>,
    ) -> (Vec<Probe>, u64) {
        let mut endpoints = BTreeMap::new();
        let mut deferred = Vec::new();
        let mut first = Vec::new();
        let window = ProbeWindow::start();
        for (peer, pending) in requests {
            if peer != self.id
                && let Some(entry) = book.get(peer)
            {
                let endpoint = Endpoint::new(entry.addrs(), self.open_session(peer).as_ref());
                let defer = self
                    .capacity_index
                    .defer(peer, &endpoint, job, window.started);
                endpoints.insert(peer, endpoint);
                if defer {
                    deferred.push((peer, pending));
                    continue;
                }
            }
            first.push((peer, pending));
        }
        let (probes, decided_at_ms) = if deferred.is_empty() {
            window.run(first).await
        } else {
            self.probe_in_batches(job, ask, window, first, deferred)
                .await
        };
        for probe in &probes {
            if let Some(endpoint) = endpoints.remove(&probe.node) {
                let received = window.started + Duration::from_millis(u64::from(probe.probe_ms));
                self.capacity_index
                    .record(probe, &job.intent.harness, endpoint, received);
            }
        }
        (probes, decided_at_ms)
    }

    async fn probe_in_batches(
        &self,
        job: &ManagedJob,
        ask: &PlacementAsk,
        window: ProbeWindow,
        first: Vec<PendingProbe>,
        deferred: Vec<PendingProbe>,
    ) -> (Vec<Probe>, u64) {
        let cutoff = window.started + PROBE_BOUND / 2;
        let first = window.run(first);
        tokio::pin!(first);
        let ((mut probes, at), (additional, later)) =
            if let Ok(batch) = tokio::time::timeout_at(cutoff, &mut first).await {
                let ready = self.has_idle_candidate(job, ask, &batch.0);
                if tokio::time::timeout_at(cutoff, ready)
                    .await
                    .unwrap_or(false)
                {
                    tracing::debug!(skipped = deferred.len(), "skipped unlikely placement peers");
                    // Count any wait for the advisory journal read against freshness.
                    return (batch.0, batch.1.max(now_ms()));
                }
                (batch, window.run(deferred).await)
            } else {
                tokio::join!(first, window.run(deferred))
            };
        probes.extend(additional);
        probes.sort_by_key(|p| (p.node != self.id, p.node));
        (probes, at.max(later))
    }

    /// Check for a live, idle alternative before omitting any probe. A full
    /// or draining candidate must not hide a newly recovered peer. Commit
    /// still rechecks admission atomically, including adaptive limits.
    async fn has_idle_candidate(
        &self,
        job: &ManagedJob,
        ask: &PlacementAsk,
        probes: &[Probe],
    ) -> bool {
        let decision = ask.decide(
            job,
            probes.to_vec(),
            now_ms(),
            Weights {
                locality: None,
                routing: self.authority.routing.as_deref(),
                slots: SlotUsage::new(),
            },
        );
        let eligible: Vec<_> = decision
            .candidates
            .iter()
            .filter(|c| {
                matches!(c.verdict, Verdict::Eligible { .. })
                    && self.authority.empty_exclusion(c.node, job).is_none()
            })
            .map(|c| c.node)
            .collect();
        if eligible.is_empty() {
            return false;
        }
        self.authority
            .read_journal(move |journal| match journal {
                Some(journal) => Ok(!journal.idle_runners(eligible)?.is_empty()),
                None => Ok(true),
            })
            .await
            .unwrap_or(false)
    }
}
