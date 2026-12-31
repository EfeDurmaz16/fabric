//! The node process: one per state directory, holding the store, the job
//! ledgers, the network endpoint and the control socket.
//!
//! Invariant: exactly one process serves a state directory. It takes an
//! exclusive lock on `daemon.lock` before it opens anything else and keeps
//! it for its whole life, so the store's single writer, the ledger files'
//! single appender and the supervisor of every harness this node launched
//! are the same process (ADR 0003, Who supervises the harness). A session
//! with a peer exists only after the pinned TLS handshake and the hello
//! (ADR 0013), and every session both calls and serves, so either node can
//! ask the other for chunks over the connection one of them dialed. A peer
//! holds at most one live session per direction: a new connection dialed
//! the same way as a live one closes the older, so the per-session work
//! caps bound what a paired peer can run here, and dials to one peer are
//! made one at a time, so this node never displaces a session it is using.

mod standby;

pub use standby::Standby;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use fabric_client::api::{self, Answer, ClientEnv, Event, Request};
use fabric_core::id::{JobId, NodeId};
use fabric_net::endpoint::{DialOrder, Endpoint};
use fabric_net::identity::NodeIdentity;
use fabric_net::peers::Peers;
use fabric_net::rpc::{RpcError, ServeLimits, Service, Session};
use fabric_net::tls::Trust;
use fabric_net::transport::{Connection, TransportError};
use fabric_net::wire::VersionText;
use fabric_store::objects::ChunkParams;
use fabric_store::store::{Store, StoreError};
use tokio::net::UnixListener;

use crate::error::NodeError;
use crate::harnesses::{HarnessConfig, HarnessEnv};
use crate::job::Job;
use crate::listeners::{Listeners, accept_on};
use crate::paths::StateDir;
use crate::tool_env::ToolEnv;

/// The longest Unix socket path every supported system binds: macOS allows 103 bytes.
pub const MAX_SOCKET_PATH: usize = 104;

/// How long the hello may take on a new connection.
pub const HELLO_DEADLINE: Duration = Duration::from_secs(10);

/// How long a start waits for a daemon that holds the state directory to
/// let it go: one that was just stopped holds it until it has shut down
/// (issue #28, gate finding F14).
pub const STOPPING_DAEMON_WAIT: Duration = Duration::from_secs(5);

/// How often a start that waits tries the lock again.
const LOCK_POLL: Duration = Duration::from_millis(50);

/// What a node is started with.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    /// The state directory.
    pub state: StateDir,
    /// The user's home, resolved to its physical path.
    pub home: PathBuf,
    /// Where both transports listen.
    pub listen: SocketAddr,
    /// Which wires a dial tries.
    pub dial: DialOrder,
    /// The environment the daemon was started with, for work no client
    /// asked for and for a request that sends none, until a local client
    /// sends one.
    pub env: ToolEnv,
    /// Where the node exports its spans; `None` exports nothing and
    /// builds no span (ADR 0031).
    pub otlp: Option<crate::otel::OtlpEndpoint>,
}

/// What a peer said of itself in its last hello.
#[derive(Debug, Clone)]
pub(crate) struct Greeted {
    pub(crate) version: VersionText,
    /// Whether it speaks this node's protocol.
    pub(crate) understood: bool,
}

/// A running node.
pub struct Node {
    pub(crate) cfg: NodeConfig,
    pub(crate) id: NodeId,
    pub(crate) version: VersionText,
    pub(crate) peers: Arc<Peers>,
    /// The store; each task works on a handle of its own (`with_store`).
    pub(crate) store: Store,
    /// Which snapshots tasks of this node fetch now.
    pub(crate) turns: crate::transfer::Turns,
    /// Compressed object payload served by this node, including manifests.
    #[cfg(test)]
    pub(crate) served_bytes: std::sync::atomic::AtomicU64,
    pub(crate) jobs: tokio::sync::Mutex<BTreeMap<JobId, Arc<tokio::sync::Mutex<Job>>>>,
    pub(crate) broken: Mutex<BTreeMap<JobId, String>>,
    pub(crate) listeners: Listeners,
    sessions: Mutex<HashMap<NodeId, Arc<Session>>>,
    /// Advisory placement hints shared across jobs, discarded on restart.
    pub(crate) capacity_index: crate::placement::CapacityIndex,
    /// What this node knows of the agents installed here.
    pub(crate) readiness: crate::placement::Readiness,
    /// Every first live session may add capacity to the managed queue.
    pub(crate) arrivals: tokio::sync::Notify,
    /// The caps every session with one peer shares, so a peer that connects again gets no fresh ones.
    serve_limits: ServeLimits,
    /// The live session per peer and direction; a newer one closes the older.
    opened: Mutex<HashMap<(NodeId, Side), Arc<Session>>>,
    /// One gate per peer that a dial to it holds.
    dialing: Mutex<HashMap<NodeId, Arc<tokio::sync::Mutex<()>>>>,
    /// The peers a task dials because jobs still run there (`relink`).
    pub(crate) relinking: Mutex<BTreeSet<NodeId>>,
    /// Peers a dial has reached and that have not answered the hello yet.
    greeting: Mutex<BTreeSet<NodeId>>,
    pub(crate) harness_config: HarnessConfig,
    control: Mutex<Option<UnixListener>>,
    model_gate: Mutex<Option<UnixListener>>,
    pub(crate) recovered: tokio::sync::watch::Sender<bool>,
    /// Peers being caught up now, each with whether a session with it
    /// began since, so its catch-up runs once more when it ends.
    pub(crate) catching_up: Mutex<BTreeMap<NodeId, bool>>,
    /// Peers whose session began while start-up recovery ran; recovery
    /// catches up with each of them once it is done.
    pub(crate) waiting_catch_up: Mutex<BTreeSet<NodeId>>,
    /// Told when a call waits for a dial to a peer that is under way, so a
    /// background dial makes way for it (`copies`).
    pub(crate) wanted: tokio::sync::Notify,
    /// The suspended jobs each peer has not acknowledged (`copies`).
    pub(crate) owed: Mutex<BTreeMap<NodeId, crate::copies::Owed>>,
    /// The environment the last local client sent, which the node uses
    /// for work no client asks for (ADR 0018, The client's environment).
    client_env: Mutex<Option<ClientEnv>>,
    /// The peers only this node can open a connection to (`invite`).
    pub(crate) joined: Mutex<BTreeSet<NodeId>>,
    /// Woken when a way to one of them opened.
    pub(crate) rejoin: Arc<tokio::sync::Notify>,
    /// The peers behind an SSH connection of this node's.
    pub(crate) tunnels: crate::tunnel::Tunnels,
    /// The Fabric each peer ran when it last said hello.
    pub(crate) greeted: Mutex<HashMap<NodeId, Greeted>>,
    /// The managed authority, the one writer of the managed journal (ADR 0020).
    pub(crate) authority: crate::authority::Authority,
    /// Optional placement calibration, read once at startup.
    pub(crate) locality: Option<crate::authority_config::LocalityConfig>,
    pub(crate) prefetch: crate::prefetch::Receiver,
    pub(crate) seed_route: Option<crate::seed::Route>,
    /// One short-lived provider process for successive approved GC calls.
    pub(crate) gc_worker: crate::gc::Resident,
    /// Owner-configured Capsule runner leases, when enabled for this authority.
    pub(crate) capsule_pool: Option<crate::capsule_pool::Pool>,
    /// The attempts this node runs for an authority (the launch path).
    pub(crate) runner: Arc<crate::runner::Runner>,
    /// What this node keeps for another machine, and gave its own backup.
    pub(crate) backup: crate::backup::Backup,
    /// The verifier of the captures this node's authority records (ADR 0028).
    pub(crate) verifier: crate::recovery::Verifier,
    /// The span exporter, off unless `NodeConfig::otlp` names an endpoint.
    pub(crate) trace: crate::otel::Tracer,
    pub(crate) stop: crate::stop::Stop,
    _lock: File,
}

impl std::fmt::Debug for Node {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Node")
            .field("id", &self.id)
            .field("state", &self.cfg.state)
            .finish_non_exhaustive()
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Marks a peer as reached but not yet greeted, until dropped, so a dial
/// that is given up during the hello leaves no mark.
struct Greeting<'a> {
    marks: &'a Mutex<BTreeSet<NodeId>>,
    peer: NodeId,
}

impl<'a> Greeting<'a> {
    fn begin(marks: &'a Mutex<BTreeSet<NodeId>>, peer: NodeId) -> Self {
        lock(marks).insert(peer);
        Self { marks, peer }
    }
}

impl Drop for Greeting<'_> {
    fn drop(&mut self) {
        lock(self.marks).remove(&self.peer);
    }
}

impl Node {
    /// Takes the state directory, opens everything in it, binds the network and the control socket.
    ///
    /// Call it inside a tokio runtime: the transports and the socket register with it.
    pub fn start(cfg: NodeConfig) -> Result<Arc<Self>, NodeError> {
        let root = cfg.state.root();
        prepare_state_dir(root)?;
        let lock_file = take_lock(root, &cfg.state.lock(), STOPPING_DAEMON_WAIT)?;

        Self::start_locked(cfg, lock_file, None)
    }

    fn start_locked(
        cfg: NodeConfig,
        lock_file: File,
        existing: Option<NodeIdentity>,
    ) -> Result<Arc<Self>, NodeError> {
        let root = cfg.state.root();
        let policy = crate::authority_config::load(&cfg.state.authority_config())?;
        let prefetch = crate::prefetch::Receiver::load(&root.join("checkpoint-prefetch-from"))?;
        let seed_route = crate::seed::Route::load(&root.join("seed.toml"))?;
        let capsule_pool = crate::capsule_pool::Pool::load(&root.join("capsule-pool.toml"))?;
        crate::faults::arm()?;
        let standby = existing.is_some();
        let identity = match existing {
            Some(identity) => identity,
            None => NodeIdentity::load_or_generate(&cfg.state.node_key())?,
        };
        let peers = Peers::open(cfg.state.peers())?;
        name_self(&peers, identity.node_id());
        let store = if standby {
            Store::open(&cfg.state.store())?
        } else {
            open_store(&cfg.state.store())?
        };
        let harness_config = HarnessConfig::load(&cfg.state.harness_config())?;
        let (jobs, broken) = load_jobs(&cfg.state)?;
        let trust: Arc<dyn Trust> = peers.clone();
        let endpoint = Endpoint::bind(&identity, &trust, cfg.listen)?.with_dial_order(cfg.dial);

        let control = bind_control(&cfg.state)?;
        let model_gate = capsule_pool
            .as_ref()
            .filter(|pool| pool.model_gate_enabled())
            .map(|_| crate::model_gate::bind(root))
            .transpose()?;

        // One stat on the start path. The authority's thread starts only
        // for an existing journal, which it opens and recovers on its own,
        // or with the first managed command; it makes no journal.
        let trace = tracer(&cfg, identity.node_id());
        let mut authority = crate::authority::Authority::start_traced(
            &cfg.state,
            identity.node_id(),
            trace.clone(),
            policy.runner_limits.clone(),
        )
        .map_err(|e| NodeError::io(crate::authority::managed_dir(&cfg.state), e))?
        .with_fair_dispatch(policy.fair_dispatch);
        authority.routing = policy.routing.map(Arc::new);
        let managers =
            crate::managers::Managers::open(identity.node_id(), crate::managers::dir(root))?;
        let (runner, capturer) = prepare_runner(
            &cfg.state,
            &store,
            identity.node_id(),
            trace.on(),
            policy.runner_limits,
            managers,
        );
        let backup = crate::backup::Backup::open(root)?;
        let node = Arc::new(Self {
            id: identity.node_id(),
            client_env: Mutex::new(saved_client_env(&cfg.state)),
            joined: Mutex::new(saved_joined(&cfg.state)),
            rejoin: Arc::default(),
            tunnels: crate::tunnel::Tunnels::default(),
            greeted: Mutex::default(),
            cfg,
            version: VersionText::new(env!("CARGO_PKG_VERSION"))?,
            peers,
            store,
            turns: crate::transfer::Turns::default(),
            #[cfg(test)]
            served_bytes: std::sync::atomic::AtomicU64::new(0),
            jobs: tokio::sync::Mutex::new(jobs),
            broken: Mutex::new(broken),
            listeners: Listeners::new(identity, endpoint),
            sessions: Mutex::new(HashMap::new()),
            arrivals: tokio::sync::Notify::new(),
            wanted: tokio::sync::Notify::new(),
            owed: Mutex::new(BTreeMap::new()),
            capacity_index: crate::placement::CapacityIndex::default(),
            readiness: crate::placement::Readiness::default(),
            serve_limits: ServeLimits::new(),
            opened: Mutex::new(HashMap::new()),
            dialing: Mutex::new(HashMap::new()),
            relinking: Mutex::default(),
            greeting: Mutex::new(BTreeSet::new()),
            harness_config,
            control: Mutex::new(Some(control)),
            model_gate: Mutex::new(model_gate),
            recovered: tokio::sync::watch::Sender::new(false),
            catching_up: Mutex::new(BTreeMap::new()),
            waiting_catch_up: Mutex::new(BTreeSet::new()),
            authority,
            locality: policy.locality,
            prefetch,
            seed_route,
            gc_worker: crate::gc::Resident::default(),
            capsule_pool,
            runner,
            backup,
            verifier: crate::recovery::Verifier::default(),
            trace,
            stop: crate::stop::Stop::default(),
            _lock: lock_file,
        });
        node.bind_parts(capturer);
        tracing::info!(node = %node.id, addr = ?node.local_addr().ok(), "node started");
        Ok(node)
    }

    /// Gives the parts that call back into the node a way to it.
    fn bind_parts(self: &Arc<Self>, capturer: Arc<crate::capturer::NodeCapturer>) {
        let node = Arc::downgrade(self);
        self.verifier.bind(node.clone());
        self.backup.bind(node.clone());
        capturer.bind(
            Arc::new(crate::runner::AdapterSuspend::new(node.clone())),
            Arc::new(crate::runner::NodeFactsNow::new(node.clone())),
        );
        let host = crate::runner::NodeHost::new(node, capturer);
        self.runner.bind(Arc::new(host));
    }

    /// This node's id.
    #[must_use]
    pub fn id(&self) -> NodeId {
        self.id
    }

    /// The address both transports listen on: the one other machines reach, once there is one.
    pub fn local_addr(&self) -> Result<SocketAddr, NodeError> {
        Ok(self.endpoint().local_addr()?)
    }

    /// Called by `fabric serve` once it was told to stop, while it still
    /// holds the node and so the state directory. It ends what the node
    /// started for itself. The end-to-end test can arm the `while_stopping`
    /// fault point here to make the stop slow.
    pub async fn stopping(&self) {
        self.stop_tunnels().await;
        self.trace.flush(crate::otel::FLUSH_DEADLINE).await;
        crate::faults::hit(crate::faults::Point::WhileStopping).await;
    }

    /// Serves peers and the control socket until the endpoint closes.
    pub async fn run(self: Arc<Self>) -> Result<(), NodeError> {
        let control = lock(&self.control)
            .take()
            .ok_or_else(|| NodeError::Task("the node is already running".to_owned()))?;
        let model_gate = lock(&self.model_gate).take();
        let gate_slots = Arc::new(tokio::sync::Semaphore::new(
            crate::model_gate::MAX_CONNECTIONS,
        ));
        // What a crashed runner left running is stopped before anything new
        // is launched (the launch path, failure mode 5).
        let records = crate::stop::records(self.cfg.state.root());
        match crate::executor::Executor::recover(
            &records,
            fabric_core::managed::DrainBudget::default(),
        )
        .await
        {
            Ok(found) if !found.is_empty() => {
                tracing::info!(
                    stopped = found.len(),
                    "stopped the tasks a crashed runner left"
                );
            }
            Ok(_) => {}
            Err(e) => tracing::warn!(error = %e, "the runner's launch records do not read"),
        }
        // Every grant taken before a restart is presented to its
        // authority and never resumed (ADR 0028).
        let runner = Arc::clone(&self.runner);
        tokio::spawn(async move {
            let presented = runner.present_taken().await;
            if !presented.is_empty() {
                tracing::info!(
                    presented = presented.len(),
                    "presented the grants taken before the restart"
                );
            }
        });
        self.owe_again().await;
        tokio::spawn(Arc::clone(&self).recover());
        // The authority's clock (ADR 0028): a tick every heartbeat
        // interval; nothing runs while no managed job exists.
        let node = Arc::downgrade(&self);
        tokio::spawn(self.authority.clone().run_ticker(move |waiting| {
            let node = node.upgrade();
            async move {
                match node {
                    Some(node) => crate::dispatch::replaceable(node, waiting).await,
                    None => std::collections::HashSet::new(),
                }
            }
        }));
        // Both ask another machine first, which may be behind a tunnel.
        self.start_tunnels().await;
        tokio::spawn(crate::dispatch::run(Arc::clone(&self)));
        tokio::spawn(crate::backup::run(Arc::downgrade(&self)));
        tokio::spawn(crate::invite::stay_joined(Arc::downgrade(&self)));
        tokio::spawn(accept_on(self.endpoint(), Arc::downgrade(&self)));
        loop {
            tokio::select! {
                () = self.listeners.failed.notified() => {
                    return Err(TransportError::EndpointClosed.into());
                }
                accepted = crate::model_gate::accept(model_gate.as_ref()) => match accepted {
                    Ok(stream) => {
                        if let Ok(slot) = Arc::clone(&gate_slots).try_acquire_owned() {
                            let node = Arc::clone(&self);
                            tokio::spawn(async move {
                                let _slot = slot;
                                crate::model_gate::serve(node, stream).await;
                            });
                        }
                    }
                    Err(error) => tracing::warn!(%error, "model gate accept failed"),
                },
                accepted = control.accept() => match accepted {
                    Ok((stream, _)) => {
                        let node = Arc::clone(&self);
                        tokio::spawn(Box::pin(crate::control::serve(node, stream)));
                    }
                    Err(e) => tracing::warn!(error = %e, "control accept failed"),
                },
            }
        }
    }

    /// Runs one client request and answers with its reply or its refusal;
    /// the events go to `out` as the command makes them.
    pub(crate) async fn handle(self: &Arc<Self>, request: Request, mut out: Out) -> Answer {
        let span = if self.trace.on() {
            crate::otel::hooks::request_begin(&request)
        } else {
            None
        };
        let answer = Box::pin(self.dispatch(request, &mut out)).await;
        if let Some(mut span) = span {
            crate::otel::hooks::request_end(&mut span, &answer);
            self.trace.emit(span);
        }
        match answer {
            Ok(reply) => Answer::Done { reply },
            Err(e) => Answer::Refused {
                refusal: self.named(e.to_refusal()),
            },
        }
    }

    /// A refusal that says another machine manages the jobs, with the name
    /// the user gave that machine.
    fn named(&self, refusal: api::Refusal) -> api::Refusal {
        let api::Reason::ManagedElsewhere { node } = refusal.reason() else {
            return refusal;
        };
        let name = self.name_of(*node).unwrap_or_else(|| node.to_string());
        let message = format!(
            "{name} manages these jobs now; give and accept work there. To bring them back, run `fabric backup` on {name} with this machine's name, and then `fabric takeover` here"
        );
        api::Refusal::new(refusal.reason().clone(), message)
    }

    pub(crate) async fn accept_session(self: Arc<Self>, connection: Box<dyn Connection>) {
        match Session::accept(
            Arc::from(connection),
            self.id,
            self.version.clone(),
            HELLO_DEADLINE,
        )
        .await
        {
            Ok(session) => {
                self.register(Arc::new(session), Side::Accepted);
            }
            Err(e) => {
                self.note_incompatible(&e);
                tracing::info!(error = %e, "an incoming session failed its hello");
            }
        }
    }

    /// Keeps what a peer runs when `error` says the two cannot work together,
    /// so that a list of the machines can tell why one is not connected.
    fn note_incompatible(&self, error: &RpcError) {
        if let RpcError::ProtocolVersion { peer, version, .. } = error {
            lock(&self.greeted).insert(
                *peer,
                Greeted {
                    version: version.clone(),
                    understood: false,
                },
            );
        }
    }

    /// Whether `peer` answered last with a Fabric this one cannot talk to.
    pub(crate) fn misunderstood(&self, peer: NodeId) -> bool {
        lock(&self.greeted)
            .get(&peer)
            .is_some_and(|greeted| !greeted.understood)
    }

    /// Drops such an answer, so that the next one says how it is now.
    pub(crate) fn forget_misunderstood(&self, peer: NodeId) {
        lock(&self.greeted).retain(|node, greeted| *node != peer || greeted.understood);
    }

    /// Keeps `session` for calls to its peer, serves the peer's requests on
    /// it until it ends, and catches up with the peer, which may have
    /// written records while the two were apart.
    ///
    /// A live session the same side dialed is closed: its serving task
    /// would otherwise run on with semaphores of its own, so a peer that
    /// keeps connecting could run any number of requests here at once. A
    /// session the other side dialed stays, so two nodes that dial each
    /// other at once keep one session each way and neither closes both.
    fn register(self: &Arc<Self>, session: Arc<Session>, side: Side) {
        let peer = session.peer();
        lock(&self.greeted).insert(
            peer,
            Greeted {
                version: session.remote().fabric_version.clone(),
                understood: true,
            },
        );
        let displaced = lock(&self.opened).insert((peer, side), Arc::clone(&session));
        if lock(&self.sessions)
            .insert(peer, Arc::clone(&session))
            .is_none()
        {
            self.arrivals.notify_waiters();
        }
        if let Some(old) = displaced {
            tracing::info!(%peer, ?side, "a newer session replaced a live one; closing the older");
            old.close();
        }
        self.spawn_catch_up(peer);
        self.tell_managers(&session);
        let node = Arc::clone(self);
        tokio::spawn(async move {
            let service: Arc<dyn Service> = node.clone();
            let trust: Arc<dyn Trust> = node.peers.clone();
            let ended = session.serve(service, trust, &node.serve_limits).await;
            tracing::info!(%peer, reason = %ended, "session ended");
            let mut opened = lock(&node.opened);
            if opened
                .get(&(peer, side))
                .is_some_and(|kept| Arc::ptr_eq(kept, &session))
            {
                opened.remove(&(peer, side));
            }
            node.keep_another(&opened, peer, &session);
            drop(opened);
            node.relink(peer);
        });
    }

    /// Drops `session` as the one kept for calls to `peer`, and keeps in its
    /// place the session the other side opened, when one is live.
    ///
    /// Two nodes that dialed each other at once hold one session each way,
    /// and only the one registered last is kept for calls. Without this, the
    /// end of that one would leave the other live but out of reach: the
    /// next call would dial again, and that dial would close the hidden one
    /// a call may still be using. The caller holds `opened`, so a session
    /// that ends meanwhile is never kept.
    fn keep_another(
        &self,
        opened: &HashMap<(NodeId, Side), Arc<Session>>,
        peer: NodeId,
        session: &Arc<Session>,
    ) {
        let mut sessions = lock(&self.sessions);
        if !sessions
            .get(&peer)
            .is_some_and(|kept| Arc::ptr_eq(kept, session))
        {
            return;
        }
        let other = [Side::Dialed, Side::Accepted]
            .into_iter()
            .filter_map(|side| opened.get(&(peer, side)))
            .find(|other| !Arc::ptr_eq(other, session));
        match other {
            Some(other) => {
                sessions.insert(peer, Arc::clone(other));
            }
            None => {
                sessions.remove(&peer);
            }
        }
    }

    /// A live session with `peer`: the one already open, or a new dial.
    ///
    /// Dials to one peer wait for each other, and each looks for a session
    /// again once it may go: a second dial would replace the first one's
    /// session, and with it close a call another task is making on it.
    pub(crate) async fn session(self: &Arc<Self>, peer: NodeId) -> Result<Arc<Session>, NodeError> {
        if let Some(session) = self.open_session(peer) {
            return Ok(session);
        }
        let gate = Arc::clone(lock(&self.dialing).entry(peer).or_default());
        let _dialing = if let Ok(free) = gate.try_lock() {
            free
        } else {
            self.wanted.notify_waiters();
            gate.lock().await
        };
        if let Some(session) = self.open_session(peer) {
            return Ok(session);
        }
        self.dial(peer).await
    }

    /// The open session with `peer`, if any, without dialing.
    pub(crate) fn open_session(&self, peer: NodeId) -> Option<Arc<Session>> {
        lock(&self.sessions).get(&peer).cloned()
    }

    /// Ends every connection with `peer`.
    pub(crate) fn close_sessions(&self, peer: NodeId) {
        let open: Vec<_> = [Side::Dialed, Side::Accepted]
            .iter()
            .filter_map(|&side| lock(&self.opened).get(&(peer, side)).cloned())
            .collect();
        for session in open {
            session.close();
        }
    }

    /// Keeps, or stops keeping, a connection to `peer` open from here.
    pub(crate) fn keep_joined(&self, peer: NodeId, keep: bool) -> Result<(), NodeError> {
        let mut joined = lock(&self.joined);
        let mut next = joined.clone();
        let changed = if keep {
            next.insert(peer)
        } else {
            next.remove(&peer)
        };
        if changed {
            crate::local::write(&self.cfg.state.joined(), &next)?;
            *joined = next;
        }
        Ok(())
    }

    /// Drops the kept session with `peer` after a call on it failed at the
    /// transport, and keeps the session the other side opened, if any.
    pub(crate) fn forget(&self, peer: NodeId, session: &Arc<Session>) {
        let opened = lock(&self.opened);
        self.keep_another(&opened, peer, session);
        drop(opened);
        session.close();
    }

    /// Whether a dial has reached `peer` and waits for its hello.
    pub(crate) fn is_greeting(&self, peer: NodeId) -> bool {
        lock(&self.greeting).contains(&peer)
    }

    /// Dials `peer` at the addresses the peer book holds for it.
    pub(crate) async fn dial(self: &Arc<Self>, peer: NodeId) -> Result<Arc<Session>, NodeError> {
        let book = self.peers.snapshot();
        let addrs = book
            .get(peer)
            .map(|entry| entry.addrs().to_vec())
            .filter(|addrs| !addrs.is_empty())
            .ok_or(NodeError::UnknownPeer(peer))?;
        let unreachable = |reason: String| NodeError::Unreachable { peer, reason };
        let dialed = match self.tunnel_to(peer) {
            Some(tunnel) => self.dial_through(peer, &tunnel, addrs).await,
            None => self
                .endpoint()
                .dial_any(peer, &addrs)
                .await
                .map_err(|e| e.to_string()),
        }
        .map_err(unreachable)?;
        if let Some(quic) = dialed.quic_failure() {
            tracing::info!(%peer, reason = %quic, "QUIC failed; the session runs on TCP with TLS");
        }
        let _greeting = Greeting::begin(&self.greeting, peer);
        let session = Session::connect(
            Arc::from(dialed.into_connection()),
            self.id,
            self.version.clone(),
            HELLO_DEADLINE,
        )
        .await
        .map_err(|e| {
            self.note_incompatible(&e);
            unreachable(e.to_string())
        })?;
        let session = Arc::new(session);
        // Only an address this node dialed is recorded: the address an
        // accepted connection came from may sit behind a NAT (ADR 0013).
        self.note_seen(peer, crate::clock::now_ms()).await;
        self.register(Arc::clone(&session), Side::Dialed);
        Ok(session)
    }

    /// Dials `peer` through its tunnel, which carries TCP only, and then at
    /// its other addresses, if it was also paired without one.
    async fn dial_through(
        &self,
        peer: NodeId,
        tunnel: &crate::tunnel::Tunnel,
        mut addrs: Vec<fabric_net::peers::HostPort>,
    ) -> Result<fabric_net::endpoint::Dialed, String> {
        let endpoint = self.endpoint();
        let failed = match tunnel.up() {
            Ok(at) => {
                addrs.retain(|addr| *addr != at.into());
                match endpoint.dial_tcp(peer, at).await {
                    Ok(dialed) => return Ok(dialed),
                    Err(e) => format!(
                        "the SSH connection is up, but this node does not answer behind it ({e}). Its Fabric may be stopped; run fabric add again"
                    ),
                }
            }
            Err(reason) => format!("no SSH connection: {reason}"),
        };
        if addrs.is_empty() {
            return Err(failed);
        }
        endpoint.dial_any(peer, &addrs).await.map_err(|_| failed)
    }

    /// The job's lock, if this node knows the job.
    ///
    /// A job only the managed authority holds is refused as a managed job,
    /// so a standalone command never reads it as unknown and never acts on
    /// it (ADR 0020); the authority is asked only on that path.
    pub(crate) async fn job(&self, id: JobId) -> Result<Arc<tokio::sync::Mutex<Job>>, NodeError> {
        let found = self.jobs.lock().await.get(&id).cloned();
        match found {
            Some(job) => Ok(job),
            None => Err(self
                .managed_only(id)
                .await
                .unwrap_or(NodeError::UnknownJob(id))),
        }
    }

    /// The node's environment, for work no client asked for, such as a
    /// peer's pull or a peer's preflight, and for a request that sends
    /// none: the one the last local client sent, kept across restarts, or
    /// the daemon's own until a client sends one (ADR 0018, The client's
    /// environment). The daemon's own is rarely the user's shell: measured
    /// with it, a peer and this node's CLI compared the shell's
    /// `CARGO_HOME` with the daemon's and rebuilt what they could carry
    /// (review finding on PR #13).
    ///
    /// A kept environment loses every directory in a job's tree, checked
    /// each time, since a workspace changes: the shell that sent it may
    /// have had a job's virtualenv on its `PATH`, and the node would run
    /// that workspace's programs for whichever peer asked next (review
    /// finding on PR #13).
    pub(crate) fn node_env(&self) -> ToolEnv {
        let kept = lock(&self.client_env).clone();
        kept.map_or_else(
            || self.cfg.env.clone(),
            |env| {
                let trees = [
                    crate::paths::home_jobs(&self.cfg.home),
                    self.cfg.state.jobs(),
                ];
                ToolEnv::from(&crate::tool_env::outside(env, &trees))
            },
        )
    }

    /// Keeps `env`, which a local client sent, as the node's environment,
    /// on disk too when it changed. A failure to write it is logged: the
    /// request still runs in its own environment.
    pub(crate) fn remember_env(&self, env: &ClientEnv) {
        let mut kept = lock(&self.client_env);
        if kept.as_ref() == Some(env) {
            return;
        }
        if let Err(e) = crate::local::write(&self.cfg.state.client_env(), env) {
            tracing::warn!(error = %e, "could not keep the environment a client sent");
        }
        *kept = Some(env.clone());
    }

    /// The adapters' environment for a request made in `env`.
    pub(crate) fn harness_env(&self, env: &ToolEnv) -> Result<HarnessEnv, NodeError> {
        Ok(HarnessEnv::new(
            &self.cfg.home,
            env.path_var().to_owned(),
            self.harness_config.clone(),
        )?)
    }

    /// Waits until the start-up recovery has run, so no job command acts on
    /// a ledger that has not yet learned what the peers wrote while this
    /// node was away.
    pub(crate) async fn recovered(&self) {
        let mut done = self.recovered.subscribe();
        let _ = done.wait_for(|done| *done).await;
    }
}

fn saved_joined(state: &StateDir) -> BTreeSet<NodeId> {
    crate::local::read(&state.joined())
        .unwrap_or_else(|e| {
            tracing::warn!(error = %e, "the list of joined machines does not read");
            None
        })
        .unwrap_or_default()
}

fn saved_client_env(state: &StateDir) -> Option<ClientEnv> {
    crate::local::read(&state.client_env()).unwrap_or_else(|e| {
        tracing::warn!(error = %e, "the environment a client last sent does not read; the node uses its own until a client sends one");
        None
    })
}

/// The caller must already hold the state directory lock.
fn bind_control(state: &StateDir) -> Result<UnixListener, NodeError> {
    let socket = state.socket();
    if socket.as_os_str().len() >= MAX_SOCKET_PATH {
        return Err(NodeError::SocketPathTooLong(socket));
    }
    // The lock proves no other daemon serves this directory, so a socket
    // file left here belongs to a daemon that died.
    match fs::remove_file(&socket) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(NodeError::io(&socket, e)),
    }
    UnixListener::bind(&socket).map_err(|e| NodeError::io(&socket, e))
}

/// Sends traces to the endpoint of the config, or nowhere without one.
fn tracer(cfg: &NodeConfig, node: NodeId) -> crate::otel::Tracer {
    cfg.otlp
        .clone()
        .map_or_else(crate::otel::Tracer::off, |endpoint| {
            crate::otel::Tracer::start(endpoint, node)
        })
}

/// Prepare execution records before the node exists. The capturer gets
/// its weak references to the node only after construction.
fn prepare_runner(
    state: &StateDir,
    store: &Store,
    node: NodeId,
    tracing: bool,
    limits: Option<Arc<crate::authority_config::RunnerLimits>>,
    managers: crate::managers::Managers,
) -> (
    Arc<crate::runner::Runner>,
    Arc<crate::capturer::NodeCapturer>,
) {
    // The launch path's runner: its executor's launch records, and the
    // records of the launches taken, live under the state directory.
    let runs = state.root().join("runs");
    let capturer = Arc::new(crate::capturer::NodeCapturer::new(
        store.handle(),
        node,
        runs.join("harness-states"),
        Arc::new(crate::runner::AdapterSuspend::new(std::sync::Weak::new())),
        Arc::new(crate::runner::NodeFactsNow::new(std::sync::Weak::new())),
    ));
    let executor = Arc::new(crate::executor::Executor::new(
        runs.join("records"),
        crate::secrets::LocalResolver::open(state.root()),
        capturer.clone(),
    ));
    executor.set_traceparent(tracing);
    let runner = Arc::new(
        crate::runner::Runner::new(executor, runs.join("taken"), managers)
            .with_limits(node, limits),
    );
    (runner, capturer)
}

/// Which side opened a session's connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Side {
    /// This node dialed it.
    Dialed,
    /// The peer dialed it.
    Accepted,
}

/// Treats a transport failure as a reason to drop the kept session and dial again.
pub(crate) fn is_transport(err: &RpcError) -> bool {
    matches!(err, RpcError::Transport(_) | RpcError::Frame(_))
}

/// Opens the lock at `path` in the state directory `root` and takes it,
/// waiting up to `wait` for another daemon to let it go. A daemon told to
/// stop holds the lock until it has shut down, so a start typed right
/// after a stop waits for it instead of refusing. A daemon that keeps the
/// lock is refused once `wait` has passed, so one process still serves the
/// directory (issue #28, gate finding F14). A start with no other daemon
/// takes the lock at the first try and never sleeps.
pub(crate) fn take_lock(
    root: &std::path::Path,
    path: &std::path::Path,
    wait: Duration,
) -> Result<File, NodeError> {
    let file = open_lock(path)?;
    let deadline = std::time::Instant::now() + wait;
    let mut waiting = false;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                if !waiting {
                    waiting = true;
                    tracing::info!(state = ?root, ?wait, "another daemon holds the state directory; waiting for it to stop");
                }
                std::thread::sleep(LOCK_POLL);
            }
            Err(fs::TryLockError::WouldBlock) => {
                return Err(NodeError::AlreadyRunning(root.to_owned()));
            }
            Err(fs::TryLockError::Error(e)) => return Err(NodeError::io(path, e)),
        }
    }
}

/// Opens the daemon's lock file at `path`, made with mode 0600 when it is missing.
///
/// A link at the name is refused, never followed, and so is anything there
/// but a regular file. A harness or any other process of this user can
/// replace the file with a link before a restart, and the state
/// directory's check passes a link this user made; opening through it
/// would act on the file it names. The file is opened without truncating
/// and never written, since the lock on it is all it is for, and the open
/// does not wait on a FIFO.
fn open_lock(path: &std::path::Path) -> Result<File, NodeError> {
    use rustix::fs::{FileType, Mode, OFlags};
    let refuse = |what: &str| NodeError::UnsafeStateDir {
        path: path.to_owned(),
        reason: format!(
            "is {what}, not the lock file Fabric writes; remove it once you have checked what it is"
        ),
    };
    let flags =
        OFlags::RDONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = match rustix::fs::open(path, flags, Mode::RUSR | Mode::WUSR) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::LOOP) => return Err(refuse("a symlink")),
        Err(e) => return Err(NodeError::io(path, e.into())),
    };
    let stat = rustix::fs::fstat(&fd).map_err(|e| NodeError::io(path, e.into()))?;
    if !FileType::from_raw_mode(stat.st_mode).is_file() {
        return Err(refuse("not a regular file"));
    }
    Ok(File::from(fd))
}

fn open_store(dir: &std::path::Path) -> Result<Store, NodeError> {
    match Store::open(dir) {
        Ok(store) => Ok(store),
        Err(StoreError::NotAStore { .. }) => Ok(Store::create(dir, ChunkParams::DEFAULT)?),
        Err(e) => Err(e.into()),
    }
}

/// The names Fabric writes at the top of a state directory. `harness` is
/// where the adapters keep departure records and the Claude config lock
/// under `~/.fabric`, which is the state directory unless `FABRIC_HOME`
/// names another.
const STATE_ENTRIES: [&str; 24] = [
    crate::model_gate::SOCKET_NAME,
    "agent",
    "at-login.json",
    "authority.toml",
    "backup",
    "client-env",
    "daemon.lock",
    "fabric.sock",
    "harness",
    "harness.toml",
    "jobs",
    "joined",
    "locks",
    "login-notice",
    "managed",
    "managers",
    "names",
    "names.lock",
    "node.key",
    "peers",
    "peers.lock",
    "serve.json",
    "store",
    "tunnels",
];

/// Names this node after its computer. A node without a name still runs.
fn name_self(peers: &Peers, node: NodeId) {
    let system = rustix::system::uname();
    let host = system.nodename().to_string_lossy();
    if let Err(error) = peers.names().name_self(node, &host) {
        tracing::warn!(%error, "this node's name was not kept");
    }
}

/// Makes the state directory private to this user without taking over one
/// it does not own.
///
/// A missing directory is created with mode 0700. An existing one must be
/// this user's and must be the directory itself, not a link to one: whoever
/// owns a link can point it elsewhere while the node runs, and the CLI
/// refuses a linked state directory anyway. Every entry in it must be this
/// user's too, whatever its mode: an entry another user made while others
/// could write there, such as a `peers` book that pairs their node, stays
/// theirs after the directory is narrowed, so a later start must not trust
/// it either. When the directory lets others in, it is narrowed only if it
/// holds nothing but what Fabric writes, so a `FABRIC_HOME` that names a
/// shared directory, such as `/tmp` or a project, is refused and left as it
/// was.
fn prepare_state_dir(root: &std::path::Path) -> Result<(), NodeError> {
    use std::os::unix::fs::MetadataExt;
    // The components drop a trailing `/` or `/.`, which would make the
    // look below follow a link at the end of the path.
    let root: std::path::PathBuf = root.components().collect();
    let root = root.as_path();
    let meta = match fs::symlink_metadata(root) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => match make_state_dir(root) {
            Ok(()) => return Ok(()),
            // Something took the name after the look: judge it as found.
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                fs::symlink_metadata(root).map_err(|e| NodeError::io(root, e))?
            }
            Err(e) => return Err(NodeError::io(root, e)),
        },
        Err(e) => return Err(NodeError::io(root, e)),
    };
    let refuse = |reason: String| NodeError::UnsafeStateDir {
        path: root.to_owned(),
        reason,
    };
    let me = rustix::process::geteuid().as_raw();
    if meta.uid() != me {
        return Err(refuse(format!(
            "belongs to user {}, not to you ({me}); choose a dedicated FABRIC_HOME",
            meta.uid()
        )));
    }
    if meta.file_type().is_symlink() {
        return Err(refuse(
            "is a symlink; set FABRIC_HOME to the directory itself".to_owned(),
        ));
    }
    if !meta.is_dir() {
        return Err(refuse(
            "is not a directory; choose a dedicated FABRIC_HOME".to_owned(),
        ));
    }
    adopt_state_dir(root, &meta, me)
}

/// Makes `root` a new directory with mode 0700, and its missing parents
/// with it. `root` itself is made by a plain `mkdir`, which fails on any
/// name already there, a link included, so a link made after the caller
/// looked is never followed.
fn make_state_dir(root: &std::path::Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    if let Some(parent) = root.parent() {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    fs::DirBuilder::new().mode(0o700).create(root)?;
    fs::set_permissions(root, fs::Permissions::from_mode(0o700))
}

/// Adopts `root`, a directory user `me` owns, whose metadata is `meta`.
///
/// One that others can write is narrowed before its entries are judged,
/// so none of them can add an entry after the check, and it gets its mode
/// back when it is refused. One that others can at most read is judged
/// first, since only its owner can add to it.
fn adopt_state_dir(root: &std::path::Path, meta: &fs::Metadata, me: u32) -> Result<(), NodeError> {
    use std::os::unix::fs::MetadataExt;
    let mode = meta.mode() & 0o777;
    let others = mode & 0o077;
    if others == 0 {
        return judge_entries(root, me, None);
    }
    let narrow = || {
        fs::set_permissions(root, fs::Permissions::from_mode(0o700))
            .map_err(|e| NodeError::io(root, e))
    };
    if others & 0o022 == 0 {
        judge_entries(root, me, Some(mode))?;
        return narrow();
    }
    narrow()?;
    judge_entries(root, me, Some(mode)).inspect_err(|_| {
        let was = fs::Permissions::from_mode(meta.mode() & 0o7777);
        if let Err(e) = fs::set_permissions(root, was) {
            tracing::warn!(path = %root.display(), error = %e, "the refused state directory keeps mode 700");
        }
    })
}

/// Refuses the first entry of `root` that is not user `me`'s, and, when
/// the directory let others in with the mode in `shared`, the first one
/// Fabric does not write.
fn judge_entries(root: &std::path::Path, me: u32, shared: Option<u32>) -> Result<(), NodeError> {
    use std::os::unix::fs::MetadataExt;
    let refuse = |reason: String| NodeError::UnsafeStateDir {
        path: root.to_owned(),
        reason,
    };
    for entry in fs::read_dir(root).map_err(|e| NodeError::io(root, e))? {
        let entry = entry.map_err(|e| NodeError::io(root, e))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // The entry itself, not where a link points: a link is its maker's.
        let owner = match entry.metadata() {
            Ok(meta) => meta.uid(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(NodeError::io(entry.path(), e)),
        };
        if owner != me {
            return Err(refuse(format!(
                "holds {name}, which belongs to user {owner}, not to you ({me}); remove it once you have checked what it holds, or choose a dedicated FABRIC_HOME"
            )));
        }
        if let Some(mode) = shared
            && !is_state_entry(&name)
        {
            return Err(refuse(format!(
                "has mode {mode:o} and holds {name}, which Fabric did not write; secure it (chmod 700) or choose a dedicated FABRIC_HOME"
            )));
        }
    }
    Ok(())
}

/// Whether `name` is one of `STATE_ENTRIES`, a temporary file Fabric
/// writes one of them through, or a log. Fabric writes no log itself, but
/// a user who sends the daemon's output into the state directory, from a
/// shell or a launchd job, makes the directory and the log before the
/// first start.
fn is_state_entry(name: &str) -> bool {
    if std::path::Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("log"))
    {
        return true;
    }
    STATE_ENTRIES.iter().any(|known| {
        name == *known
            || name
                .strip_prefix(known)
                .and_then(|rest| rest.strip_prefix('.'))
                .and_then(|rest| rest.strip_suffix("tmp"))
                .is_some_and(|middle| middle.ends_with('.'))
    })
}

type Jobs = BTreeMap<JobId, Arc<tokio::sync::Mutex<Job>>>;

fn load_jobs(state: &StateDir) -> Result<(Jobs, BTreeMap<JobId, String>), NodeError> {
    let dir = state.jobs();
    fs::create_dir_all(&dir).map_err(|e| NodeError::io(&dir, e))?;
    let mut jobs = BTreeMap::new();
    let mut broken = BTreeMap::new();
    for entry in fs::read_dir(&dir).map_err(|e| NodeError::io(&dir, e))? {
        let entry = entry.map_err(|e| NodeError::io(&dir, e))?;
        let Some(id) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<JobId>().ok())
        else {
            continue;
        };
        if !state.job(id).ledger().exists() {
            continue;
        }
        match Job::open(id, state.job(id)) {
            Ok(job) => {
                jobs.insert(id, Arc::new(tokio::sync::Mutex::new(job)));
            }
            Err(e) => {
                tracing::error!(job = %id, error = %e, "job left closed");
                broken.insert(id, e.to_string());
            }
        }
    }
    Ok((jobs, broken))
}

/// What a command reports as it runs, one typed event per step or choice
/// (ADR 0018, Progress as typed events).
///
/// This is the one place a node makes events. A command run for a client
/// streams each one to that client the moment it is made; work no client
/// asked for, such as recovery or a peer's request, keeps them for its log.
/// A live stream of every job's events (C2) is this sink made a broadcast.
#[derive(Debug, Default)]
pub(crate) struct Out {
    live: Option<crate::control::Live>,
    /// The events kept when no client streams them.
    pub(crate) events: Vec<Event>,
}

impl Out {
    /// A sink that sends each event to a client's connection as it is
    /// made, within the backlog a client that does not read may hold.
    pub(crate) fn streaming(live: crate::control::Live) -> Self {
        Self {
            live: Some(live),
            events: Vec::new(),
        }
    }

    /// Reports an event. Never waits on a client: one that left gets no
    /// more events, and one that stopped reading loses those past its
    /// backlog; the command runs on.
    pub(crate) fn emit(&mut self, event: Event) {
        match &self.live {
            Some(live) => live.send(event),
            None => self.events.push(event),
        }
    }

    /// The kept events as the lines the CLI prints for them, for the
    /// node's log: an operator reading the log of `fabric serve` reads the
    /// same sentences as before the client API, not the events' fields.
    pub(crate) fn lines(&self) -> impl Iterator<Item = String> + '_ {
        self.events.iter().flat_map(fabric_client::sentences::event)
    }

    /// The kept events' lines, collected, for a test to read.
    #[cfg(test)]
    pub(crate) fn said(&self) -> Vec<String> {
        self.lines().collect()
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    /// A paired peer can connect again while its first session lives. If
    /// the node kept serving both, each with work caps of its own, a peer
    /// that kept connecting could run any number of requests at once.
    /// The node closes the older session once the newer one is up.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_session_the_peer_dials_closes_its_first() {
        let (_dir_a, a) = crate::ops::tests::node();
        let (_dir_b, b) = crate::ops::tests::node();
        crate::ops::tests::paired(&a, &b).await;
        let addr: fabric_net::peers::HostPort =
            a.local_addr().unwrap().to_string().parse().unwrap();
        // Sessions b opens without keeping them, so only a can close them.
        let open = || async {
            let dialed = b
                .endpoint()
                .dial_any(a.id, std::slice::from_ref(&addr))
                .await
                .unwrap();
            Session::connect(
                Arc::from(dialed.into_connection()),
                b.id,
                b.version.clone(),
                HELLO_DEADLINE,
            )
            .await
            .unwrap()
        };
        let deadline = Duration::from_secs(5);
        let first = open().await;
        first.ping(deadline).await.unwrap();
        let second = open().await;
        // a answers on a session only after it registered it.
        second.ping(deadline).await.unwrap();
        let pinged = first.ping(deadline).await;
        assert!(pinged.is_err(), "the first session still serves");
    }

    /// A machine left on another version was only "not connected", with the
    /// reason in the log of the node.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_list_of_machines_says_which_fabric_each_one_runs() {
        let (_dir_a, a) = crate::ops::tests::node();
        let (_dir_b, b) = crate::ops::tests::node();
        crate::ops::tests::paired(&a, &b).await;
        assert_eq!(a.node_list().peers[0].version, None);
        a.session(b.id).await.unwrap();
        let listed = a.node_list().peers.remove(0);
        assert_eq!(listed.version.as_deref(), Some(b.version.as_str()));
        assert!(!listed.incompatible);
        a.note_incompatible(&RpcError::ProtocolVersion {
            peer: b.id,
            version: VersionText::truncated("9.0.0"),
            ours: 5,
            theirs: 6,
        });
        let listed = a.node_list().peers.remove(0);
        assert_eq!(listed.version.as_deref(), Some("9.0.0"));
        assert!(listed.incompatible);
    }

    /// Two nodes that dial each other at once hold a session each way, and
    /// only the one registered last is kept for calls. When that one ends,
    /// the other must be kept in its place: left out of reach, the next
    /// call would dial again and close it under a call still using it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_session_each_way_survives_the_other_ending() {
        let (_dir_a, a) = crate::ops::tests::node();
        let (_dir_b, b) = crate::ops::tests::node();
        crate::ops::tests::paired(&a, &b).await;
        let dialed = a.session(b.id).await.unwrap();
        let addr: fabric_net::peers::HostPort =
            a.local_addr().unwrap().to_string().parse().unwrap();
        // A session b opens without keeping it, so a holds one each way.
        let accepted = Session::connect(
            Arc::from(
                b.endpoint()
                    .dial_any(a.id, std::slice::from_ref(&addr))
                    .await
                    .unwrap()
                    .into_connection(),
            ),
            b.id,
            b.version.clone(),
            HELLO_DEADLINE,
        )
        .await
        .unwrap();
        // a answers on a session only after it registered it.
        accepted.ping(Duration::from_secs(5)).await.unwrap();
        assert!(!Arc::ptr_eq(&a.open_session(b.id).unwrap(), &dialed));
        accepted.close();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while lock(&a.opened).contains_key(&(b.id, Side::Accepted)) {
            assert!(
                std::time::Instant::now() < deadline,
                "the session never ended"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let kept = a.open_session(b.id).expect("no session kept");
        assert!(Arc::ptr_eq(&kept, &dialed));
    }

    /// M2-10, gate finding F14: `fabric serve` typed right after a stop
    /// failed with "another fabric daemon holds", because the daemon told
    /// to stop still held the lock while it shut down. A start waits for
    /// the lock to be let go, and still refuses a daemon that keeps it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_start_waits_for_a_stopping_daemon_to_let_the_state_directory_go() {
        let dir = tempfile::Builder::new()
            .prefix("fnode")
            .tempdir_in("/tmp")
            .unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let home = root.join("home");
        fs::create_dir(&home).unwrap();
        let state = StateDir::resolve(Some(root.join("state").as_os_str()), &home).unwrap();
        prepare_state_dir(state.root()).unwrap();
        let stopping = open_lock(&state.lock()).unwrap();
        stopping.lock().unwrap();
        let stopped = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(stopping);
        });
        let started = Node::start(NodeConfig {
            state: state.clone(),
            home,
            listen: "127.0.0.1:0".parse().unwrap(),
            dial: DialOrder::TcpOnly,
            env: ToolEnv::current(),
            otlp: None,
        });
        stopped.join().unwrap();
        assert!(started.is_ok(), "{started:?}");

        // The started node keeps the lock, so a second start is refused.
        let refused = take_lock(state.root(), &state.lock(), Duration::from_millis(100));
        assert!(
            matches!(refused, Err(NodeError::AlreadyRunning(_))),
            "{refused:?}"
        );
    }

    fn mode(path: &std::path::Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    /// A `FABRIC_HOME` typed at a shared directory must be refused, not
    /// narrowed to 0700 under everyone who uses it.
    #[test]
    fn a_shared_directory_is_refused_and_left_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("project");
        fs::create_dir(&shared).unwrap();
        fs::write(shared.join("notes.txt"), "mine").unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o755)).unwrap();
        let refused = prepare_state_dir(&shared);
        assert!(
            matches!(refused, Err(NodeError::UnsafeStateDir { .. })),
            "{refused:?}"
        );
        assert_eq!(mode(&shared), 0o755);
    }

    /// An entry another user made while they could write in the
    /// directory, such as a `peers` book that pairs their node, is still
    /// theirs once the directory is narrowed, so it is refused at every
    /// start, not only at the one that narrowed it, and a directory others
    /// can write keeps its mode. No test can make a file another user
    /// owns, so the node is told it runs as the next user id.
    #[test]
    fn an_entry_another_user_owns_is_refused_whatever_the_mode() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        for was in [0o700, 0o750, 0o775, 0o777] {
            let state = dir.path().join(format!("{was:o}"));
            fs::create_dir(&state).unwrap();
            fs::write(state.join("peers"), "").unwrap();
            fs::set_permissions(&state, fs::Permissions::from_mode(was)).unwrap();
            let meta = fs::metadata(&state).unwrap();
            let other = meta.uid().wrapping_add(1);
            let refused = adopt_state_dir(&state, &meta, other);
            assert!(
                matches!(&refused, Err(NodeError::UnsafeStateDir { reason, .. }) if reason.contains("holds peers, which belongs to user")),
                "mode {was:o}: {refused:?}"
            );
            assert_eq!(mode(&state), was);
        }
    }

    /// A directory others can write is narrowed first and then judged, so
    /// one that holds only this user's own entries under Fabric's names is
    /// adopted, as a `~/.fabric` made with umask 002 that holds the
    /// `harness.toml` the user wrote before the first start.
    #[test]
    fn a_directory_others_can_write_is_adopted_when_every_entry_is_yours() {
        let dir = tempfile::tempdir().unwrap();
        let team = dir.path().join("team");
        fs::create_dir(&team).unwrap();
        fs::write(team.join("harness.toml"), "").unwrap();
        fs::create_dir(team.join("harness")).unwrap();
        fs::set_permissions(&team, fs::Permissions::from_mode(0o775)).unwrap();
        prepare_state_dir(&team).unwrap();
        assert_eq!(mode(&team), 0o700);
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();
        fs::set_permissions(&empty, fs::Permissions::from_mode(0o777)).unwrap();
        prepare_state_dir(&empty).unwrap();
        assert_eq!(mode(&empty), 0o700);
        let project = dir.path().join("project");
        fs::create_dir(&project).unwrap();
        fs::write(project.join("notes.txt"), "mine").unwrap();
        fs::set_permissions(&project, fs::Permissions::from_mode(0o777)).unwrap();
        let refused = prepare_state_dir(&project);
        assert!(
            matches!(refused, Err(NodeError::UnsafeStateDir { .. })),
            "{refused:?}"
        );
        assert_eq!(mode(&project), 0o777);
    }

    /// A user who keeps the daemon's output in the state directory, as
    /// `fabric serve >>~/.fabric/daemon.log` or a launchd job whose log
    /// path is there, makes the directory by hand before the first start,
    /// so it holds the log, made by the shell or by launchd, and the
    /// default mode.
    #[test]
    fn a_directory_that_holds_the_users_log_is_made_private() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("fabric");
        fs::create_dir(&home).unwrap();
        fs::write(home.join("harness.toml"), "").unwrap();
        fs::write(home.join("daemon.log"), "").unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
        prepare_state_dir(&home).unwrap();
        assert_eq!(mode(&home), 0o700);
    }

    #[test]
    fn a_new_or_fabric_only_directory_is_made_private() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("a/b/state");
        prepare_state_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);
        let made = dir.path().join("made");
        fs::create_dir(&made).unwrap();
        fs::write(made.join("harness.toml"), "").unwrap();
        fs::write(made.join("peers.42.tmp"), "").unwrap();
        // The adapters write here under `~/.fabric` whether or not a node
        // ever ran with it as its state directory.
        fs::create_dir_all(made.join("harness/locks")).unwrap();
        fs::write(made.join("harness/locks/claude-config.lock"), "").unwrap();
        fs::set_permissions(&made, fs::Permissions::from_mode(0o755)).unwrap();
        prepare_state_dir(&made).unwrap();
        assert_eq!(mode(&made), 0o700);
    }

    /// A `FABRIC_HOME` that is a link is refused however it is spelled,
    /// and the directory it names keeps its mode: whoever owns the link,
    /// such as another user who planted it under `/tmp`, could point it
    /// elsewhere while the node runs, and the CLI refuses a linked state
    /// directory anyway.
    #[test]
    fn a_fabric_home_that_is_a_link_is_refused_and_its_target_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("harness.toml"), "").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("link")).unwrap();
        for spelled in ["link", "link/", "link/."] {
            let refused = prepare_state_dir(&dir.path().join(spelled));
            assert!(
                matches!(&refused, Err(NodeError::UnsafeStateDir { reason, .. }) if reason.contains("is a symlink")),
                "{spelled}: {refused:?}"
            );
            assert_eq!(mode(&target), 0o755, "{spelled}");
        }
    }

    /// A harness or another process of this user can replace `daemon.lock`
    /// with a link before a restart. Taking the lock must not follow it:
    /// creating the lock file through the link truncated the file it names
    /// (Codex review of #8, issue #23).
    #[test]
    fn a_lock_file_that_is_a_link_is_refused_and_its_target_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        fs::write(&victim, "keep").unwrap();
        let lock = dir.path().join("daemon.lock");
        std::os::unix::fs::symlink(&victim, &lock).unwrap();
        let refused = open_lock(&lock);
        assert!(
            matches!(&refused, Err(NodeError::UnsafeStateDir { reason, .. }) if reason.contains("is a symlink")),
            "{refused:?}"
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
    }

    /// Anything else at the lock's name, a FIFO here, is not the file
    /// Fabric writes either: it is refused, and the start does not wait on
    /// it for a writer.
    #[test]
    fn a_lock_file_that_is_not_a_regular_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let lock = dir.path().join("daemon.lock");
        let made = std::process::Command::new("mkfifo")
            .arg(&lock)
            .status()
            .unwrap();
        assert!(made.success());
        let refused = open_lock(&lock);
        assert!(
            matches!(&refused, Err(NodeError::UnsafeStateDir { reason, .. }) if reason.contains("not a regular file")),
            "{refused:?}"
        );
    }

    /// A link that takes a missing state directory's name after the start
    /// looked, as one another user plants under `/tmp`, makes the `mkdir`
    /// fail instead of being followed, so the directory it names keeps
    /// its mode.
    #[test]
    fn a_link_made_after_the_look_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let made = make_state_dir(&link).map_err(|e| e.kind());
        assert_eq!(made, Err(std::io::ErrorKind::AlreadyExists));
        assert_eq!(mode(&target), 0o755);
    }

    /// An entry that is a link is judged by who made the link, not by who
    /// owns what it names, so a `peers` link another user planted that
    /// names a file of this user's is still theirs. No test can make a
    /// link another user owns, so the link names `/`, which root owns, and
    /// the node is told it runs as root. Run as root, the test gives the
    /// link to the next user id.
    #[test]
    fn a_state_entry_that_is_a_link_is_judged_as_itself() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let target = std::path::Path::new("/");
        let me = fs::metadata(target).unwrap().uid();
        let peers = state.join("peers");
        std::os::unix::fs::symlink(target, &peers).unwrap();
        if fs::symlink_metadata(&peers).unwrap().uid() == me {
            std::os::unix::fs::lchown(&peers, Some(me + 1), None).unwrap();
        }
        let meta = fs::metadata(&state).unwrap();
        let refused = adopt_state_dir(&state, &meta, me);
        assert!(
            matches!(&refused, Err(NodeError::UnsafeStateDir { reason, .. }) if reason.contains("holds peers, which belongs to user")),
            "{refused:?}"
        );
    }
}
