//! Machines that did not answer an ask in time, and the asks in the
//! background that find out when one of them is back.
//!
//! Invariant: a silence only decides whom a placement waits for. It is
//! never an answer, a candidate or a reason to refuse. A placement that no
//! other eligible machine answered asks the silent one itself and waits.
//! Only an answer or another address ends a silence. A heartbeat or a new
//! session shows that the daemon lives, not that it answers this ask.

use std::sync::Mutex;

use fabric_net::peers::HostPort;
use fabric_net::rpc::Advertise;
use fabric_net::wire::AdvertWire;
use tokio::sync::watch;
use tokio::time::Instant;

use super::super::{ProbePeers, probe_of};
use super::{
    Arc, Duration, Endpoint, HarnessKind, MAX_CANDIDATES, Node, NodeId, PROBE_BOUND, adapter, lock,
};

/// The first pause between two asks in the background. Each next one is
/// twice as long, up to `LAST_PAUSE`: a machine that comes back in a pause
/// must not be found much later than by asking without one.
const FIRST_PAUSE: Duration = Duration::from_millis(250);
const LAST_PAUSE: Duration = Duration::from_secs(1);

/// An ask that fails this fast, as at a refused connection, costs a
/// placement little and is no silence.
const FAST: Duration = Duration::from_millis(500);

/// The silences of one authority, and what its dispatcher and the asks in
/// the background tell each other.
#[derive(Default)]
pub(crate) struct Silences {
    known: Mutex<Known>,
    ended: watch::Sender<u64>,
}

#[derive(Default)]
struct Known {
    silences: Vec<Silence>,
    /// How many silences began, the last one's `id`.
    begun: u64,
    /// Whether a dispatch pass runs, or the last one left a create waiting
    /// for a slot. Under the lock of the silences: the end of a watch and
    /// the start of the next one then never miss each other.
    work_waits: bool,
}

/// One machine and the one adapter it did not answer for.
struct Silence {
    id: u64,
    peer: NodeId,
    harness: HarnessKind,
    addresses: Vec<HostPort>,
    /// When its last ask ended.
    asked: Instant,
    /// Whether a task asks for it again in the background.
    watched: bool,
    turn: Turn,
}

/// Held during an ask in the background. The silences of one machine share
/// it, so the machine gets one ask at a time.
type Turn = Arc<tokio::sync::Mutex<()>>;

/// What a watch needs to know about its silence.
struct Watch {
    id: u64,
    turn: Turn,
    /// How long ago the last ask ended.
    since: Duration,
}

/// What one ask came to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Outcome {
    /// The machine answered.
    Answered,
    /// It let the ask run on without an answer.
    Silent,
    /// The ask failed fast.
    Failed,
}

impl Outcome {
    /// An ask can fail before the bound ends and still cost seconds, as when
    /// a dial waits for QUIC and is then refused on TCP. That is a silence.
    pub(super) fn of(answered: bool, after: Duration) -> Self {
        if answered {
            Self::Answered
        } else if after > FAST {
            Self::Silent
        } else {
            Self::Failed
        }
    }
}

impl Silences {
    /// Counts the silences that ended, for the dispatcher to wait on.
    pub(crate) fn ended(&self) -> watch::Receiver<u64> {
        self.ended.subscribe()
    }

    /// The dispatcher says whether it has work: always while a pass runs,
    /// and after it for as long as a create waits for a slot.
    pub(crate) fn work_waits(&self, waits: bool) {
        lock(&self.known).work_waits = waits;
    }

    /// Whether `peer`, at these addresses, was last silent for `harness`.
    pub(super) fn holds(
        &self,
        peer: NodeId,
        addresses: &[HostPort],
        harness: &HarnessKind,
    ) -> bool {
        lock(&self.known)
            .silences
            .iter()
            .any(|s| s.is_for(peer, harness) && s.addresses == addresses)
    }

    /// Takes in what one ask came to.
    pub(super) fn note(
        &self,
        peer: NodeId,
        addresses: &[HostPort],
        harness: &HarnessKind,
        outcome: Outcome,
    ) {
        match outcome {
            Outcome::Silent => self.begin(peer, addresses, harness),
            Outcome::Answered => {
                if self.end(peer, harness) {
                    tracing::info!(%peer, "a silent machine answers again");
                    self.tell();
                }
            }
            Outcome::Failed => {
                self.end(peer, harness);
            }
        }
    }

    fn begin(&self, peer: NodeId, addresses: &[HostPort], harness: &HarnessKind) {
        let mut known = lock(&self.known);
        let Known {
            silences, begun, ..
        } = &mut *known;
        if let Some(silence) = silences.iter_mut().find(|s| s.is_for(peer, harness)) {
            silence.addresses = addresses.to_vec();
            silence.asked = Instant::now();
            return;
        }
        tracing::info!(%peer, "a machine did not answer in time, placements no longer wait for it");
        let same = silences.iter().find(|s| s.peer == peer);
        let turn = same.map_or_else(Turn::default, |s| Arc::clone(&s.turn));
        if silences.len() >= MAX_CANDIDATES {
            silences.remove(0);
        }
        *begun += 1;
        silences.push(Silence {
            id: *begun,
            peer,
            harness: adapter(harness),
            addresses: addresses.to_vec(),
            asked: Instant::now(),
            watched: false,
            turn,
        });
    }

    /// Drops a silence. Its watch ends when it finds it gone.
    fn end(&self, peer: NodeId, harness: &HarnessKind) -> bool {
        let silences = &mut lock(&self.known).silences;
        let at = silences.iter().position(|s| s.is_for(peer, harness));
        at.map(|at| silences.remove(at)).is_some()
    }

    fn tell(&self) {
        self.ended
            .send_modify(|count| *count = count.wrapping_add(1));
    }

    /// Marks a silence as watched, unless it is watched or gone.
    fn watch(&self, peer: NodeId, harness: &HarnessKind) -> Option<Watch> {
        let silences = &mut lock(&self.known).silences;
        let silence = silences.iter_mut().find(|s| s.is_for(peer, harness))?;
        (!std::mem::replace(&mut silence.watched, true)).then(|| Watch {
            id: silence.id,
            turn: Arc::clone(&silence.turn),
            since: silence.asked.elapsed(),
        })
    }

    /// Whether the watch of a silence goes on: only while work waits.
    fn goes_on(&self, id: u64) -> bool {
        let mut known = lock(&self.known);
        let waits = known.work_waits;
        let silence = known.silences.iter_mut().find(|s| s.id == id);
        silence.is_some_and(|silence| {
            silence.watched = waits;
            waits
        })
    }
}

impl Silence {
    fn is_for(&self, peer: NodeId, harness: &HarnessKind) -> bool {
        self.peer == peer && self.harness == adapter(harness)
    }
}

impl Node {
    /// Asks a silent machine again without anybody waiting for the answer,
    /// after each pause for as long as work waits. A placement that comes
    /// more than `PROBE_BOUND` after the last ask starts with one at once,
    /// so a machine is also noticed when no create ever has to wait.
    pub(super) fn watch_silent(self: &Arc<Self>, peer: NodeId, ask: &Advertise) {
        let watch = self.capacity_index.silences().watch(peer, &ask.harness);
        let Some(Watch { id, turn, since }) = watch else {
            return;
        };
        let mut now = since >= PROBE_BOUND;
        let (node, ask) = (Arc::clone(self), ask.clone());
        tokio::spawn(async move {
            let mut pause = FIRST_PAUSE;
            loop {
                if now && node.ask_silent(peer, &ask, &turn).await != Outcome::Silent {
                    return;
                }
                now = true;
                tokio::time::sleep(pause).await;
                pause = (pause * 2).min(LAST_PAUSE);
                if !node.capacity_index.silences().goes_on(id) {
                    return;
                }
            }
        });
    }

    async fn ask_silent(self: &Arc<Self>, peer: NodeId, ask: &Advertise, turn: &Turn) -> Outcome {
        let _turn = turn.lock().await;
        let index = &self.capacity_index;
        let book = self.peers.snapshot();
        let addresses = book.get(peer).map_or(&[][..], |entry| entry.addrs());
        if !index.silences().holds(peer, addresses, &ask.harness) {
            // Another address, or gone: the next placement asks it in line.
            index.silences().end(peer, &ask.harness);
            index.silences().tell();
            return Outcome::Failed;
        }
        let started = Instant::now();
        let advert = self.advert_from(peer, ask).await;
        let waited = started.elapsed();
        let outcome = Outcome::of(advert.is_some(), waited);
        let probe_ms = u32::try_from(waited.as_millis()).unwrap_or(u32::MAX);
        index.record(
            &probe_of(peer, advert.as_ref(), probe_ms),
            &ask.harness,
            Endpoint::new(addresses, self.open_session(peer).as_ref()),
            Instant::now(),
        );
        index
            .silences()
            .note(peer, addresses, &ask.harness, outcome);
        outcome
    }

    async fn advert_from(self: &Arc<Self>, peer: NodeId, ask: &Advertise) -> Option<AdvertWire> {
        let answer = || {
            let ask = self.peer_probe(peer, ask.clone(), ProbePeers::DialIfNeeded);
            async move { tokio::time::timeout(PROBE_BOUND, ask).await.ok().flatten() }
        };
        if self.open_session(peer).is_none() {
            // The machine may reach us first. Do not sit out a dial that
            // began while it was away.
            tokio::select! {
                answer = answer() => return answer,
                () = self.arrived(peer) => {}
            }
        }
        answer().await
    }

    async fn arrived(&self, peer: NodeId) {
        loop {
            let arrival = self.arrivals.notified();
            if self.open_session(peer).is_some() {
                return;
            }
            arrival.await;
        }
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::super::PlacementAsk;
    use super::*;
    use crate::launch::fixture::World;
    use crate::ops::tests::node;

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

    /// As an ask that ran out would leave it.
    fn silent(node: &Node, peer: NodeId, harness: &HarnessKind) {
        let book = node.peers.snapshot();
        let addresses = book.get(peer).unwrap().addrs();
        let silences = node.capacity_index.silences();
        silences.note(peer, addresses, harness, Outcome::Silent);
    }

    fn advertise(job: &ManagedJob, harness: HarnessKind) -> Advertise {
        Advertise {
            job: job.id,
            harness,
            root: AbsPath::parse("/").unwrap(),
            snapshot: None,
            secrets: Vec::new(),
        }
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
                tokio::time::sleep(FAST * 2).await;
                drop(connection);
            }
        });
        let world = full(&near, far).await;
        let job = job(&world, "job").await;
        assert!(verdict(&place(&near, &job).await, far).is_some());
        assert_eq!(verdict(&place(&near, &job).await, far), None);
    }

    /// A job that only the silent machine can run asks it in line, by a pin
    /// or because no other machine meets its requirements.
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
            silent(&m.near, m.far.id, &only_far.intent.harness);
            let decision = place(&m.near, &only_far).await;
            assert_eq!(decision.chosen, Some(m.far.id), "{decision:?}");
        }
    }

    /// Nothing commits while the create waits, so only the asks in the
    /// background can find out that the machine is back.
    #[tokio::test]
    async fn a_waiting_create_gets_a_silent_machine_when_it_is_back() {
        let m = Machines::new().await;
        m.open.send_replace(false);
        let waiting = m.world.created("waiting").await;
        tokio::spawn(crate::dispatch::run(Arc::clone(&m.near)));
        let harness = m.world.state(waiting).await.job.intent.harness;
        let book = m.near.peers.snapshot();
        let addresses = book.get(m.far.id).unwrap().addrs();
        let silences = m.near.capacity_index.silences();
        while !silences.holds(m.far.id, addresses, &harness) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Past the first pause, so an ask in the background went out too.
        tokio::time::sleep(LAST_PAUSE).await;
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
        let resource = tokio::time::timeout(PROBE_BOUND * 2, placed)
            .await
            .expect("the machine is back and the create still waits");
        assert_eq!(resource, ResourceRef::Node { node: m.far.id });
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
            assert!(
                matches!(verdict(&decision, m.far.id), Some(Verdict::Eligible { .. })),
                "{decision:?}"
            );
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
        let book = near.peers.snapshot();
        let addresses = |peer| book.get(peer).unwrap().addrs();
        near.capacity_index.record(
            &probe_of(asked_late, None, 0),
            harness,
            Endpoint::new(addresses(asked_late), None),
            Instant::now(),
        );
        let decision = place(&near, &job).await;
        assert!(verdict(&decision, asked_late).is_some());
        let silences = near.capacity_index.silences();
        assert!(silences.holds(far.id, addresses(far.id), harness));
        assert!(!silences.holds(asked_late, addresses(asked_late), harness));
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
        silent(&near, far.id, &job.intent.harness);
        pair(&near, far.id, far.local_addr().ok());
        let decision = place(&near, &job).await;
        assert!(
            matches!(verdict(&decision, far.id), Some(Verdict::Eligible { .. })),
            "{decision:?}"
        );
    }

    /// With nothing waiting, only a placement asks: once, when the last ask
    /// is as old as the bound.
    #[tokio::test]
    async fn nobody_asks_a_silent_machine_while_nothing_waits() {
        let (_dir, near) = node();
        let far = NodeId::from_bytes([9; 32]);
        let (addr, dials) = mute().await;
        pair(&near, far, Some(addr));
        let world = World::new();
        let job = job(&world, "job").await;
        silent(&near, far, &job.intent.harness);
        assert_eq!(place(&near, &job).await.chosen, Some(near.id));
        tokio::time::sleep(LAST_PAUSE).await;
        assert_eq!(dials.load(Ordering::SeqCst), 0);
        for silence in &mut lock(&near.capacity_index.silences().known).silences {
            silence.asked = silence.asked.checked_sub(PROBE_BOUND).unwrap();
        }
        assert_eq!(place(&near, &job).await.chosen, Some(near.id));
        tokio::time::sleep(PROBE_BOUND + LAST_PAUSE).await;
        assert_eq!(dials.load(Ordering::SeqCst), 1);
    }

    /// Two adapters went unanswered on one machine. Each is remembered on
    /// its own, and the machine still gets one ask at a time.
    #[tokio::test]
    async fn adapters_are_silent_apart_and_share_one_ask_at_a_time() {
        let m = Machines::new().await;
        m.open.send_replace(false);
        let job = job(&m.world, "job").await;
        let silences = m.near.capacity_index.silences();
        silences.work_waits(true);
        for harness in [HarnessKind::Codex, HarnessKind::ClaudeCode] {
            silent(&m.near, m.far.id, &harness);
            m.near.watch_silent(m.far.id, &advertise(&job, harness));
        }
        let noted = Instant::now();
        tokio::time::sleep(PROBE_BOUND + LAST_PAUSE).await;
        let asked = |s: &&Silence| s.asked > noted;
        assert_eq!(
            lock(&silences.known).silences.iter().filter(asked).count(),
            1
        );
        let book = m.near.peers.snapshot();
        let addresses = book.get(m.far.id).unwrap().addrs();
        silences.note(m.far.id, addresses, &HarnessKind::Codex, Outcome::Answered);
        assert!(!silences.holds(m.far.id, addresses, &HarnessKind::Codex));
        assert!(silences.holds(m.far.id, addresses, &HarnessKind::ClaudeCode));
    }

    /// The machine comes back and connects to this one, while an ask still
    /// hangs in a dial that began when it was away.
    #[tokio::test]
    async fn a_machine_that_connects_by_itself_is_asked_at_once() {
        let ((_near_dir, near), (_far_dir, far)) = (node(), node());
        let (addr, dials) = mute().await;
        pair(&near, far.id, Some(addr));
        pair(&far, near.id, near.local_addr().ok());
        for node in [&near, &far] {
            tokio::spawn(Arc::clone(node).run());
        }
        let world = World::new();
        let job = job(&world, "job").await;
        let silences = near.capacity_index.silences();
        silences.work_waits(true);
        silent(&near, far.id, &job.intent.harness);
        let mut ended = silences.ended();
        near.watch_silent(far.id, &advertise(&job, job.intent.harness.clone()));
        while dials.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        far.session(near.id).await.unwrap();
        tokio::time::timeout(LAST_PAUSE, ended.changed())
            .await
            .expect("the ask sat out its dial")
            .unwrap();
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
        silent(&near, far, &steady.intent.harness);
        assert_eq!(verdict(&place(&near, &steady).await, far), None);
        assert!(matches!(
            verdict(&place(&near, &paid).await, far),
            Some(Verdict::Excluded { .. })
        ));
    }
}
