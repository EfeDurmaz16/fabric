//! The TCP fallback: TLS over TCP with the stream multiplexer of the `mux` module.
//!
//! Invariant: the same pinned verifiers as QUIC decide the handshake, so a
//! peer that QUIC would refuse is refused here too, and a connection
//! surfaces only after that handshake. Every connection reports
//! `TransportKind::TcpTls`, so a caller can tell this slower path from QUIC.
//! A client that asks for the join exchange (`invite`) while an invite is
//! open gets that exchange and nothing else, and never surfaces.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use fabric_core::BoxFuture;
use fabric_core::id::NodeId;
use rustls::pki_types::ServerName;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{LazyConfigAcceptor, TlsConnector, TlsStream, client};

use crate::accept::{Handshakes, Inbox};
use crate::identity::NodeIdentity;
use crate::invite::{self, JOIN_ALPN, JoinError};
use crate::mux::{Mux, Side};
use crate::tls::{Credentials, Refusal, TlsError, Trust, check_alpn, peer_of};
use crate::transport::{Connection, DIAL_TIMEOUT, Transport, TransportError, TransportKind};

/// A TCP listener that dials and accepts under one node identity.
pub struct TcpTlsTransport {
    local_addr: SocketAddr,
    credentials: Arc<Credentials>,
    dial_timeout: Duration,
    inbox: Inbox,
}

impl std::fmt::Debug for TcpTlsTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TcpTlsTransport")
            .field("local_addr", &self.local_addr)
            .finish_non_exhaustive()
    }
}

impl TcpTlsTransport {
    /// Binds a TCP listener at `addr` that accepts paired peers and dials as `identity`.
    ///
    /// Call it inside a tokio runtime.
    pub fn bind(
        identity: &NodeIdentity,
        trust: Arc<dyn Trust>,
        addr: SocketAddr,
    ) -> Result<Self, TransportError> {
        let credentials = Arc::new(Credentials::new(identity)?);
        let acceptor = Acceptor {
            paired: Arc::new(credentials.server_config(Arc::clone(&trust))?),
            join: Arc::new(credentials.join_server_config()?),
            trust: Arc::clone(&trust),
        };
        let std_listener = std::net::TcpListener::bind(addr)?;
        std_listener.set_nonblocking(true)?;
        let listener = TcpListener::from_std(std_listener)?;
        let local_addr = listener.local_addr()?;
        let inbox = Inbox::spawn(trust, |handshakes| {
            accept_loop(listener, acceptor, handshakes)
        });
        Ok(Self {
            local_addr,
            credentials,
            dial_timeout: DIAL_TIMEOUT,
            inbox,
        })
    }

    /// Closes the listener.
    pub(crate) fn stop_accepting(&self) {
        self.inbox.stop();
    }

    /// Sets how long a dial may take, TCP connect and TLS handshake together.
    #[must_use]
    pub fn with_dial_timeout(mut self, timeout: Duration) -> Self {
        self.dial_timeout = timeout;
        self
    }

    /// Dials within the dial timeout: an address that drops SYNs costs that
    /// long, not the operating system's connect timeout of a minute or more.
    async fn dial(
        &self,
        peer: NodeId,
        addr: SocketAddr,
    ) -> Result<Box<dyn Connection>, TransportError> {
        tokio::time::timeout(self.dial_timeout, self.connect_and_handshake(peer, addr))
            .await
            .map_err(|_| TransportError::Timeout(self.dial_timeout))?
    }

    async fn connect_and_handshake(
        &self,
        peer: NodeId,
        addr: SocketAddr,
    ) -> Result<Box<dyn Connection>, TransportError> {
        let refusal = Arc::new(Refusal::default());
        let config = self.credentials.client_config(peer, &refusal)?;
        let tls = tls_connect(config, &refusal, peer, addr).await?;
        check_alpn(tls.get_ref().1.alpn_protocol())?;
        Ok(Box::new(Mux::spawn(
            TlsStream::Client(tls),
            Side::Dialer,
            peer,
            addr,
        )))
    }

    /// Runs the join exchange with the inviting node `peer` at `addr`.
    ///
    /// Returns that node's name. The secret in `request` leaves only after the handshake proved the
    /// node there is `peer`.
    pub(crate) async fn join(
        &self,
        peer: NodeId,
        addr: SocketAddr,
        request: &[u8],
    ) -> Result<String, JoinTry> {
        let handshake = async {
            let refusal = Arc::new(Refusal::default());
            let config = self.credentials.join_client_config(peer, &refusal)?;
            let tls = tls_connect(config, &refusal, peer, addr).await?;
            if tls.get_ref().1.alpn_protocol() == Some(JOIN_ALPN) {
                Ok(tls)
            } else {
                Err(TransportError::Tls(TlsError::NoAlpn))
            }
        };
        let mut tls = tokio::time::timeout(JOIN_DIAL_TIMEOUT, handshake)
            .await
            .unwrap_or(Err(TransportError::Timeout(JOIN_DIAL_TIMEOUT)))
            .map_err(|err| match err {
                // A forged handshake ends the join, as it ends a dial.
                TransportError::Tls(TlsError::BadSignature) => {
                    JoinTry::Stop(JoinError::Unreachable(err))
                }
                err if no_such_protocol(&err) => JoinTry::Next(JoinError::Refused),
                err => JoinTry::Next(JoinError::Unreachable(err)),
            })?;
        tokio::time::timeout(JOIN_ANSWER_TIMEOUT, invite::ask(&mut tls, request))
            .await
            .unwrap_or_else(|_| {
                Err(JoinError::NoAnswer(crate::frame::FrameError::Io(
                    io::ErrorKind::TimedOut.into(),
                )))
            })
            .map_err(JoinTry::Stop)
    }
}

/// How a join at one address failed.
pub(crate) enum JoinTry {
    /// The secret was not sent, so the next address may be tried.
    Next(JoinError),
    /// The join is over, whatever addresses are left.
    Stop(JoinError),
}

/// How long one address of a join code gets to connect and finish its handshake.
const JOIN_DIAL_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the inviting node gets to answer; it ends the exchange itself after `HANDSHAKE_TIMEOUT`.
const JOIN_ANSWER_TIMEOUT: Duration = Duration::from_secs(12);

/// Whether the server refused the protocol asked for, as a node does that has no invite open.
fn no_such_protocol(err: &TransportError) -> bool {
    let TransportError::Handshake { source, .. } = err else {
        return false;
    };
    source
        .downcast_ref::<io::Error>()
        .and_then(io::Error::get_ref)
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
        .is_some_and(|err| {
            matches!(
                err,
                rustls::Error::AlertReceived(rustls::AlertDescription::NoApplicationProtocol)
            )
        })
}

/// Connects to `addr` and finishes a handshake in which it proved it is `peer`.
async fn tls_connect(
    config: rustls::ClientConfig,
    refusal: &Refusal,
    peer: NodeId,
    addr: SocketAddr,
) -> Result<client::TlsStream<TcpStream>, TransportError> {
    let tcp = TcpStream::connect(addr).await?;
    tcp.set_nodelay(true)?;
    let connector = TlsConnector::from(Arc::new(config));
    let name = ServerName::IpAddress(addr.ip().into());
    let tls = connector.connect(name, tcp).await.map_err(|err| {
        refusal.take().map_or_else(
            || TransportError::Handshake {
                addr,
                source: Box::new(err),
            },
            Into::into,
        )
    })?;
    let actual = peer_of(tls.get_ref().1.peer_certificates())?;
    if actual != peer {
        return Err(TlsError::PeerMismatch {
            expected: peer,
            actual,
        }
        .into());
    }
    Ok(tls)
}

/// How long the accept loop waits after the listener fails, for example out of file descriptors.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// How long an accepted socket may stay silent before its first handshake byte.
///
/// A dialer sends its `ClientHello` right after connecting, so this is far
/// shorter than `HANDSHAKE_TIMEOUT`: a host that connects and says nothing
/// gives its handshake slot back quickly.
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(2);

/// The two ways a client can be let in: as a paired peer, or for the join exchange.
#[derive(Clone)]
struct Acceptor {
    paired: Arc<rustls::ServerConfig>,
    join: Arc<rustls::ServerConfig>,
    trust: Arc<dyn Trust>,
}

impl Acceptor {
    /// Finishes one client's handshake, and the join exchange if that is what it asked for.
    ///
    /// The configuration is picked from the client's first message. The
    /// join one admits strangers and speaks only `JOIN_ALPN`; it is used
    /// only while an invite is open, so at any other time the client is
    /// refused as one that offers no protocol this node knows.
    async fn accept(
        self,
        tcp: TcpStream,
        remote: SocketAddr,
    ) -> Result<Option<Box<dyn Connection>>, TransportError> {
        let start = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), tcp).await?;
        let joins = self.trust.invite_open()
            && start
                .client_hello()
                .alpn()
                .is_some_and(|mut offered| offered.any(|name| name == JOIN_ALPN));
        if joins {
            let mut tls = start.into_stream(self.join).await?;
            if tls.get_ref().1.alpn_protocol() != Some(JOIN_ALPN) {
                return Err(TlsError::NoAlpn.into());
            }
            let peer = peer_of(tls.get_ref().1.peer_certificates())?;
            invite::answer(&mut tls, peer, self.trust)
                .await
                .map_err(|err| TransportError::Closed(Box::new(err)))?;
            return Ok(None);
        }
        let tls = start.into_stream(self.paired).await?;
        check_alpn(tls.get_ref().1.alpn_protocol())?;
        let peer = peer_of(tls.get_ref().1.peer_certificates())?;
        Ok(Some(Box::new(Mux::spawn(
            TlsStream::Server(tls),
            Side::Acceptor,
            peer,
            remote,
        ))))
    }
}

/// Hands every accepted socket to `handshakes` until the transport is dropped.
async fn accept_loop(listener: TcpListener, acceptor: Acceptor, handshakes: Handshakes) {
    loop {
        let (tcp, remote) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(err) => {
                tracing::warn!(error = %err, "tcp accept failed");
                tokio::time::sleep(ACCEPT_BACKOFF).await;
                continue;
            }
        };
        if let Err(err) = tcp.set_nodelay(true) {
            tracing::debug!(%remote, error = %err, "tcp nodelay refused");
        }
        let acceptor = acceptor.clone();
        let handshake = async move {
            let mut first = [0u8; 1];
            match tokio::time::timeout(FIRST_BYTE_TIMEOUT, tcp.peek(&mut first)).await {
                Ok(Ok(0)) => {
                    return Err(TransportError::Closed(Box::new(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "closed before its handshake",
                    ))));
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => return Err(err.into()),
                Err(_) => return Err(TransportError::Timeout(FIRST_BYTE_TIMEOUT)),
            }
            // On the heap: the accept loop keeps room on its stack for every
            // copy of a handshake it hands over.
            Box::pin(acceptor.accept(tcp, remote)).await
        };
        if !handshakes.run(remote, handshake).await {
            return;
        }
    }
}

impl Transport for TcpTlsTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::TcpTls
    }

    fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self.local_addr)
    }

    fn connect(
        &self,
        peer: NodeId,
        addr: SocketAddr,
    ) -> BoxFuture<'_, Result<Box<dyn Connection>, TransportError>> {
        Box::pin(self.dial(peer, addr))
    }

    fn accept(&self) -> BoxFuture<'_, Result<Box<dyn Connection>, TransportError>> {
        Box::pin(self.inbox.next())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[derive(Debug)]
    struct NoOne;

    impl Trust for NoOne {
        fn is_paired(&self, _node: NodeId) -> bool {
            false
        }
    }

    #[derive(Debug)]
    struct Everyone;

    impl Trust for Everyone {
        fn is_paired(&self, _node: NodeId) -> bool {
            true
        }
    }

    /// A paired client that offers no ALPN finishes its TLS handshake, but
    /// the acceptor never hands its socket to the multiplexer: the bytes
    /// after the handshake may be framed some other way.
    #[tokio::test]
    async fn a_paired_client_without_alpn_never_reaches_the_queue() {
        let server = NodeIdentity::generate().unwrap();
        let transport =
            TcpTlsTransport::bind(&server, Arc::new(Everyone), ([127, 0, 0, 1], 0).into()).unwrap();
        let client = Credentials::new(&NodeIdentity::generate().unwrap()).unwrap();
        let mut config = client
            .client_config(server.node_id(), &Arc::new(Refusal::default()))
            .unwrap();
        config.alpn_protocols.clear();
        let tcp = TcpStream::connect(transport.local_addr).await.unwrap();
        let name = ServerName::IpAddress(transport.local_addr.ip().into());
        let mut tls = TlsConnector::from(Arc::new(config))
            .connect(name, tcp)
            .await
            .expect("TLS alone lets a client without ALPN finish");
        assert_eq!(tls.get_ref().1.alpn_protocol(), None);
        let queued = tokio::time::timeout(Duration::from_millis(500), transport.accept()).await;
        assert!(queued.is_err(), "the connection reached the queue");
        let mut byte = [0u8; 1];
        let read = tokio::time::timeout(Duration::from_secs(2), tls.read(&mut byte)).await;
        assert!(
            matches!(read, Ok(Ok(0) | Err(_))),
            "the acceptor must close it"
        );
    }

    /// A host that connects and sends nothing loses its socket after
    /// `FIRST_BYTE_TIMEOUT`, not the whole handshake timeout, so silent
    /// sockets give their handshake slots back quickly.
    #[tokio::test]
    async fn a_socket_silent_past_the_first_byte_timeout_is_closed() {
        let identity = NodeIdentity::generate().unwrap();
        let transport =
            TcpTlsTransport::bind(&identity, Arc::new(NoOne), ([127, 0, 0, 1], 0).into()).unwrap();
        let mut silent = TcpStream::connect(transport.local_addr).await.unwrap();
        let started = tokio::time::Instant::now();
        let mut byte = [0u8; 1];
        let read = tokio::time::timeout(FIRST_BYTE_TIMEOUT * 2, silent.read(&mut byte)).await;
        assert!(
            matches!(read, Ok(Ok(0) | Err(_))),
            "the server must close the silent socket"
        );
        assert!(started.elapsed() + Duration::from_millis(100) >= FIRST_BYTE_TIMEOUT);
    }
}
