//! One node's endpoint: both transports on one port, QUIC first.
//!
//! Invariant: by default a dial tries QUIC first and falls back to TCP with
//! TLS only when QUIC did not complete within `quic_timeout`; the fallback is
//! reported with QUIC's failure in `Dialed::quic_failure`, never silent, so
//! the caller can show the slow path. Both transports listen on one port number,
//! so a user pastes one address at pairing. A forged handshake ends a dial
//! at once; any other refusal, such as another node at a stale address,
//! moves on to the next address.

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use fabric_core::id::NodeId;
use tokio::sync::Notify;

use crate::identity::NodeIdentity;
use crate::invite::{InviteCode, JoinError};
use crate::peers::HostPort;
use crate::quic::QuicTransport;
use crate::tcp::{JoinTry, TcpTlsTransport};
use crate::tls::{TlsError, Trust};
use crate::transport::{Connection, DIAL_TIMEOUT, Transport, TransportError};

/// How long QUIC gets before the dial falls back to TCP with TLS.
pub const QUIC_TIMEOUT: Duration = Duration::from_secs(3);

/// How long an address of a machine is tried alone.
pub const NEXT_ADDRESS: Duration = Duration::from_secs(1);

/// How many ports a bind to port 0 tries before it reports the TCP port taken.
pub const EPHEMERAL_TRIES: usize = 8;

/// Which wires a dial tries, and in which order.
///
/// Both wires always listen; this only shapes the dialing side, so two
/// nodes with different orders still reach each other on a wire they share.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DialOrder {
    /// QUIC within the QUIC timeout, then TCP with TLS.
    #[default]
    QuicThenTcp,
    /// QUIC only, for a network known to pass UDP.
    QuicOnly,
    /// TCP with TLS only, for a network that drops UDP.
    TcpOnly,
}

/// The most addresses one name's lookup is dialed at, so a name that
/// resolves to many dead addresses does not take long to fail.
pub const MAX_RESOLVED: usize = 4;

/// The first `MAX_RESOLVED` distinct addresses of a lookup, in its order.
fn first_resolved(addrs: impl IntoIterator<Item = SocketAddr>) -> Vec<SocketAddr> {
    let mut kept = Vec::with_capacity(MAX_RESOLVED);
    for addr in addrs {
        if kept.len() == MAX_RESOLVED {
            break;
        }
        if !kept.contains(&addr) {
            kept.push(addr);
        }
    }
    kept
}

/// Whether another address may still answer. A forged handshake ends the
/// dial.
fn failed_plainly(done: &Result<Dialed, TransportError>) -> bool {
    !matches!(
        done,
        Ok(_) | Err(TransportError::Tls(TlsError::BadSignature))
    )
}

/// The addresses to dial for `host`, its lookup bounded by `DIAL_TIMEOUT`.
async fn resolve(host: &HostPort) -> Result<Vec<SocketAddr>, TransportError> {
    let (name, port) = match host {
        HostPort::Addr(addr) => return Ok(vec![*addr]),
        HostPort::Name(name, port) => (name.as_str(), *port),
    };
    match tokio::time::timeout(DIAL_TIMEOUT, tokio::net::lookup_host((name, port))).await {
        Ok(Ok(addrs)) => Ok(first_resolved(addrs)),
        Ok(Err(err)) => {
            tracing::debug!(%host, error = %err, "name did not resolve");
            Err(TransportError::Io(err))
        }
        Err(_) => {
            tracing::debug!(%host, "name lookup timed out");
            Err(TransportError::Timeout(DIAL_TIMEOUT))
        }
    }
}

/// The failure to report for a join: a node that answered and refused says more than an address where none did.
fn unless_refused(last: JoinError, next: JoinError) -> JoinError {
    if matches!(last, JoinError::Refused) {
        last
    } else {
        next
    }
}

/// A connection and, when QUIC was not used, why.
///
/// Only `Endpoint::dial` builds one, so `quic_failure` is set exactly when
/// the dial fell back from QUIC to TCP with TLS. Under `DialOrder::TcpOnly`
/// the connection is TCP with TLS and `quic_failure` is `None`.
pub struct Dialed {
    connection: Box<dyn Connection>,
    quic_failure: Option<TransportError>,
}

impl Dialed {
    /// The connection.
    #[must_use]
    pub fn connection(&self) -> &dyn Connection {
        self.connection.as_ref()
    }

    /// Hands over the connection.
    #[must_use]
    pub fn into_connection(self) -> Box<dyn Connection> {
        self.connection
    }

    /// How QUIC failed before the dial fell back to TCP with TLS; `None` when QUIC served it.
    #[must_use]
    pub fn quic_failure(&self) -> Option<&TransportError> {
        self.quic_failure.as_ref()
    }
}

/// The transports of one node bound to one port.
#[derive(Debug)]
pub struct Endpoint {
    node: NodeId,
    quic: QuicTransport,
    tcp: TcpTlsTransport,
    quic_timeout: Duration,
    order: DialOrder,
}

/// An inviting node that paired this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Joined {
    /// The address of the code that led to it.
    pub addr: HostPort,
    /// What it calls itself, as it sent it.
    pub name: String,
}

impl Endpoint {
    /// Binds both transports at `addr`; with port 0 QUIC picks the port and TCP follows.
    ///
    /// The port QUIC picks is free for UDP but may be taken for TCP; with
    /// port 0 the bind then picks again, up to `EPHEMERAL_TRIES` times.
    /// Call it inside a tokio runtime.
    pub fn bind(
        identity: &NodeIdentity,
        trust: &Arc<dyn Trust>,
        addr: SocketAddr,
    ) -> Result<Self, TransportError> {
        let mut tries = if addr.port() == 0 { EPHEMERAL_TRIES } else { 1 };
        loop {
            let quic = QuicTransport::bind(identity, Arc::clone(trust), addr)?;
            match TcpTlsTransport::bind(identity, Arc::clone(trust), quic.local_addr()?) {
                Ok(tcp) => {
                    return Ok(Self {
                        node: identity.node_id(),
                        quic,
                        tcp,
                        quic_timeout: QUIC_TIMEOUT,
                        order: DialOrder::default(),
                    });
                }
                Err(TransportError::Io(err))
                    if err.kind() == std::io::ErrorKind::AddrInUse && tries > 1 =>
                {
                    tries -= 1;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// Sets how long QUIC gets before the dial falls back.
    #[must_use]
    pub fn with_quic_timeout(mut self, timeout: Duration) -> Self {
        self.quic_timeout = timeout;
        self
    }

    /// Sets which wires a dial tries.
    #[must_use]
    pub fn with_dial_order(mut self, order: DialOrder) -> Self {
        self.order = order;
        self
    }

    /// This node's id.
    #[must_use]
    pub fn node_id(&self) -> NodeId {
        self.node
    }

    /// The address both transports listen on.
    pub fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        self.quic.local_addr()
    }

    /// Dials `peer` at `addr` on the wires the dial order names: QUIC
    /// within `quic_timeout`, then TCP with TLS, by default.
    pub async fn dial(&self, peer: NodeId, addr: SocketAddr) -> Result<Dialed, TransportError> {
        match self.order {
            DialOrder::QuicThenTcp => {}
            DialOrder::QuicOnly => {
                let connection =
                    tokio::time::timeout(self.quic_timeout, self.quic.connect(peer, addr))
                        .await
                        .map_err(|_| TransportError::Timeout(self.quic_timeout))??;
                return Ok(Dialed {
                    connection,
                    quic_failure: None,
                });
            }
            DialOrder::TcpOnly => {
                return self.dial_tcp(peer, addr).await;
            }
        }
        let quic_failure = if self.local_addr()?.ip().is_loopback() && !addr.ip().is_loopback() {
            // A UDP socket bound to loopback cannot send off this machine,
            // so waiting for QUIC would only cost the timeout.
            TransportError::Io(std::io::ErrorKind::AddrNotAvailable.into())
        } else {
            match tokio::time::timeout(self.quic_timeout, self.quic.connect(peer, addr)).await {
                Ok(Ok(connection)) => {
                    return Ok(Dialed {
                        connection,
                        quic_failure: None,
                    });
                }
                Ok(Err(TransportError::Tls(err))) => return Err(TransportError::Tls(err)),
                Ok(Err(err)) => err,
                Err(_) => TransportError::Timeout(self.quic_timeout),
            }
        };
        tracing::info!(%peer, %addr, quic = %quic_failure, "falling back to tcp+tls");
        let connection = self.tcp.connect(peer, addr).await?;
        Ok(Dialed {
            connection,
            quic_failure: Some(quic_failure),
        })
    }

    /// Dials `peer` at `addr` over TCP with TLS, whatever the dial order:
    /// for the end of a tunnel that carries TCP only.
    pub async fn dial_tcp(&self, peer: NodeId, addr: SocketAddr) -> Result<Dialed, TransportError> {
        Ok(Dialed {
            connection: self.tcp.connect(peer, addr).await?,
            quic_failure: None,
        })
    }

    /// Dials `peer` at the first of `addrs` that answers, resolving names as needed.
    ///
    /// The next address is tried when the one before it failed, or beside
    /// it after `NEXT_ADDRESS`: the addresses a machine has at home are dead
    /// on the road, and each would cost its whole timeout.
    ///
    /// A name lookup gets `DIAL_TIMEOUT`, as a dial does. Only the first
    /// `MAX_RESOLVED` distinct addresses a name resolves to are dialed.
    ///
    /// An address where another node answers, which a stale address can
    /// do after DHCP gave it away, is skipped like one that does not
    /// answer. A handshake signed with a key the certificate does not name
    /// is a forgery, and ends the dial.
    pub async fn dial_any(
        &self,
        peer: NodeId,
        addrs: &[HostPort],
    ) -> Result<Dialed, TransportError> {
        self.dial_from(peer, addrs).await
    }

    fn dial_from<'a>(
        &'a self,
        peer: NodeId,
        addrs: &'a [HostPort],
    ) -> Pin<Box<dyn Future<Output = Result<Dialed, TransportError>> + Send + 'a>> {
        Box::pin(async move {
            let Some((host, others)) = addrs.split_first() else {
                return Err(TransportError::NoAddress(peer));
            };
            if others.is_empty() {
                return self.dial_host(peer, host).await;
            }
            let failed = Notify::new();
            let first = async {
                let done = self.dial_host(peer, host).await;
                failed.notify_one();
                done
            };
            let others = async {
                let _ = tokio::time::timeout(NEXT_ADDRESS, failed.notified()).await;
                self.dial_from(peer, others).await
            };
            tokio::pin!(first, others);
            // Returning drops the dial that lost, which closes it.
            let (done, first_ended) = tokio::select! {
                biased;
                done = &mut first => (done, true),
                done = &mut others => (done, false),
            };
            if !failed_plainly(&done) {
                return done;
            }
            if first_ended {
                return others.await;
            }
            // What the last address said is what the caller hears.
            let first = first.await;
            if failed_plainly(&first) { done } else { first }
        })
    }

    /// Dials `peer` at the addresses `host` stands for, one after another.
    async fn dial_host(&self, peer: NodeId, host: &HostPort) -> Result<Dialed, TransportError> {
        let mut last = TransportError::NoAddress(peer);
        for addr in resolve(host).await? {
            let done = self.dial(peer, addr).await;
            if !failed_plainly(&done) {
                return done;
            }
            if let Err(err) = done {
                tracing::debug!(%peer, %addr, error = %err, "dial failed");
                last = err;
            }
        }
        Err(last)
    }

    /// Presents `code` to the node that made it, at the first of its
    /// addresses where that node answers, and returns that address.
    ///
    /// `ours` is where this node can be dialed and `name` what it calls
    /// itself, for the other to keep. The
    /// caller pairs the inviting node once this returns `Ok`. The secret is
    /// sent at most once: after it left, no other address is tried.
    pub async fn join(
        &self,
        code: &InviteCode,
        ours: &[HostPort],
        name: &str,
    ) -> Result<Joined, JoinError> {
        let request = code.request(ours, name).map_err(JoinError::NoAnswer)?;
        let mut last = JoinError::Unreachable(TransportError::NoAddress(code.node()));
        for host in code.addrs() {
            let resolved = match resolve(host).await {
                Ok(resolved) => resolved,
                Err(err) => {
                    last = unless_refused(last, JoinError::Unreachable(err));
                    continue;
                }
            };
            for addr in resolved {
                match self.tcp.join(code.node(), addr, &request).await {
                    Ok(name) => {
                        return Ok(Joined {
                            addr: host.clone(),
                            name,
                        });
                    }
                    Err(JoinTry::Next(err)) => {
                        tracing::debug!(%addr, error = %err, "join failed at an address");
                        last = unless_refused(last, err);
                    }
                    Err(JoinTry::Stop(err)) => return Err(err),
                }
            }
        }
        Err(last)
    }

    /// Refuses new connections from now on. Live ones go on, and so do
    /// dials from here; `accept` ends once it handed out what was ready.
    pub fn stop_accepting(&self) {
        self.quic.stop_accepting();
        self.tcp.stop_accepting();
    }

    /// Whether a connection still holds this endpoint's UDP socket. TCP
    /// connections do not keep its port from being bound again.
    #[must_use]
    pub fn has_connections(&self) -> bool {
        self.quic.has_connections()
    }

    /// An endpoint that accepts again where this one did, after
    /// `stop_accepting`. It shares the UDP socket, so connections that
    /// still use it are left alone.
    pub fn reopen(
        &self,
        identity: &NodeIdentity,
        trust: &Arc<dyn Trust>,
    ) -> Result<Self, TransportError> {
        let addr = self.local_addr()?;
        // First, as it can fail.
        let tcp = TcpTlsTransport::bind(identity, Arc::clone(trust), addr)?;
        Ok(Self {
            node: identity.node_id(),
            quic: self.quic.reopen(identity, Arc::clone(trust))?,
            tcp,
            quic_timeout: self.quic_timeout,
            order: self.order,
        })
    }

    /// Waits for the next connection from a paired peer on either transport.
    ///
    /// Both transports finish handshakes in the background and only queue
    /// finished connections, so the transport that loses the race keeps
    /// its connection for the next call.
    pub async fn accept(&self) -> Result<Box<dyn Connection>, TransportError> {
        tokio::select! {
            quic = self.quic.accept() => quic,
            tcp = self.tcp.accept() => tcp,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lookup's repeats are dialed once, and no more than `MAX_RESOLVED` of its addresses are.
    #[test]
    fn a_lookup_is_dialed_at_its_first_distinct_addresses_only() {
        let addr = |n: u8| SocketAddr::from(([10, 0, 0, n], 7777));
        let many = [1, 1, 2, 3, 2, 4, 5, 6].map(addr);
        assert_eq!(first_resolved(many), [1, 2, 3, 4].map(addr));
        assert_eq!(first_resolved([addr(9), addr(9)]), [addr(9)]);
    }
}
