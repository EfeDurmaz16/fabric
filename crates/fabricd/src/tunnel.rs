//! The SSH connections this node reaches some of its peers through (ADR 0035).
//!
//! Invariant: a tunnel is transport and nothing else. It leads one port of
//! this machine's loopback to the loopback of the other, and the peer still
//! proves its id with its node key, so another program that answers at the
//! port is refused as any other node would be. The node owns every `ssh` it
//! starts: it records the process before it uses it, and ends it with the
//! node, with the pairing, or at the next start when the node was killed.

use std::net::{Ipv4Addr, SocketAddr};
use std::num::NonZeroU32;
use std::process::Stdio;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use fabric_client::api::{PeerTunnel, Tunneled};
use fabric_core::id::{Epoch, NodeId};
use fabric_net::peers::HostPort;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Child;
use tokio::sync::{Notify, watch};
use tokio::time::Instant;

use crate::error::NodeError;
use crate::local::{self, HarnessRecord};
use crate::node::{Node, lock};
use crate::paths::StateDir;
use crate::ssh::{self, Destination};

/// How far apart attempts get while the other machine does not answer.
const RETRY_MIN: Duration = Duration::from_secs(2);
const RETRY_MAX: Duration = Duration::from_secs(30);
/// The wait after a login was refused. A server may block an address that
/// keeps failing, and nothing changes until its user does something.
const RETRY_REFUSED: Duration = Duration::from_mins(5);
/// A connection that lasted this long was a good one.
const STABLE: Duration = Duration::from_mins(1);
/// How long `ssh` may take to connect.
const CONNECT: Duration = Duration::from_mins(1);
/// How long a command waits for a tunnel to come up.
const PATIENCE: Duration = Duration::from_secs(75);
/// How long a tunnel nobody paired over stays: longer than an invite.
const UNUSED: Duration = Duration::from_mins(11);
/// How long `ssh` gets to end before it is killed.
const GRACE: Duration = Duration::from_secs(2);

/// A tunnel as the state directory keeps it. It holds no secret.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Saved {
    /// The peer it leads to; `None` until one paired over it.
    #[serde(with = "id")]
    node: Option<NodeId>,
    destination: Destination,
    local_port: u16,
    remote_port: u16,
    /// The `ssh` that runs for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh: Option<Process>,
}

/// A node id as its text, which a person can compare.
mod id {
    use super::NodeId;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    #[expect(clippy::ref_option, reason = "serde calls it so")]
    pub(super) fn serialize<S: Serializer>(
        node: &Option<NodeId>,
        to: S,
    ) -> Result<S::Ok, S::Error> {
        match node {
            Some(node) => to.collect_str(node),
            None => to.serialize_none(),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        from: D,
    ) -> Result<Option<NodeId>, D::Error> {
        let text = Option::<String>::deserialize(from)?;
        text.map(|text| text.parse().map_err(D::Error::custom))
            .transpose()
    }
}

/// A process, told apart from a later one with its pid by its start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Process {
    pid: NonZeroU32,
    started: String,
}

impl Process {
    async fn stop(self) {
        let record = HarnessRecord {
            epoch: Epoch::FIRST,
            pid: self.pid,
            started: self.started,
        };
        if let Err(error) = record.stop(GRACE).await {
            tracing::warn!(pid = self.pid, %error, "an ssh a tunnel left could not be ended");
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Starting,
    Up,
    Down(String),
}

/// A tunnel this node keeps.
pub(crate) struct Tunnel {
    saved: Mutex<Saved>,
    state: watch::Sender<State>,
    /// Ends the wait before the next attempt.
    now: Notify,
    end: watch::Sender<bool>,
    /// True once its `ssh` is gone for good.
    ended: watch::Sender<bool>,
}

impl Tunnel {
    fn new(saved: Saved) -> Arc<Self> {
        Arc::new(Self {
            saved: Mutex::new(saved),
            state: watch::Sender::new(State::Starting),
            now: Notify::new(),
            end: watch::Sender::new(false),
            ended: watch::Sender::new(false),
        })
    }

    fn saved(&self) -> Saved {
        lock(&self.saved).clone()
    }

    fn local(&self) -> SocketAddr {
        (Ipv4Addr::LOCALHOST, lock(&self.saved).local_port).into()
    }

    /// The end of the tunnel on this machine, or why it leads nowhere now.
    pub(crate) fn up(&self) -> Result<SocketAddr, String> {
        match &*self.state.borrow() {
            State::Up => Ok(self.local()),
            State::Starting => Err("the SSH connection is being opened".to_owned()),
            State::Down(reason) => Err(reason.clone()),
        }
    }

    /// As `up`, after another attempt if it is down.
    async fn wait_up(&self) -> Result<SocketAddr, String> {
        let mut state = self.state.subscribe();
        if *self.end.borrow() {
            return self.up();
        }
        if matches!(&*state.borrow_and_update(), State::Down(_)) {
            self.now.notify_one();
            // The attempt it asked for, not the failure from before.
            let _ = tokio::time::timeout(PATIENCE, state.changed()).await;
        }
        let settled = state.wait_for(|state| *state != State::Starting);
        let _ = tokio::time::timeout(PATIENCE, settled).await;
        self.up()
    }

    async fn stop(&self) {
        self.end.send_replace(true);
        let mut ended = self.ended.subscribe();
        let gone = ended.wait_for(|ended| *ended);
        if tokio::time::timeout(GRACE * 3, gone).await.is_err() {
            tracing::warn!("an SSH connection did not end in time");
        }
    }
}

/// Every tunnel of a node. A change holds the list until it is on disk.
#[derive(Default)]
pub(crate) struct Tunnels(Mutex<Vec<Arc<Tunnel>>>);

impl Tunnels {
    fn find(&self, wanted: impl Fn(&Saved) -> bool) -> Option<Arc<Tunnel>> {
        let all = lock(&self.0);
        all.iter().find(|one| wanted(&lock(&one.saved))).cloned()
    }

    /// Changes the list and keeps it. When it cannot be written, the change
    /// stands and the error is the caller's to tell.
    fn change<T>(
        &self,
        state: &StateDir,
        change: impl FnOnce(&mut Vec<Arc<Tunnel>>) -> T,
    ) -> Result<T, NodeError> {
        let mut all = lock(&self.0);
        let result = change(&mut all);
        let saved: Vec<Saved> = all.iter().map(|one| one.saved()).collect();
        local::write(&state.tunnels(), &saved)?;
        Ok(result)
    }
}

impl Node {
    /// The tunnel to `peer`, if it is reached through one.
    pub(crate) fn tunnel_to(&self, peer: NodeId) -> Option<Arc<Tunnel>> {
        self.tunnels.find(|saved| saved.node == Some(peer))
    }

    /// The tunnel whose end is the only address in `addrs`.
    pub(crate) fn tunnel_at(&self, addrs: &[HostPort]) -> Option<Arc<Tunnel>> {
        let [HostPort::Addr(SocketAddr::V4(at))] = addrs else {
            return None;
        };
        (*at.ip() == Ipv4Addr::LOCALHOST)
            .then(|| self.tunnels.find(|saved| saved.local_port == at.port()))?
    }

    pub(crate) fn tunnel_state(&self, peer: NodeId) -> Option<PeerTunnel> {
        let tunnel = self.tunnel_to(peer)?;
        Some(PeerTunnel {
            destination: tunnel.saved().destination.to_string(),
            down: tunnel.up().err(),
        })
    }

    /// Waits for the tunnel to `peer`, if it has one, asking for an attempt
    /// at once when it is down: a person asked for this peer now.
    pub(crate) async fn await_tunnel(&self, peer: NodeId) {
        if let Some(tunnel) = self.tunnel_to(peer) {
            let _ = tunnel.wait_up().await;
        }
    }

    /// Opens the tunnels of the last run again. Called once, before the
    /// node takes a command.
    pub(crate) async fn start_tunnels(self: &Arc<Self>) {
        let mut saved = left(&self.cfg.state).await;
        let book = self.peers.snapshot();
        // One that paired nobody, or whose pairing went, leads nowhere.
        saved.retain(|one| one.node.is_some_and(|node| book.is_paired(node)));
        if saved.is_empty() {
            return;
        }
        let tunnels: Vec<_> = saved.into_iter().map(Tunnel::new).collect();
        let kept = self
            .tunnels
            .change(&self.cfg.state, |all| all.clone_from(&tunnels));
        if let Err(error) = kept {
            tracing::warn!(%error, "the list of SSH connections was not kept");
        }
        for tunnel in tunnels {
            tokio::spawn(keep(Arc::downgrade(self), tunnel));
        }
    }

    /// Opens a tunnel to the loopback port `remote_port` on `destination`,
    /// or finds the one there is, and waits until it leads there.
    pub(crate) async fn node_tunnel(
        self: &Arc<Self>,
        destination: &str,
        remote_port: u16,
    ) -> Result<Tunneled, NodeError> {
        let failed = |reason: String| NodeError::Ssh {
            destination: destination.to_owned(),
            reason,
        };
        let to: Destination = destination
            .parse()
            .map_err(|e: ssh::NotADestination| failed(e.to_string()))?;
        if remote_port == 0 {
            return Err(failed("port 0 leads nowhere".to_owned()));
        }
        let found = self
            .tunnels
            .find(|saved| saved.destination == to && saved.remote_port == remote_port);
        let tunnel = if let Some(found) = found {
            found
        } else {
            let tunnel = Tunnel::new(Saved {
                node: None,
                destination: to,
                local_port: free_port().map_err(|e| failed(e.to_string()))?,
                remote_port,
                ssh: None,
            });
            self.tunnels
                .change(&self.cfg.state, |all| all.push(Arc::clone(&tunnel)))?;
            tokio::spawn(keep(Arc::downgrade(self), Arc::clone(&tunnel)));
            tokio::spawn(drop_unused(Arc::downgrade(self), Arc::clone(&tunnel)));
            tunnel
        };
        match tunnel.wait_up().await {
            Ok(addr) => Ok(Tunneled {
                addr: addr.to_string(),
            }),
            Err(reason) => {
                if tunnel.saved().node.is_none() {
                    self.drop_tunnel(&tunnel).await?;
                }
                Err(failed(reason))
            }
        }
    }

    /// Makes `tunnel` the way to `peer`, which just paired over it. Another
    /// tunnel to `peer`, or to the same machine under an earlier identity,
    /// has no use any more.
    pub(crate) async fn adopt_tunnel(
        &self,
        tunnel: &Arc<Tunnel>,
        peer: NodeId,
    ) -> Result<(), NodeError> {
        let destination = tunnel.saved().destination;
        let old = self.tunnels.change(&self.cfg.state, |all| {
            lock(&tunnel.saved).node = Some(peer);
            let (old, kept) = std::mem::take(all).into_iter().partition(|one| {
                let saved = one.saved();
                !Arc::ptr_eq(one, tunnel)
                    && (saved.node == Some(peer) || saved.destination == destination)
            });
            *all = kept;
            old
        });
        let old: Vec<Arc<Tunnel>> = old?;
        for one in old {
            let gone = one.saved();
            one.stop().await;
            if let Some(node) = gone.node {
                self.move_address(node, gone.local_port, None)?;
            }
        }
        Ok(())
    }

    /// Ends the tunnel to `peer`, and returns where it led.
    pub(crate) async fn end_tunnel(&self, peer: NodeId) -> Result<Option<String>, NodeError> {
        let Some(tunnel) = self.tunnel_to(peer) else {
            return Ok(None);
        };
        self.drop_tunnel(&tunnel).await?;
        Ok(Some(tunnel.saved().destination.to_string()))
    }

    async fn drop_tunnel(&self, tunnel: &Arc<Tunnel>) -> Result<(), NodeError> {
        // Ended whether or not the list could be written.
        let dropped = self.tunnels.change(&self.cfg.state, |all| {
            all.retain(|one| !Arc::ptr_eq(one, tunnel));
        });
        tunnel.stop().await;
        dropped
    }

    /// Ends every `ssh`, for a node that stops. The list stays for the next start.
    pub(crate) async fn stop_tunnels(&self) {
        let all = lock(&self.tunnels.0).clone();
        for one in &all {
            one.end.send_replace(true);
        }
        for one in all {
            one.stop().await;
        }
    }

    /// Changes a tunnel's own fields, on disk too.
    fn note(&self, tunnel: &Tunnel, change: impl FnOnce(&mut Saved)) {
        let kept = self
            .tunnels
            .change(&self.cfg.state, |_| change(&mut lock(&tunnel.saved)));
        if let Err(error) = kept {
            tracing::warn!(%error, "the list of SSH connections was not kept");
        }
    }

    /// Replaces this machine's end of a tunnel in the addresses of `peer`.
    fn move_address(&self, peer: NodeId, old: u16, new: Option<u16>) -> Result<(), NodeError> {
        let at = |port: u16| HostPort::from(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        self.peers.update(|book| {
            if book.is_paired(peer) {
                book.forget_addr(peer, &at(old));
                if let Some(new) = new {
                    book.pair(peer, Some(at(new)));
                }
            }
        })?;
        Ok(())
    }
}

/// Ends each `ssh` that a node which was killed left running. No node runs
/// on `state`.
pub async fn end_left_ssh(state: &StateDir) {
    left(state).await;
}

/// The machines the node of `state` reaches through SSH, as its user named
/// them; none when that cannot be read.
#[must_use]
pub fn ssh_machines(state: &StateDir) -> Vec<String> {
    let saved = local::read::<Vec<Saved>>(&state.tunnels());
    let saved = saved.ok().flatten().unwrap_or_default();
    let paired = saved.into_iter().filter(|one| one.node.is_some());
    paired.map(|one| one.destination.into()).collect()
}

/// Ends each `ssh` a killed node left running, and returns its tunnels.
async fn left(state: &StateDir) -> Vec<Saved> {
    let read = local::read::<Vec<Saved>>(&state.tunnels());
    let mut saved = read.unwrap_or_else(|error| {
        tracing::warn!(%error, "the list of SSH connections does not read; run fabric add again for each machine");
        None
    })
    .unwrap_or_default();
    for one in &mut saved {
        if let Some(process) = one.ssh.take() {
            process.stop().await;
        }
    }
    saved
}

/// A port of this machine's loopback that nothing uses now.
fn free_port() -> std::io::Result<u16> {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    Ok(listener.local_addr()?.port())
}

async fn drop_unused(node: Weak<Node>, tunnel: Arc<Tunnel>) {
    tokio::time::sleep(UNUSED).await;
    if tunnel.saved().node.is_none()
        && let Some(node) = node.upgrade()
        && let Err(error) = node.drop_tunnel(&tunnel).await
    {
        tracing::warn!(%error, "an unused SSH connection was not dropped");
    }
}

/// Keeps `tunnel` up until it is told to end.
async fn keep(node: Weak<Node>, tunnel: Arc<Tunnel>) {
    let mut end = tunnel.end.subscribe();
    let mut wait = RETRY_MIN;
    while !*end.borrow() {
        tunnel.state.send_replace(State::Starting);
        let began = Instant::now();
        let Some(reason) = attempt(&node, &tunnel, &mut end).await else {
            break;
        };
        let destination = tunnel.saved().destination;
        tracing::info!(%destination, %reason, "an SSH connection ended");
        let refused = ssh::is_refusal(&reason);
        if began.elapsed() >= STABLE {
            wait = RETRY_MIN;
        }
        tunnel.state.send_replace(State::Down(reason));
        let pause = if refused { RETRY_REFUSED } else { wait };
        tokio::select! {
            () = tokio::time::sleep(pause) => {}
            () = tunnel.now.notified() => {}
            () = told(&mut end) => {}
        }
        wait = (wait * 2).min(RETRY_MAX);
    }
    tunnel
        .state
        .send_replace(State::Down("it was ended".to_owned()));
    tunnel.ended.send_replace(true);
}

/// Runs one `ssh` until it ends, and returns why; `None` when it was told to end.
async fn attempt(
    node: &Weak<Node>,
    tunnel: &Tunnel,
    end: &mut watch::Receiver<bool>,
) -> Option<String> {
    if let Err(error) = settle_port(&*node.upgrade()?, tunnel) {
        return Some(format!("no port on this machine for it: {error}"));
    }
    let saved = tunnel.saved();
    let spawned = ssh::tunnel(&saved.destination, saved.local_port, saved.remote_port)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn();
    let mut child = match spawned {
        Ok(child) => child,
        Err(error) => return Some(format!("ssh did not start: {error}")),
    };
    let pid = child.id().and_then(NonZeroU32::new);
    let said = child.stderr.take().map(|stderr| {
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            let mut last = None;
            while let Ok(Some(line)) = lines.next_line().await {
                last = ssh::reason(&line).or(last);
            }
            last
        })
    });
    if let Some(pid) = pid
        && let Some(started) = local::process_started(pid).await
    {
        let ssh = Some(Process { pid, started });
        node.upgrade()?.note(tunnel, |saved| saved.ssh = ssh);
    }
    let connected = tokio::select! {
        () = answers(tunnel.local()) => Ok(()),
        status = child.wait() => Err(Some(status)),
        () = tokio::time::sleep(CONNECT) => Err(None),
        () = told(end) => {
            finish(&mut child, pid).await;
            clear(node, tunnel);
            return None;
        }
    };
    let status = match connected {
        Ok(()) => {
            tunnel.state.send_replace(State::Up);
            node.upgrade()?.rejoin.notify_one();
            tokio::select! {
                status = child.wait() => Some(status),
                () = told(end) => {
                    finish(&mut child, pid).await;
                    clear(node, tunnel);
                    return None;
                }
            }
        }
        Err(status) => status,
    };
    // One that ended took its helpers along, and its pid may be another's.
    if status.is_none() {
        finish(&mut child, pid).await;
    }
    clear(node, tunnel);
    let last = match said {
        // A helper `ssh` started can keep its standard error open.
        Some(said) => tokio::time::timeout(Duration::from_secs(1), said)
            .await
            .ok()
            .and_then(Result::ok)
            .flatten(),
        None => None,
    };
    Some(match (last, status) {
        (Some(last), _) => last,
        (None, Some(Ok(status))) => format!("ssh ended ({status})"),
        (None, Some(Err(error))) => format!("ssh was lost: {error}"),
        (None, None) => format!("ssh did not connect within {} seconds", CONNECT.as_secs()),
    })
}

/// Returns once a tunnel is told to end.
async fn told(end: &mut watch::Receiver<bool>) {
    let _ = end.wait_for(|end| *end).await;
}

/// Forgets the process of `tunnel`, which ended.
fn clear(node: &Weak<Node>, tunnel: &Tunnel) {
    if let Some(node) = node.upgrade() {
        node.note(tunnel, |saved| saved.ssh = None);
    }
}

/// Gives `tunnel` another port here when a program took the one it had.
fn settle_port(node: &Node, tunnel: &Tunnel) -> Result<(), NodeError> {
    let old = tunnel.local();
    if std::net::TcpListener::bind(old).is_ok() {
        return Ok(());
    }
    let new = free_port().map_err(|e| NodeError::io("127.0.0.1", e))?;
    node.note(tunnel, |saved| saved.local_port = new);
    if let Some(peer) = tunnel.saved().node {
        node.move_address(peer, old.port(), Some(new))?;
    }
    Ok(())
}

/// Returns once `addr` takes a connection.
async fn answers(addr: SocketAddr) {
    while TcpStream::connect(addr).await.is_err() {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Ends `ssh` and what it started, such as a `ProxyCommand`.
async fn finish(child: &mut Child, pid: Option<NonZeroU32>) {
    use rustix::process::{Pid, Signal, kill_process_group};
    // Not waited for yet, so the pid is still its own.
    let group = pid.and_then(|pid| Pid::from_raw(i32::try_from(pid.get()).ok()?));
    let signal = |signal| {
        if let Some(group) = group {
            let _ = kill_process_group(group, signal);
        }
    };
    signal(Signal::TERM);
    if tokio::time::timeout(GRACE, child.wait()).await.is_err() {
        signal(Signal::KILL);
        let _ = child.wait().await;
    }
}
