//! Short-lived negative hints across jobs on one authority, and the peers
//! no placement waits for (`silence`). The index cannot produce a Probe.
//! Every candidate sent to the journal still answered this placement, or is
//! recorded as having failed to answer it.

mod silence;

use std::sync::{Mutex, Weak};

use fabric_core::managed::RecoveryPolicy;
use fabric_core::managed::launch::{HEARTBEAT_MS, HeartbeatAnswer};
use fabric_core::managed::place::eligible_nodes;
use fabric_core::managed::placement::PlacementInput;
use fabric_net::peers::{HostPort, PeerBook};
use fabric_net::rpc::Session;
use tokio::time::Instant;

use super::{
    Arc, BTreeMap, Duration, HarnessKind, MAX_CANDIDATES, ManagedJob, Node, NodeId, PROBE_BOUND,
    PendingProbe, PlacementAsk, Platform, Probe, ProbeWindow, now_ms,
};
use crate::node::lock;
use silence::{SIGN, Silences};

#[derive(Default)]
pub(crate) struct CapacityIndex(Mutex<BTreeMap<NodeId, Observation>>, Silences);

/// Session identity without keeping a disconnected peer alive. An updated
/// dial address or a new session makes a past failure irrelevant immediately.
#[derive(Clone)]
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
    // Local receipt time and distinct live grants in one heartbeat. Never
    // cache tokens or infer free slots from an incomplete heartbeat.
    running: Option<(Instant, usize)>,
}

impl Observation {
    fn recent_running(&self, now: Instant) -> Option<(Instant, usize)> {
        self.running.filter(|&(at, _)| {
            now.checked_duration_since(at)
                .is_some_and(|age| age < Duration::from_millis(HEARTBEAT_MS))
        })
    }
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
    /// A heartbeat can undo an older silence or suggest deferring a full
    /// runner. It cannot populate the index or refresh any measured fact.
    pub(crate) fn observe_running(
        &self,
        peer: NodeId,
        received: Instant,
        answer: &HeartbeatAnswer,
    ) {
        // Verdicts come from this authority's fence, in request order.
        let live = answer
            .verdicts
            .iter()
            .enumerate()
            .filter(|(i, (id, verdict))| {
                verdict.allows()
                    && !answer.verdicts[..*i]
                        .iter()
                        .any(|(earlier, v)| earlier == id && v.allows())
            })
            .count();
        if live == 0 {
            return;
        }
        if let Some(entry) = lock(&self.0).get_mut(&peer)
            && entry.at < received
            && entry.running.is_none_or(|(at, _)| at < received)
        {
            entry.running = Some((received, live));
        }
    }

    // A full hint still requires checking all claims in the same read as
    // idle alternatives. Partial heartbeats never imply a spare slot.
    fn possibly_full(
        &self,
        peer: NodeId,
        endpoint: &Endpoint,
        limit: std::num::NonZeroU16,
        now: Instant,
    ) -> bool {
        lock(&self.0).get(&peer).is_some_and(|entry| {
            entry.endpoint.matches(endpoint)
                && entry
                    .recent_running(now)
                    .is_some_and(|(_, count)| count >= usize::from(limit.get()))
        })
    }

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
            Err(unanswered) => {
                unanswered == &need
                    && entry
                        .recent_running(now)
                        .is_none_or(|(live, _)| live <= entry.at)
            }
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

    /// Takes in what one ask came to. Only a peer that had the whole bound
    /// can be silent: half of one can be too short for a slow peer.
    fn learn(
        &self,
        probe: &Probe,
        harness: &HarnessKind,
        endpoint: Endpoint,
        asked: Instant,
        whole: bool,
    ) {
        if whole || probe.advert.is_some() {
            self.1.note(probe, harness, &endpoint, asked);
        }
        let received = asked + Duration::from_millis(u64::from(probe.probe_ms));
        self.record(probe, harness, endpoint, received);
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
        // Preserve a more recent heartbeat across out-of-order completions,
        // but never carry it to another endpoint or past a newer silence.
        let running = entries
            .get(&probe.node)
            .filter(|old| old.endpoint.matches(&endpoint))
            .and_then(|old| old.running)
            .filter(|(live, _)| available.is_ok() || *live > at);
        entries.insert(
            probe.node,
            Observation {
                at,
                endpoint,
                available,
                running,
            },
        );
    }
}

impl Node {
    /// Defer only after the normal authority, lease, pin and candidate
    /// filters. A slow first batch must still leave time for a recovered
    /// peer to respond, so start the rest at half the shared deadline.
    ///
    /// A silent peer is asked beside the others, and waited for only when it
    /// shows that it is back or no eligible peer answered. An eligible one
    /// takes the job or leaves it waiting for a slot, so a silence decides
    /// how long the round lasts and never whether the job can run.
    pub(super) async fn indexed_probes(
        self: &Arc<Self>,
        job: &ManagedJob,
        ask: &PlacementAsk,
        book: &PeerBook,
        requests: Vec<PendingProbe>,
    ) -> (Vec<Probe>, u64) {
        let (harness, silences) = (&job.intent.harness, &self.capacity_index.1);
        let mut endpoints = BTreeMap::new();
        let mut deferred = Vec::new();
        let mut saturated = Vec::new();
        let mut first = Vec::new();
        let (mut asked, mut resting) = (Vec::new(), Vec::new());
        // Both overflow routes need this policy. A paid worker must not start
        // because a silence hid a machine that is back.
        let may_pay = self.capsule_pool.is_some()
            && job.policy.recovery == RecoveryPolicy::RestartFromAcknowledged;
        let window = ProbeWindow::start();
        for (peer, pending) in requests {
            if peer != self.id
                && let Some(entry) = book.get(peer)
            {
                let endpoint = Endpoint::new(entry.addrs(), self.open_session(peer).as_ref());
                if !may_pay && silences.holds(peer, &endpoint, harness) {
                    if silences.rested(peer, window.started, PROBE_BOUND * 2) {
                        let ask = self.ask_silent(window, (peer, pending), endpoint, harness);
                        asked.push((peer, ask));
                    } else {
                        resting.push(((peer, pending), endpoint));
                    }
                    continue;
                }
                let defer = self
                    .capacity_index
                    .defer(peer, &endpoint, job, window.started);
                let busy = !defer
                    && self.authority.configured_slots(peer).is_some_and(|limit| {
                        self.capacity_index
                            .possibly_full(peer, &endpoint, limit, window.started)
                    });
                if busy {
                    saturated.push(peer);
                }
                endpoints.insert(peer, endpoint);
                if defer || busy {
                    deferred.push((peer, pending));
                    continue;
                }
            }
            first.push((peer, pending));
        }
        let (probes, decided_at_ms, hurried) = if deferred.is_empty() {
            let (probes, at) = window.run(first).await;
            (probes, at, Vec::new())
        } else {
            self.probe_in_batches(job, ask, window, first, deferred, saturated)
                .await
        };
        for probe in &probes {
            if let Some(endpoint) = endpoints.remove(&probe.node) {
                let whole = !hurried.contains(&probe.node);
                self.capacity_index
                    .learn(probe, harness, endpoint, window.started, whole);
            }
        }
        if asked.is_empty() && resting.is_empty() {
            return (probes, decided_at_ms);
        }
        let input = placement_input(job, ask, probes, decided_at_ms);
        let alone = self.eligible(&input).is_empty();
        let again = ProbeWindow::start();
        resting.retain(|(ask, _)| alone || silences.rested(ask.0, again.started, PROBE_BOUND));
        if !resting.is_empty() && !self.has_idle_candidate(&input, Vec::new()).await {
            // The job will wait, for these peers too. With no eligible peer
            // it waits here, a whole bound, as if nothing was remembered.
            for (ask, endpoint) in resting {
                let peer = ask.0;
                let ask = self.ask_silent(again, ask, endpoint, harness);
                if alone {
                    asked.push((peer, ask));
                }
            }
        }
        let mut round = (input.candidates, decided_at_ms);
        for (peer, mut ask) in asked {
            let answered = match tokio::time::timeout_at(window.started + SIGN, &mut ask).await {
                Ok(answered) => answered,
                // It is back, or it is the only one left to ask: wait for it
                // as for any other peer.
                Err(_) if alone || !self.is_silent(peer, book, harness) => ask.await,
                Err(_) => continue,
            };
            if let Ok((probes, at)) = answered {
                // More silence must not make the first answers stale.
                if probes.iter().any(|probe| probe.advert.is_some()) {
                    round.1 = round.1.max(at);
                }
                round.0.extend(probes);
            }
        }
        round.0.sort_by_key(|p| (p.node != self.id, p.node));
        round
    }

    async fn probe_in_batches(
        &self,
        job: &ManagedJob,
        ask: &PlacementAsk,
        window: ProbeWindow,
        first: Vec<PendingProbe>,
        deferred: Vec<PendingProbe>,
        saturated: Vec<NodeId>,
    ) -> (Vec<Probe>, u64, Vec<NodeId>) {
        let cutoff = window.started + PROBE_BOUND / 2;
        let first = window.run(first);
        tokio::pin!(first);
        let mut hurried = Vec::new();
        let ((mut probes, at), (additional, later)) =
            if let Ok(batch) = tokio::time::timeout_at(cutoff, &mut first).await {
                // Keep ownership outside the timed future. If the journal read
                // times out, the original probes still join the deferred batch.
                let input = placement_input(job, ask, batch.0, now_ms());
                let ready = self.has_idle_candidate(&input, saturated);
                if tokio::time::timeout_at(cutoff, ready)
                    .await
                    .unwrap_or(false)
                {
                    tracing::debug!(skipped = deferred.len(), "skipped unlikely placement peers");
                    // Count any wait for the advisory journal read against freshness.
                    return (input.candidates, batch.1.max(now_ms()), hurried);
                }
                ((input.candidates, batch.1), window.run(deferred).await)
            } else {
                hurried.extend(deferred.iter().map(|(peer, _)| *peer));
                tokio::join!(first, window.run(deferred))
            };
        probes.extend(additional);
        probes.sort_by_key(|p| (p.node != self.id, p.node));
        (probes, at.max(later), hurried)
    }

    /// The peers whose answer meets every fixed requirement of the job,
    /// whether or not one of their slots is free now.
    fn eligible(&self, input: &PlacementInput<'_>) -> Vec<NodeId> {
        let mut eligible = eligible_nodes(input, self.authority.routing.as_deref());
        eligible.retain(|&node| self.authority.empty_exclusion(node, input.job).is_none());
        eligible
    }

    /// Check for a live, idle alternative before omitting any probe. A full
    /// or draining candidate must not hide a newly recovered peer. Commit
    /// still rechecks admission atomically, including adaptive limits.
    async fn has_idle_candidate(&self, input: &PlacementInput<'_>, saturated: Vec<NodeId>) -> bool {
        let eligible = self.eligible(input);
        if eligible.is_empty() {
            return false;
        }
        self.authority
            .read_journal(move |journal| match journal {
                Some(journal) => Ok(journal.can_defer_probes(&eligible, &saturated)?),
                None => Ok(saturated.is_empty()),
            })
            .await
            .unwrap_or(false)
    }
}

fn placement_input<'a>(
    job: &'a ManagedJob,
    ask: &PlacementAsk,
    candidates: Vec<Probe>,
    now_ms: u64,
) -> PlacementInput<'a> {
    PlacementInput {
        job,
        task: ask.task,
        kind: ask.kind,
        required_layout: ask.required_layout.clone(),
        current: ask.current,
        candidates,
        now_ms,
    }
}

#[cfg(test)]
mod running_tests {
    use super::*;
    use fabric_core::id::JobId;
    use fabric_core::managed::{
        AttemptId, FenceVerdict, Generation, Intent, JobPolicy, JobState, RestartPolicy,
        SourceBinding, TaskId, WorkRevision,
    };
    use std::num::NonZeroU16;

    #[test]
    fn live_heartbeat_hints_expire_and_do_not_count_duplicates_or_revoked_grants() {
        let index = CapacityIndex::default();
        let peer = NodeId::from_bytes([11; 32]);
        let endpoint = || Endpoint::new(&[], None);
        let job = ManagedJob {
            id: JobId::from_bytes([1; 16]),
            primary: TaskId::from_bytes([1; 16]),
            revision: WorkRevision::FIRST,
            generation: Generation::FIRST,
            intent: Intent {
                goal: "test".into(),
                harness: HarnessKind::Codex,
                acceptance: vec![],
            },
            source: SourceBinding::Empty,
            policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
            state: JobState::Active,
        };
        let silent = Probe {
            node: peer,
            advert: None,
            secrets_unresolved: vec![],
            probe_ms: 10,
        };
        let first = AttemptId::from_bytes([1; 16]);
        let other = AttemptId::from_bytes([2; 16]);
        let live = HeartbeatAnswer {
            decision: None,
            verdicts: vec![
                (first, FenceVerdict::Live),
                (first, FenceVerdict::Live),
                (other, FenceVerdict::UnknownJob),
            ],
        };
        let start = Instant::now();
        let now = start + Duration::from_millis(5);
        let one = NonZeroU16::MIN;
        let two = NonZeroU16::new(2).unwrap();
        index.observe_running(peer, start, &live);
        assert!(lock(&index.0).is_empty());
        index.record(&silent, &job.intent.harness, endpoint(), start);
        index.observe_running(
            peer,
            now,
            &HeartbeatAnswer {
                decision: None,
                verdicts: vec![(other, FenceVerdict::UnknownJob)],
            },
        );
        assert!(index.defer(peer, &endpoint(), &job, now));
        index.observe_running(peer, now, &live);
        assert!(!index.defer(peer, &endpoint(), &job, now));
        assert!(index.possibly_full(peer, &endpoint(), one, now));
        assert!(!index.possibly_full(peer, &endpoint(), two, now));
        let moved = Endpoint::new(&["127.0.0.1:9999".parse().unwrap()], None);
        assert!(!index.possibly_full(peer, &moved, one, now));
        let expired = now + Duration::from_millis(HEARTBEAT_MS);
        assert!(!index.possibly_full(peer, &endpoint(), one, expired));
        assert!(index.defer(peer, &endpoint(), &job, expired));
        let at = now + Duration::from_millis(2);
        index.observe_running(
            peer,
            at,
            &HeartbeatAnswer {
                decision: None,
                verdicts: vec![(first, FenceVerdict::Live), (other, FenceVerdict::Live)],
            },
        );
        index.observe_running(peer, now + Duration::from_millis(1), &live);
        assert!(index.possibly_full(peer, &endpoint(), two, at));
        let newer = at + Duration::from_millis(1);
        index.record(&silent, &job.intent.harness, endpoint(), newer);
        index.observe_running(peer, at, &live);
        assert!(index.defer(peer, &endpoint(), &job, newer));
        assert!(!index.possibly_full(peer, &endpoint(), one, newer));
    }

    #[tokio::test]
    async fn the_beats_of_an_open_question_count_as_one() {
        use fabric_core::managed::launch::{AgentActivity, AgentPermission, AgentState, Heartbeat};
        use fabric_core::managed::{Command, Envelope, GrantToken, OperationKey, ResourceRef};

        let (_dir, node) = crate::ops::tests::node();
        let submit = |key: &str, job, body| {
            node.authority.submit(Envelope {
                key: OperationKey::parse(key).unwrap(),
                job,
                expected: None,
                body,
            })
        };
        let create = Command::CreateJob {
            intent: Intent {
                goal: "test".into(),
                harness: HarnessKind::Codex,
                acceptance: vec![],
            },
            source: SourceBinding::Empty,
            policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
        };
        submit("create", None, create).await.unwrap();
        let state = node.authority.list().await.unwrap().remove(0);
        let start = Command::StartAttempt {
            task: state.job.primary,
            resource: ResourceRef::Node { node: node.id },
            initial_checkpoint: None,
        };
        submit("start", Some(state.job.id), start).await.unwrap();
        let state = node.authority.job(state.job.id).await.unwrap().unwrap();
        let silent = Probe {
            node: node.id,
            advert: None,
            secrets_unresolved: vec![],
            probe_ms: 10,
        };
        let index = &node.capacity_index;
        let endpoint = Endpoint::new(&[], None);
        index.record(&silent, &HarnessKind::Codex, endpoint, Instant::now());
        let mut beat = Heartbeat {
            attempts: vec![GrantToken {
                job: state.job.id,
                attempt: state.attempts[0].id,
                generation: state.attempts[0].generation,
            }],
            running: true,
            activity: Some(AgentActivity {
                seq: 1,
                state: AgentState::WaitingForPermission,
                permission: Some(AgentPermission {
                    request: "00".repeat(16),
                    kind: "read".into(),
                }),
                ..AgentActivity::default()
            }),
        };
        let mut counted = Vec::new();
        for question in [true, true, false] {
            if !question {
                beat.activity = None;
            }
            let answer = node.accept_heartbeat(Some(node.id), &beat).await;
            assert_eq!(answer.verdicts[0].1, FenceVerdict::Live);
            counted.push(lock(&index.0)[&node.id].running.unwrap());
        }
        assert_eq!(counted[0], counted[1], "it only asked again");
        assert_ne!(counted[1], counted[2]);
    }
}
