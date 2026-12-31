//! Peers that let an ask run out, so that a queue does not wait for the same
//! one again and again.
//!
//! Invariant: a silence only shortens a wait. It is never an answer, a
//! candidate or a reason to refuse. When no other eligible peer answered, a
//! placement waits for a silent one as long as for any other. An answer, a
//! new session or another address ends a silence.

use std::sync::Mutex;

use fabric_net::peers::PeerBook;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{
    Arc, BTreeMap, Duration, Endpoint, HarnessKind, Node, NodeId, PROBE_BOUND, PendingProbe, Probe,
    ProbeWindow, adapter, lock,
};

/// An ask that fails this fast, as at a refused connection, costs a
/// placement little and is no silence.
const FAST: Duration = Duration::from_millis(500);

/// How long a round lasts at least when it asks a silent peer: enough to
/// open a session in a local network, which shows that the peer is back.
pub(super) const SIGN: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(super) struct Silences(Mutex<BTreeMap<NodeId, Silence>>);

struct Silence {
    endpoint: Endpoint,
    /// One adapter can hang on a peer that answers for the others.
    adapters: Vec<HarnessKind>,
    /// When the last ask went out.
    asked: Instant,
}

impl Silences {
    /// Whether `peer`, as it is reached `now`, was last silent for `harness`.
    pub(super) fn holds(&self, peer: NodeId, now: &Endpoint, harness: &HarnessKind) -> bool {
        lock(&self.0).get(&peer).is_some_and(|silence| {
            silence.is_about(now) && silence.adapters.contains(&adapter(harness))
        })
    }

    /// Whether the last ask of a silent peer went out at least `rest` before
    /// `now`. An ask lasts `PROBE_BOUND` at most, so a `rest` of that length
    /// keeps it to one at a time.
    pub(super) fn rested(&self, peer: NodeId, now: Instant, rest: Duration) -> bool {
        let known = lock(&self.0);
        known
            .get(&peer)
            .is_some_and(|silence| now.duration_since(silence.asked) >= rest)
    }

    /// Takes in the outcome of an ask that had the whole bound.
    pub(super) fn note(
        &self,
        probe: &Probe,
        harness: &HarnessKind,
        endpoint: &Endpoint,
        asked: Instant,
    ) {
        let harness = adapter(harness);
        let mut known = lock(&self.0);
        if probe.advert.is_some() {
            if let Some(silence) = known.get_mut(&probe.node) {
                silence.adapters.retain(|silent| *silent != harness);
            }
            return;
        }
        if Duration::from_millis(u64::from(probe.probe_ms)) <= FAST {
            return;
        }
        let silence = known.entry(probe.node).or_insert_with(|| Silence {
            endpoint: endpoint.clone(),
            adapters: Vec::new(),
            asked,
        });
        if !silence.is_about(endpoint) {
            silence.adapters.clear();
        }
        silence.endpoint = endpoint.clone();
        silence.asked = asked;
        if !silence.adapters.contains(&harness) {
            silence.adapters.push(harness);
            tracing::info!(peer = %probe.node, "a peer did not answer in time, placements no longer wait for it");
        }
    }
}

impl Silence {
    /// The end of the silent session says nothing new about the peer. A new
    /// session does: a machine that is away cannot open one.
    fn is_about(&self, now: &Endpoint) -> bool {
        self.endpoint.addresses == now.addresses
            && (now.session.is_none() || self.endpoint.matches(now))
    }
}

impl Node {
    pub(super) fn is_silent(&self, peer: NodeId, book: &PeerBook, harness: &HarnessKind) -> bool {
        book.get(peer).is_some_and(|entry| {
            let now = Endpoint::new(entry.addrs(), self.open_session(peer).as_ref());
            self.capacity_index.1.holds(peer, &now, harness)
        })
    }

    /// Asks a silent peer in a task of its own. The placement can go on
    /// without the answer, which then counts for the next one and wakes a
    /// create that waits for a slot.
    pub(super) fn ask_silent(
        self: &Arc<Self>,
        window: ProbeWindow,
        ask: PendingProbe,
        endpoint: Endpoint,
        harness: &HarnessKind,
    ) -> JoinHandle<(Vec<Probe>, u64)> {
        if let Some(silence) = lock(&self.capacity_index.1.0).get_mut(&ask.0) {
            silence.asked = window.started;
        }
        let (node, harness) = (Arc::clone(self), harness.clone());
        tokio::spawn(async move {
            let round = window.run(vec![ask]).await;
            if let [probe] = &round.0[..] {
                node.capacity_index
                    .learn(probe, &harness, endpoint, window.started, true);
                if probe.advert.is_some() {
                    node.arrivals.notify_waiters();
                }
            }
            round
        })
    }

    /// When a placement may next ask a paired peer that is silent for
    /// `harness`, if one is.
    pub(crate) fn silent_peer_due(&self, harness: &HarnessKind) -> Option<Instant> {
        let (harness, book) = (adapter(harness), self.peers.snapshot());
        lock(&self.capacity_index.1.0)
            .iter()
            .filter(|(peer, silence)| book.is_paired(**peer) && silence.adapters.contains(&harness))
            .map(|(_, silence)| silence.asked + PROBE_BOUND)
            .min()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::num::NonZeroU16;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use fabric_core::managed::placement::{Exclusion, Verdict};
    use fabric_core::managed::{
        JobPolicy, ManagedJob, PlacementDecision, RecoveryPolicy, ResourceRef, RestartPolicy,
        SecretName, SecretRef, SecretScope,
    };
    use fabric_core::path::AbsPath;
    use fabric_net::rpc::Advertise;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::watch;

    use super::super::super::{PROBE_BOUND_MS, probe_of};
    use super::super::PlacementAsk;
    use super::*;
    use crate::fake_tool::WARM_GUARD;
    use crate::launch::fixture::World;
    use crate::ops::tests::{node, node_at};
    use crate::tool_env::ToolEnv;

    /// Carries bytes to `to` while `open`. Closed, it keeps every connection
    /// and holds what was sent, as a suspended machine does.
    async fn link(to: SocketAddr, open: watch::Receiver<bool>) -> SocketAddr {
        async fn carry(
            mut from: impl AsyncReadExt + Unpin,
            mut to: impl AsyncWriteExt + Unpin,
            mut open: watch::Receiver<bool>,
        ) {
            let mut bytes = vec![0; 1 << 14];
            while let Ok(n @ 1..) = from.read(&mut bytes).await {
                if open.wait_for(|open| *open).await.is_err()
                    || to.write_all(&bytes[..n]).await.is_err()
                {
                    return;
                }
            }
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((near, _)) = listener.accept().await {
                let open = open.clone();
                tokio::spawn(async move {
                    let (from_near, to_near) = near.into_split();
                    let (from_far, to_far) = TcpStream::connect(to).await.unwrap().into_split();
                    tokio::join!(
                        carry(from_near, to_far, open.clone()),
                        carry(from_far, to_near, open)
                    );
                });
            }
        });
        addr
    }

    /// A machine that takes connections and answers none, and their number.
    async fn mute() -> (SocketAddr, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dials = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&dials);
        tokio::spawn(async move {
            let mut kept = Vec::new();
            while let Ok((connection, _)) = listener.accept().await {
                kept.push(connection);
                count.fetch_add(1, Ordering::SeqCst);
            }
        });
        (addr, dials)
    }

    fn pair(node: &Node, peer: NodeId, addr: Option<SocketAddr>) {
        node.peers
            .update(|book| book.pair(peer, addr.map(Into::into)))
            .unwrap();
    }

    /// This machine and a far one behind a link the test can stop. Each has
    /// one slot, and an attempt that never ends holds the one here.
    struct Machines {
        near: Arc<Node>,
        far: Arc<Node>,
        world: World,
        open: watch::Sender<bool>,
        _dirs: [tempfile::TempDir; 2],
    }

    impl Machines {
        async fn new() -> Self {
            let ((near_dir, near), (far_dir, far)) = (node(), node());
            tokio::spawn(Arc::clone(&far).run());
            let (open, carries) = watch::channel(true);
            let addr = link(far.local_addr().unwrap(), carries).await;
            pair(&far, near.id, None);
            pair(&near, far.id, Some(addr));
            near.session(far.id).await.unwrap();
            let world = full(&near, far.id).await;
            Self {
                near,
                far,
                world,
                open,
                _dirs: [near_dir, far_dir],
            }
        }
    }

    /// One slot on each machine, and the one on `near` taken.
    async fn full(near: &Node, far: NodeId) -> World {
        let mut world = World::new();
        world.authority = near.authority.clone();
        let held = world.created("held").await;
        let slots = HashMap::from([near.id, far].map(|node| (node, NonZeroU16::MIN)));
        world
            .authority
            .with_journal(false, |journal| {
                journal.set_runner_limits(Some(Arc::new(slots)));
                Ok(())
            })
            .await
            .unwrap();
        let attempt = world.granted(held, near.id).await;
        world.started(held, attempt).await;
        world
    }

    async fn place(node: &Arc<Node>, job: &ManagedJob) -> PlacementDecision {
        let ask = PlacementAsk::initial(job).unwrap();
        node.place_job(job, &ask).await
    }

    async fn job(world: &World, key: &str) -> ManagedJob {
        world.state(world.created(key).await).await.job
    }

    /// How this machine would reach `peer` now.
    fn endpoint(node: &Node, peer: NodeId) -> Endpoint {
        let book = node.peers.snapshot();
        let addresses = book.get(peer).unwrap().addrs();
        Endpoint::new(addresses, node.open_session(peer).as_ref())
    }

    /// As an ask that began `ago` and ran out would leave it.
    fn silent(node: &Node, peer: NodeId, harness: &HarnessKind, ago: Duration) {
        node.capacity_index.1.note(
            &probe_of(peer, None, PROBE_BOUND_MS),
            harness,
            &endpoint(node, peer),
            Instant::now().checked_sub(ago).unwrap(),
        );
    }

    fn holds(node: &Node, peer: NodeId, harness: &HarnessKind) -> bool {
        let now = endpoint(node, peer);
        node.capacity_index.1.holds(peer, &now, harness)
    }

    fn eligible(decision: &PlacementDecision, node: NodeId) -> bool {
        matches!(verdict(decision, node), Some(Verdict::Eligible { .. }))
    }

    fn verdict(decision: &PlacementDecision, node: NodeId) -> Option<&Verdict> {
        let candidate = decision.candidates.iter().find(|c| c.node == node)?;
        Some(&candidate.verdict)
    }

    /// Every slot is taken and one machine is silent. The first placement
    /// sits out its bound, and each later one takes the full machine's
    /// answer and says nothing about the one it did not ask.
    #[tokio::test]
    async fn a_queue_waits_for_a_silent_machine_once() {
        let m = Machines::new().await;
        m.open.send_replace(false);
        let first = place(&m.near, &job(&m.world, "first").await).await;
        assert!(matches!(
            verdict(&first, m.far.id),
            Some(Verdict::Excluded { reasons })
                if matches!(reasons[..], [Exclusion::NoAnswer { .. }])
        ));
        let started = Instant::now();
        for key in ["second", "third", "fourth"] {
            let next = place(&m.near, &job(&m.world, key).await).await;
            assert_eq!(next.chosen, Some(m.near.id));
            assert_eq!(verdict(&next, m.far.id), None);
        }
        assert!(started.elapsed() < PROBE_BOUND, "{:?}", started.elapsed());
    }

    /// The dial fails after a second, long before the bound ends. Each later
    /// placement would wait that second too.
    #[tokio::test]
    async fn a_dial_that_fails_late_is_a_silence() {
        let (_dir, near) = node();
        let far = NodeId::from_bytes([9; 32]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        pair(&near, far, listener.local_addr().ok());
        tokio::spawn(async move {
            while let Ok((connection, _)) = listener.accept().await {
                tokio::time::sleep(Duration::from_secs(1)).await;
                drop(connection);
            }
        });
        let world = full(&near, far).await;
        let job = job(&world, "job").await;
        assert!(verdict(&place(&near, &job).await, far).is_some());
        assert_eq!(verdict(&place(&near, &job).await, far), None);
    }

    /// A job that only the silent machine can run waits for it, by a pin or
    /// because no other machine meets its requirements.
    #[tokio::test]
    async fn a_silence_never_turns_away_a_job_only_that_machine_can_run() {
        let m = Machines::new().await;
        let name = "FABRIC_TEST_SILENCE_FAR_ONLY";
        let secrets = m.far.cfg.state.root().join("secrets");
        std::fs::create_dir_all(&secrets).unwrap();
        std::fs::write(secrets.join(name), "test").unwrap();
        std::fs::set_permissions(secrets.join(name), PermissionsExt::from_mode(0o600)).unwrap();
        let mut pinned = job(&m.world, "pinned").await;
        pinned.policy.placement.pin = Some(m.far.id);
        let mut secret = job(&m.world, "secret").await;
        secret.policy.secrets = vec![SecretRef {
            name: SecretName::parse(name).unwrap(),
            scope: SecretScope::node_any(),
        }];
        for only_far in [pinned, secret] {
            // Asked a moment ago, and long enough ago for another turn.
            for ago in [Duration::ZERO, PROBE_BOUND * 2] {
                silent(&m.near, m.far.id, &only_far.intent.harness, ago);
                m.open.send_replace(false);
                let (decision, ()) = tokio::join!(place(&m.near, &only_far), async {
                    tokio::time::sleep(SIGN * 5).await;
                    m.open.send_replace(true);
                });
                assert_eq!(decision.chosen, Some(m.far.id), "{decision:?}");
            }
        }
    }

    /// Nothing commits while the create waits, and the ask of its placement
    /// is over, so only another ask finds out that the machine is back. The
    /// create ahead of it waits for the slot here and needs no other machine.
    #[tokio::test]
    async fn a_waiting_create_gets_a_silent_machine_when_it_is_back() {
        let m = Machines::new().await;
        m.open.send_replace(false);
        let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
        policy.placement.pin = Some(m.near.id);
        m.world.created_with_policy("waits-longer", policy).await;
        let waiting = m.world.created("waiting").await;
        tokio::spawn(crate::dispatch::run(Arc::clone(&m.near)));
        let harness = m.world.state(waiting).await.job.intent.harness;
        while !holds(&m.near, m.far.id, &harness) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(m.world.state(waiting).await.attempts.is_empty());
        m.open.send_replace(true);
        let placed = async {
            loop {
                if let Some(attempt) = m.world.state(waiting).await.attempts.first() {
                    return attempt.resource.clone();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let resource = tokio::time::timeout(Duration::from_secs(3), placed)
            .await
            .expect("the machine is back and the create still waits");
        assert_eq!(resource, ResourceRef::Node { node: m.far.id });
    }

    /// The machine was away for so short that its session lives on. Nothing
    /// arrives when it is back, only the answer to an ask no one waits for.
    #[tokio::test]
    async fn a_late_answer_ends_a_silence_and_wakes_the_dispatcher() {
        let m = Machines::new().await;
        let (first, second) = (job(&m.world, "first").await, job(&m.world, "second").await);
        m.open.send_replace(false);
        silent(&m.near, m.far.id, &first.intent.harness, PROBE_BOUND);
        let arrival = m.near.arrivals.notified();
        assert_eq!(verdict(&place(&m.near, &first).await, m.far.id), None);
        m.open.send_replace(true);
        tokio::time::timeout(PROBE_BOUND, arrival)
            .await
            .expect("the answer woke nobody");
        assert!(eligible(&place(&m.near, &second).await, m.far.id));
    }

    /// The machine is back but slow to answer. Its new session, which either
    /// side can open, is enough for the placement to wait for the answer.
    #[tokio::test]
    async fn a_new_session_ends_a_silence() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        // The answer from here takes 1 s, which is the time to open a session.
        let tools = |seconds: u8| {
            let bin = root.join(format!("bin{seconds}"));
            std::fs::create_dir(&bin).unwrap();
            let script =
                format!("#!/bin/sh\n{WARM_GUARD}sleep {seconds}\necho codex-cli 0.155.1\n");
            crate::fake_tool::write(&bin.join("codex"), &script);
            let path = std::env::join_paths([bin.as_path(), "/bin".as_ref()]).unwrap();
            ToolEnv::from_vars(|name| (name == "PATH").then(|| path.clone()))
        };
        let (here, there) = (tools(1), tools(3));
        for far_connects in [false, true] {
            let at = |name: &str| root.join(format!("{name}{far_connects}"));
            let near = node_at(&at("near"), &at("near-state"), here.clone());
            let far = node_at(&at("far"), &at("far-state"), there.clone());
            for (node, peer) in [(&near, &far), (&far, &near)] {
                tokio::spawn(Arc::clone(node).run());
                pair(node, peer.id, Some(peer.local_addr().unwrap()));
            }
            let mut job = job(&World::new(), "job").await;
            job.intent.harness = HarnessKind::Codex;
            silent(&near, far.id, &job.intent.harness, PROBE_BOUND * 2);
            if far_connects {
                far.session(near.id).await.unwrap();
            }
            let decision = place(&near, &job).await;
            assert!(eligible(&decision, far.id), "{far_connects} {decision:?}");
        }
    }

    /// A slow machine is a candidate of every placement, even when it needs
    /// most of the bound.
    #[tokio::test]
    async fn a_slow_machine_that_answers_is_never_silent() {
        let m = Machines::new().await;
        for key in ["first", "second"] {
            let job = job(&m.world, key).await;
            m.open.send_replace(false);
            let answer = async {
                tokio::time::sleep(PROBE_BOUND / 2 + Duration::from_millis(500)).await;
                m.open.send_replace(true);
            };
            let (decision, ()) = tokio::join!(place(&m.near, &job), answer);
            assert!(eligible(&decision, m.far.id), "{decision:?}");
        }
    }

    /// A machine asked at the middle of the round had half the bound, which
    /// a slow machine can need. Its silence is not remembered.
    #[tokio::test]
    async fn a_machine_asked_late_in_a_round_is_not_silent_yet() {
        let Machines {
            near,
            far,
            world,
            open,
            _dirs,
        } = Machines::new().await;
        let asked_late = NodeId::from_bytes([9; 32]);
        pair(&near, asked_late, Some(mute().await.0));
        open.send_replace(false);
        let job = job(&world, "job").await;
        let harness = &job.intent.harness;
        near.capacity_index.record(
            &probe_of(asked_late, None, 0),
            harness,
            endpoint(&near, asked_late),
            Instant::now(),
        );
        let decision = place(&near, &job).await;
        assert!(verdict(&decision, asked_late).is_some());
        assert!(holds(&near, far.id, harness));
        assert!(!holds(&near, asked_late, harness));
    }

    /// The silence was about the old address, so the next placement asks at
    /// the new one and waits for the answer.
    #[tokio::test]
    async fn a_new_address_ends_a_silence() {
        let ((_near_dir, near), (_far_dir, far)) = (node(), node());
        tokio::spawn(Arc::clone(&far).run());
        pair(&far, near.id, None);
        pair(&near, far.id, Some(mute().await.0));
        let world = World::new();
        let job = job(&world, "job").await;
        silent(&near, far.id, &job.intent.harness, Duration::ZERO);
        pair(&near, far.id, far.local_addr().ok());
        let decision = place(&near, &job).await;
        assert!(eligible(&decision, far.id), "{decision:?}");
    }

    /// With nothing waiting, only a placement asks: once, when the last ask
    /// is over for as long as an ask can last.
    #[tokio::test]
    async fn nobody_asks_a_silent_machine_while_nothing_waits() {
        let (_dir, near) = node();
        let far = NodeId::from_bytes([9; 32]);
        let (addr, dials) = mute().await;
        pair(&near, far, Some(addr));
        let world = World::new();
        let job = job(&world, "job").await;
        for (ago, asks) in [(PROBE_BOUND, 0), (PROBE_BOUND * 2, 1)] {
            silent(&near, far, &job.intent.harness, ago);
            for _ in 0..3 {
                assert_eq!(place(&near, &job).await.chosen, Some(near.id));
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
            assert_eq!(dials.load(Ordering::SeqCst), asks);
            // Asks can share a dial, so the dials alone do not count them.
            let silences = &near.capacity_index.1;
            assert_eq!(silences.rested(far, Instant::now(), PROBE_BOUND), asks == 0);
        }
        assert!(near.silent_peer_due(&job.intent.harness).is_some());
        near.peers.update(|book| assert!(book.unpair(far))).unwrap();
        assert!(near.silent_peer_due(&job.intent.harness).is_none());
    }

    #[tokio::test]
    async fn adapters_are_silent_apart() {
        let (_dir, near) = node();
        let far = NodeId::from_bytes([9; 32]);
        pair(&near, far, Some(mute().await.0));
        let [codex, claude] = [HarnessKind::Codex, HarnessKind::ClaudeCode];
        silent(&near, far, &codex, Duration::ZERO);
        assert!(!holds(&near, far, &claude));
        silent(&near, far, &claude, Duration::ZERO);
        let advert = near
            .own_advert(&Advertise {
                job: fabric_core::id::JobId::from_bytes([1; 16]),
                harness: codex.clone(),
                root: AbsPath::parse("/").unwrap(),
                snapshot: None,
                secrets: Vec::new(),
            })
            .await;
        let answer = probe_of(far, Some(&advert), 1);
        near.capacity_index
            .1
            .note(&answer, &codex, &endpoint(&near, far), Instant::now());
        assert!(!holds(&near, far, &codex));
        assert!(holds(&near, far, &claude));
    }

    /// A paid worker may start when every steady slot is taken. A job that
    /// may start one still asks the silent machine first, as every job did.
    #[tokio::test]
    async fn a_job_that_may_start_a_paid_worker_waits_for_a_silent_machine() {
        let (_dir, near) = node();
        let cfg = near.cfg.clone();
        drop(near);
        let [far, primary, spare] = [9, 10, 11].map(|n| NodeId::from_bytes([n; 32]));
        std::fs::write(
            cfg.state.root().join("capsule-pool.toml"),
            format!(
                "command = [\"/usr/bin/false\"]\nttl_ms = 120000\n[routes]\n\"{primary}\" = \
                 \"{spare}\"\n[overflow]\nprimaries = [\"{primary}\"]\ndisk_bytes = 4294967296\n"
            ),
        )
        .unwrap();
        let near = Node::start(cfg).unwrap();
        let (addr, _dials) = mute().await;
        pair(&near, far, Some(addr));
        let world = full(&near, far).await;
        let steady = job(&world, "steady").await;
        let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
        policy.recovery = RecoveryPolicy::RestartFromAcknowledged;
        let paid = world.created_with_policy("paid", policy).await;
        let paid = world.state(paid).await.job;
        silent(&near, far, &steady.intent.harness, Duration::ZERO);
        assert_eq!(verdict(&place(&near, &steady).await, far), None);
        assert!(matches!(
            verdict(&place(&near, &paid).await, far),
            Some(Verdict::Excluded { .. })
        ));
    }
}
