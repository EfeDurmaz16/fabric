//! Where a node listens, and the change from this machine only to the
//! network and back (ADR 0033).
//!
//! Invariant: a change interrupts nothing. Opening adds a listener beside
//! the ones there are. Closing stops new connections and leaves the live
//! ones until they end, because either side may run work over them.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, Mutex, Weak};

use fabric_client::api::Closed;
use fabric_net::endpoint::Endpoint;
use fabric_net::identity::NodeIdentity;
use fabric_net::peers::HostPort;
use fabric_net::tls::Trust;
use fabric_net::transport::TransportError;
use tokio::sync::Notify;

use crate::error::NodeError;
use crate::node::{Node, lock};

/// The port an invite opens when the user names none and it is free: the
/// one `fabric serve` listens on.
const INVITE_PORT: u16 = 7777;

/// This machine only, at a port the system picks.
const LOOPBACK: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);

/// A node's listeners.
pub(crate) struct Listeners {
    /// This node's key, for a listener opened later.
    identity: NodeIdentity,
    /// Held while one opens or closes, so two invites open one.
    changing: Mutex<()>,
    open: Mutex<Open>,
    /// Woken when a listener nobody closed ended.
    pub(crate) failed: Notify,
}

struct Open {
    /// The node dials from it and names it as its own.
    current: Arc<Endpoint>,
    /// Others that still accept.
    beside: Vec<Arc<Endpoint>>,
    /// The last one closed to the network, while connections made on it
    /// still hold its port, so that the same address can open again.
    closed: Option<Arc<Endpoint>>,
    /// The port paired machines know.
    port: Option<u16>,
    /// A machine reaches this node through a tunnel to the port it has now,
    /// so an invite must not move it.
    tunneled: bool,
}

impl Listeners {
    pub(crate) fn new(identity: NodeIdentity, first: Endpoint) -> Self {
        Self {
            identity,
            changing: Mutex::new(()),
            open: Mutex::new(Open {
                current: Arc::new(first),
                beside: Vec::new(),
                closed: None,
                port: None,
                tunneled: false,
            }),
            failed: Notify::new(),
        }
    }

    pub(crate) fn current(&self) -> Arc<Endpoint> {
        Arc::clone(&lock(&self.open).current)
    }

    fn accepts(&self, endpoint: &Arc<Endpoint>) -> bool {
        let open = lock(&self.open);
        std::iter::once(&open.current)
            .chain(&open.beside)
            .any(|one| Arc::ptr_eq(one, endpoint))
    }
}

/// Hands the connections of a listener to the node until it is closed.
pub(crate) async fn accept_on(endpoint: Arc<Endpoint>, node: Weak<Node>) {
    loop {
        let accepted = endpoint.accept().await;
        let Some(node) = node.upgrade() else { return };
        match accepted {
            Ok(connection) => {
                tokio::spawn(async move { node.accept_session(connection).await });
            }
            Err(TransportError::EndpointClosed) => {
                if node.listeners.accepts(&endpoint) {
                    node.listeners.failed.notify_one();
                }
                return;
            }
            Err(e) => tracing::warn!(error = %e, "accept failed"),
        }
    }
}

impl Node {
    /// Signs `message` as this node.
    pub(crate) fn sign(
        &self,
        message: &[u8],
    ) -> Result<fabric_core::managed::succession::Signature, fabric_net::identity::IdentityError>
    {
        self.listeners.identity.sign(message)
    }

    /// The endpoint this node dials from and names as its own.
    pub(crate) fn endpoint(&self) -> Arc<Endpoint> {
        self.listeners.current()
    }

    fn bind(&self, addr: SocketAddr) -> Result<Endpoint, TransportError> {
        let trust: Arc<dyn Trust> = self.peers.clone();
        Ok(Endpoint::bind(&self.listeners.identity, &trust, addr)?.with_dial_order(self.cfg.dial))
    }

    /// Where a tunnel to this node leads. From now on this node treats that
    /// port as one its user chose.
    pub(crate) fn keep_port(&self) -> Result<SocketAddr, NodeError> {
        let _changing = lock(&self.listeners.changing);
        let now = self.local_addr()?;
        lock(&self.listeners.open).tunneled = true;
        Ok(now)
    }

    /// Makes this node reachable from other machines, if it is not, and
    /// returns the address it listens on.
    ///
    /// A node that listens on loopback at a port the system picked gets a
    /// second listener, at `port`, else where it last had one, else at the
    /// usual port if that is free. One given a loopback port of its own was
    /// put there by its user, so it is left alone and refused, unless
    /// `named` says the user has another way in, such as a tunnel.
    pub(crate) fn open_to_network(
        self: &Arc<Self>,
        named: Option<&HostPort>,
    ) -> Result<SocketAddr, NodeError> {
        let _changing = lock(&self.listeners.changing);
        let now = self.local_addr()?;
        if !now.ip().is_loopback() {
            return Ok(now);
        }
        let fixed = (self.cfg.listen.ip().is_loopback() && self.cfg.listen.port() != 0)
            || lock(&self.listeners.open).tunneled;
        if fixed || named.is_some_and(|addr| addr.port() == now.port()) {
            if named.is_some() {
                return Ok(now);
            }
            return Err(NodeError::NoInviteAddress(format!(
                "this node listens on {now} only, which other machines cannot reach; stop it and start it with fabric serve --listen 0.0.0.0:{}, or name an address that leads to it with --addr HOST:PORT",
                now.port()
            )));
        }
        let any: IpAddr = match named.and_then(HostPort::socket_addr) {
            Some(SocketAddr::V6(_)) => Ipv6Addr::UNSPECIFIED.into(),
            _ => Ipv4Addr::UNSPECIFIED.into(),
        };
        let (closed, last) = {
            let mut open = lock(&self.listeners.open);
            (open.closed.take(), open.port)
        };
        let bound = match (named.map(HostPort::port), last) {
            (Some(port), _) | (None, Some(port)) => {
                self.bind_again(closed, SocketAddr::new(any, port))
            }
            (None, None) => self
                .bind(SocketAddr::new(any, INVITE_PORT))
                .or_else(|_| self.bind(SocketAddr::new(any, 0))),
        };
        let endpoint = Arc::new(bound.map_err(|e| {
            NodeError::NoInviteAddress(format!(
                "this node could not open a port for other machines: {e}; choose another one with --addr HOST:PORT"
            ))
        })?);
        let listen = endpoint.local_addr()?;
        {
            let mut open = lock(&self.listeners.open);
            let before = std::mem::replace(&mut open.current, Arc::clone(&endpoint));
            open.beside.push(before);
        }
        tokio::spawn(accept_on(endpoint, Arc::downgrade(self)));
        tracing::info!(addr = %listen, "opened a listener for other machines");
        Ok(listen)
    }

    /// Binds `addr`, through the socket of `closed` when live connections
    /// keep it at that port.
    fn bind_again(
        &self,
        closed: Option<Arc<Endpoint>>,
        addr: SocketAddr,
    ) -> Result<Endpoint, TransportError> {
        match closed {
            Some(closed)
                if closed.has_connections()
                    && closed.local_addr().is_ok_and(|at| at.port() == addr.port()) =>
            {
                let trust: Arc<dyn Trust> = self.peers.clone();
                Ok(closed
                    .reopen(&self.listeners.identity, &trust)?
                    .with_dial_order(self.cfg.dial))
            }
            // Dropped first: it may still hold the port.
            closed => {
                drop(closed);
                self.bind(addr)
            }
        }
    }

    /// Stops listening where other machines reach this node, and closes the
    /// open invite. Live connections go on until they end.
    ///
    /// From now on nobody but this node can open a connection to the peers
    /// it has an address for, so it keeps those up as it does with one it
    /// joined.
    pub(crate) fn node_close(self: &Arc<Self>) -> Result<Closed, NodeError> {
        self.peers.close_invite();
        let _changing = lock(&self.listeners.changing);
        let public =
            |one: &Arc<Endpoint>| one.local_addr().is_ok_and(|addr| !addr.ip().is_loopback());
        let needs_loopback = {
            let open = lock(&self.listeners.open);
            public(&open.current) && open.beside.iter().all(public)
        };
        // Bound first: a failure leaves the node as it was.
        let fresh = needs_loopback
            .then(|| self.bind(LOOPBACK).map(Arc::new))
            .transpose()?;
        if let Some(fresh) = &fresh {
            let accept = accept_on(Arc::clone(fresh), Arc::downgrade(self));
            tokio::spawn(accept);
        }
        let retired: Vec<Arc<Endpoint>> = {
            let mut open = lock(&self.listeners.open);
            let mut all = std::mem::take(&mut open.beside);
            all.push(Arc::clone(&open.current));
            all.extend(fresh);
            let (retired, kept): (Vec<_>, Vec<_>) = all.into_iter().partition(public);
            open.beside = kept;
            if let Some(current) = open.beside.pop() {
                open.current = current;
            }
            if let Some(last) = retired.last() {
                open.port = last.local_addr().ok().map(|addr| addr.port());
                open.closed = last.has_connections().then(|| Arc::clone(last));
            }
            retired
        };
        let mut closed = Vec::new();
        for endpoint in retired {
            closed.push(endpoint.local_addr()?);
            endpoint.stop_accepting();
        }
        if !closed.is_empty() {
            let dialed: Vec<_> = self
                .peers
                .snapshot()
                .iter()
                .filter(|entry| !entry.addrs().is_empty())
                .map(fabric_net::peers::PeerEntry::node)
                .collect();
            for peer in dialed {
                self.keep_joined(peer, true)?;
            }
            tracing::info!(?closed, "closed the listeners other machines reach");
        }
        Ok(Closed {
            listen: self.local_addr()?,
            closed,
        })
    }
}
