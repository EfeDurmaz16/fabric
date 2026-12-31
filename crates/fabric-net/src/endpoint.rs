//! One node's endpoint: both transports on one port, QUIC first.
//!
//! Invariant: by default a dial prefers QUIC. TCP with TLS starts
//! `QUIC_HEAD_START` later, or at once when QUIC fails, and the first wire
//! to finish serves. On a link that treats both alike that is QUIC, also
//! when its first packet was lost. A fallback is reported with QUIC's
//! failure in `Dialed::quic_failure`, never silent, so the caller can show
//! the slow path. The wire that loses is closed before a stream opens on it.
//! Both transports listen on one port number, so a user pastes one address
//! at pairing. A forged handshake on either wire ends a dial at once; any
//! other refusal, such as another node at a stale address, moves on to the
//! next address.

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

/// How long a QUIC dial may take.
pub const QUIC_TIMEOUT: Duration = Duration::from_secs(3);

/// How long QUIC runs alone before the dial starts TCP with TLS as well.
///
/// On a network that drops UDP, waiting out `QUIC_TIMEOUT` first left a
/// caller with a 3 s budget, such as the check before a launch, no time to
/// ask the peer at all. Each wire needs two round trips, and QUIC sends a
/// lost first packet again after 300 ms (`INITIAL_RTT` in `quic.rs`), so
/// with this head start that loss does not put a session on the slow wire,
/// however long the round trip is.
pub const QUIC_HEAD_START: Duration = Duration::from_millis(500);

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
    /// QUIC, with TCP and TLS started soon after it in case QUIC does not get through.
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
/// TCP with TLS serves in place of QUIC. Under `DialOrder::TcpOnly`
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

    /// Sets how long a QUIC dial may take.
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

    /// Dials `peer` at `addr` on the wires the dial order names: by default
    /// QUIC, and TCP with TLS beside it once QUIC had its head start.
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
        let started = tokio::time::Instant::now();
        // A UDP socket bound to loopback cannot send off this machine, so
        // QUIC fails at once here and TCP starts without its head start.
        let cannot_leave = self.local_addr()?.ip().is_loopback() && !addr.ip().is_loopback();
        let quic = async {
            if cannot_leave {
                let kind = std::io::ErrorKind::AddrNotAvailable;
                return Err(TransportError::Io(kind.into()));
            }
            tokio::time::timeout(self.quic_timeout, self.quic.connect(peer, addr))
                .await
                .unwrap_or(Err(TransportError::Timeout(self.quic_timeout)))
        };
        let head_start = tokio::time::sleep_until(started + QUIC_HEAD_START);
        let mut tcp = self.tcp.connect(peer, addr);
        tokio::pin!(quic, head_start);
        let mut tcp_runs = false;
        let mut quic_failure = None;
        let mut tcp_failure = None;
        // Returning drops the wire that lost, which closes it here and at
        // the peer.
        loop {
            tokio::select! {
                biased;
                done = &mut quic, if quic_failure.is_none() => match done {
                    Ok(connection) => return Ok(Dialed { connection, quic_failure: None }),
                    Err(TransportError::Tls(err)) => return Err(TransportError::Tls(err)),
                    Err(err) => {
                        tracing::info!(%peer, %addr, quic = %err, "falling back to tcp+tls");
                        quic_failure = Some(err);
                        tcp_runs = true;
                    }
                },
                () = &mut head_start, if !tcp_runs => tcp_runs = true,
                done = &mut tcp, if tcp_runs && tcp_failure.is_none() => match done {
                    Ok(connection) => {
                        let late = || TransportError::Timeout(started.elapsed());
                        return Ok(Dialed {
                            connection,
                            quic_failure: Some(quic_failure.unwrap_or_else(late)),
                        });
                    }
                    Err(TransportError::Tls(TlsError::BadSignature)) => {
                        return Err(TlsError::BadSignature.into());
                    }
                    Err(err) => tcp_failure = Some(err),
                },
            }
            if quic_failure.is_some()
                && let Some(err) = tcp_failure.take()
            {
                return Err(err);
            }
        }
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
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
    use tokio::net::{TcpListener, TcpStream, UdpSocket};
    use tokio_rustls::TlsAcceptor;

    use super::*;
    use crate::tls::tests::forged_server;
    use crate::transport::TransportKind;

    /// A lookup's repeats are dialed once, and no more than `MAX_RESOLVED` of its addresses are.
    #[test]
    fn a_lookup_is_dialed_at_its_first_distinct_addresses_only() {
        let addr = |n: u8| SocketAddr::from(([10, 0, 0, n], 7777));
        let many = [1, 1, 2, 3, 2, 4, 5, 6].map(addr);
        assert_eq!(first_resolved(many), [1, 2, 3, 4].map(addr));
        assert_eq!(first_resolved([addr(9), addr(9)]), [addr(9)]);
    }

    const ANY: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 0);
    /// One way on a slow link. A handshake of two round trips takes longer
    /// than `QUIC_HEAD_START`, so a dial starts both wires.
    const SLOW: Duration = Duration::from_millis(150);

    #[derive(Debug)]
    struct Everyone;

    impl Trust for Everyone {
        fn is_paired(&self, _: NodeId) -> bool {
            true
        }
    }

    /// Two endpoints, and an address in front of the second: one port number
    /// for UDP and TCP, which each test wires up as the link it needs.
    struct Link {
        client: Endpoint,
        server: Endpoint,
        identity: NodeIdentity,
        udp: UdpSocket,
        tcp: TcpListener,
        addr: SocketAddr,
    }

    async fn link() -> Link {
        let trust: Arc<dyn Trust> = Arc::new(Everyone);
        let identity = NodeIdentity::generate().unwrap();
        let client = NodeIdentity::generate().unwrap();
        loop {
            let udp = UdpSocket::bind(ANY).await.unwrap();
            let addr = udp.local_addr().unwrap();
            if let Ok(tcp) = TcpListener::bind(addr).await {
                return Link {
                    client: Endpoint::bind(&client, &trust, ANY).unwrap(),
                    server: Endpoint::bind(&identity, &trust, ANY).unwrap(),
                    identity,
                    udp,
                    tcp,
                    addr,
                };
            }
        }
    }

    /// Hands every datagram on after `delay`, and every answer back, but
    /// loses the first `lost` that the dialer sends.
    async fn relay_udp(front: UdpSocket, to: SocketAddr, delay: Duration, mut lost: usize) {
        let front = Arc::new(front);
        let back = Arc::new(UdpSocket::bind(ANY).await.unwrap());
        let mut dialer = None;
        let (mut up, mut down) = ([0; 2048], [0; 2048]);
        loop {
            let (socket, datagram, target) = tokio::select! {
                got = front.recv_from(&mut up) => {
                    let (len, from) = got.unwrap();
                    dialer = Some(from);
                    if lost > 0 {
                        lost -= 1;
                        continue;
                    }
                    (back.clone(), up[..len].to_vec(), to)
                }
                got = back.recv_from(&mut down) => {
                    let (len, _) = got.unwrap();
                    (front.clone(), down[..len].to_vec(), dialer.unwrap())
                }
            };
            tokio::spawn(async move {
                tokio::time::sleep(delay).await;
                let _ = socket.send_to(&datagram, target).await;
            });
        }
    }

    /// Hands every TCP connection on with `delay` each way; opening one
    /// costs its round trip too, as on a link.
    async fn relay_tcp(front: TcpListener, to: SocketAddr, delay: Duration) {
        async fn pump(mut from: OwnedReadHalf, mut to: OwnedWriteHalf, delay: Duration) {
            let mut buffer = vec![0; 16 << 10];
            while let Ok(len @ 1..) = from.read(&mut buffer).await {
                tokio::time::sleep(delay).await;
                if to.write_all(&buffer[..len]).await.is_err() {
                    break;
                }
            }
        }
        loop {
            let (dialer, _) = front.accept().await.unwrap();
            tokio::spawn(async move {
                tokio::time::sleep(2 * delay).await;
                let (dialer, node) = (dialer.into_split(), TcpStream::connect(to).await.unwrap());
                let node = node.into_split();
                tokio::join!(pump(dialer.0, node.1, delay), pump(node.0, dialer.1, delay));
            });
        }
    }

    /// The check before a launch gives a peer 3 s. On a network that drops
    /// UDP a dial that waited out QUIC first never reached the peer in that
    /// time, so a job taken over there also started here.
    #[tokio::test(flavor = "multi_thread")]
    async fn where_udp_is_dropped_tcp_serves_before_the_quic_timeout() {
        let link = link().await;
        let node = link.server.local_addr().unwrap();
        tokio::spawn(relay_tcp(link.tcp, node, Duration::ZERO));

        let started = std::time::Instant::now();
        let dialed = link.client.dial(link.identity.node_id(), link.addr).await;
        let dialed = dialed.unwrap();
        assert!(started.elapsed() < QUIC_TIMEOUT, "{:?}", started.elapsed());
        assert_eq!(dialed.connection().kind(), TransportKind::TcpTls);
        assert!(
            dialed.quic_failure().is_some(),
            "the fallback must say how QUIC failed"
        );
    }

    /// On a slow link QUIC is not done when TCP starts. It still serves, and
    /// the TCP dial that lost leaves no connection at the peer.
    #[tokio::test(flavor = "multi_thread")]
    async fn on_a_slow_link_quic_serves_and_tcp_leaves_nothing_at_the_peer() {
        let link = link().await;
        let node = link.server.local_addr().unwrap();
        tokio::spawn(relay_tcp(link.tcp, node, SLOW));
        tokio::spawn(relay_udp(link.udp, node, SLOW, 0));

        let started = std::time::Instant::now();
        let dialed = link.client.dial(link.identity.node_id(), link.addr).await;
        let dialed = dialed.unwrap();
        assert!(
            started.elapsed() > QUIC_HEAD_START,
            "{:?}",
            started.elapsed()
        );
        assert_eq!(dialed.connection().kind(), TransportKind::Quic);
        let accepted = link.server.accept().await.unwrap();
        assert_eq!(accepted.kind(), TransportKind::Quic);
        let second = tokio::time::timeout(10 * SLOW, link.server.accept()).await;
        assert!(second.is_err(), "the peer holds a second connection");
    }

    /// A lost first packet must not put a session on the slow wire.
    #[tokio::test(flavor = "multi_thread")]
    async fn quic_serves_though_its_first_packet_was_lost() {
        let link = link().await;
        let node = link.server.local_addr().unwrap();
        tokio::spawn(relay_tcp(link.tcp, node, Duration::ZERO));
        tokio::spawn(relay_udp(link.udp, node, Duration::ZERO, 1));

        let dialed = link.client.dial(link.identity.node_id(), link.addr).await;
        assert_eq!(dialed.unwrap().connection().kind(), TransportKind::Quic);
    }

    /// A port that refuses TCP says nothing about UDP.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_refused_tcp_connection_does_not_end_the_quic_dial() {
        let link = link().await;
        let node = link.server.local_addr().unwrap();
        drop(link.tcp);
        tokio::spawn(relay_udp(link.udp, node, 2 * SLOW, 0));

        let dialed = link.client.dial(link.identity.node_id(), link.addr).await;
        assert_eq!(dialed.unwrap().connection().kind(), TransportKind::Quic);
    }

    /// A forgery on TCP ends the dial, though QUIC would serve later.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_forged_handshake_on_tcp_ends_the_dial() {
        let link = link().await;
        let node = link.server.local_addr().unwrap();
        tokio::spawn(relay_udp(link.udp, node, 2 * SLOW, 0));
        let forged = TlsAcceptor::from(forged_server(&link.identity, Arc::new(Everyone)));
        tokio::spawn(async move {
            let (dialer, _) = link.tcp.accept().await.unwrap();
            let _ = forged.accept(dialer).await;
        });

        let dialed = link.client.dial(link.identity.node_id(), link.addr).await;
        assert!(
            matches!(dialed, Err(TransportError::Tls(TlsError::BadSignature))),
            "{:?}",
            dialed.err()
        );
    }
}
