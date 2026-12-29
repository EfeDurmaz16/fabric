//! TRIAL: iroh as one more way to reach a paired peer (proposed ADR, not accepted).
//!
//! Invariant: a connection surfaces only after iroh's TLS 1.3 handshake proved
//! the peer holds the key of its node id, and only when that id is paired. A
//! dialer names the id it wants, as on the other wires. iroh lets any key
//! finish the handshake, so an acceptor refuses a stranger in two places:
//! before the handshake when the relay names it, and right after it on a
//! direct path. Neither reads an application byte from it.
//!
//! No server of n0 takes part: no public relay, no address lookup. A peer is
//! dialed at the relay both nodes were given and at its known addresses.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use fabric_core::BoxFuture;
use fabric_core::id::NodeId;
use iroh::endpoint::{IncomingAddr, QuicTransportConfig, SendStream, VarInt, presets};
use iroh::tls::CaTlsConfig;
use iroh::{EndpointAddr, PublicKey, RelayConfig, RelayMap, RelayMode, RelayUrl, SecretKey};
use rustls::pki_types::CertificateDer;
use tokio::io::AsyncWrite;

use crate::accept::{Handshakes, Inbox, refresh};
use crate::frame::MAX_CONTROL_FRAME;
use crate::identity::NodeIdentity;
use crate::quic::STREAM_WINDOW;
use crate::rpc::MAX_CHUNK_RUNS;
use crate::tls::{ALPN, Trust};
use crate::transport::{
    Connection, DIAL_TIMEOUT, IDLE_TIMEOUT, Stream, Transport, TransportError, TransportKind,
};

/// Stands for "no IP address": a peer reached through the relay has none.
pub const NO_ADDR: SocketAddr = SocketAddr::new(std::net::IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0);

/// The relay both nodes use, run by the user.
#[derive(Debug, Clone)]
pub struct Relay {
    /// Where the relay listens, `https://host:port`.
    pub url: String,
    /// The relay's UDP port for address discovery; without it no hole is punched through a NAT.
    pub quic_port: Option<u16>,
    /// The relay's own root certificate (DER), when no public CA signed it.
    pub root: Option<Vec<u8>>,
}

/// Which paths the endpoint may use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Paths {
    /// The relay and direct paths; a connection moves to a direct one when it can.
    All,
    /// The relay alone, as on a network that drops UDP.
    RelayOnly,
}

/// An iroh endpoint that dials and accepts under one node identity.
#[derive(Debug)]
pub struct IrohTransport {
    endpoint: iroh::Endpoint,
    relay: Option<RelayUrl>,
    dial_timeout: Duration,
    inbox: Inbox,
}

fn config(err: impl std::fmt::Display) -> TransportError {
    TransportError::Config(err.to_string().into())
}

fn closed(err: impl std::fmt::Display) -> TransportError {
    TransportError::Closed(err.to_string().into())
}

/// The iroh key of a node: the same ed25519 seed as `node.key`, so the same id.
///
/// ring writes PKCS#8 with the seed at a fixed place; the public half of the
/// key made from it must be the node id, or nothing is bound.
fn secret_key(identity: &NodeIdentity) -> Result<SecretKey, TransportError> {
    const PREFIX: [u8; 16] = [
        0x30, 0x53, 0x02, 0x01, 0x01, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22, 0x04,
        0x20,
    ];
    let der = identity.pkcs8_der();
    let der = der.secret_pkcs8_der();
    // The first 16 bytes are the PKCS#8 header; its length byte differs
    // between encoders, so only the key's own tags are compared.
    let seed: [u8; 32] = der
        .get(16..48)
        .filter(|_| der.get(12..16) == PREFIX.get(12..16))
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| config("the node key is not in the expected PKCS#8 form"))?;
    let key = SecretKey::from_bytes(&seed);
    if key.public().as_bytes() == &identity.node_id().to_bytes() {
        Ok(key)
    } else {
        Err(config("the iroh key does not match the node id"))
    }
}

fn node_id(key: PublicKey) -> NodeId {
    NodeId::from_bytes(*key.as_bytes())
}

/// The window bounds of the `quic` module; iroh fixes the keep-alive at 5 s.
fn transport_config() -> Result<QuicTransportConfig, TransportError> {
    let window = MAX_CHUNK_RUNS as u64 * u64::from(STREAM_WINDOW) + MAX_CONTROL_FRAME as u64;
    Ok(QuicTransportConfig::builder()
        .max_idle_timeout(Some(IDLE_TIMEOUT.try_into().map_err(config)?))
        .stream_receive_window(VarInt::from_u32(STREAM_WINDOW))
        .receive_window(VarInt::from_u64(window).map_err(config)?)
        .max_concurrent_uni_streams(VarInt::from_u32(0))
        .build())
}

impl IrohTransport {
    /// Binds an iroh endpoint at `addr`, reachable through `relay` when one is given.
    ///
    /// It does not wait for the relay: a relay that is down leaves direct dials working.
    pub async fn bind(
        identity: &NodeIdentity,
        trust: Arc<dyn Trust>,
        addr: SocketAddr,
        relay: Option<&Relay>,
        paths: Paths,
    ) -> Result<Self, TransportError> {
        let mut builder = iroh::Endpoint::builder(presets::Minimal)
            .secret_key(secret_key(identity)?)
            .alpns(vec![ALPN.to_vec()])
            .transport_config(transport_config()?)
            .max_tls_tickets(0)
            .clear_ip_transports();
        if paths == Paths::All {
            builder = builder.bind_addr(addr).map_err(config)?;
        }
        let mut url = None;
        if let Some(relay) = relay {
            let parsed: RelayUrl = relay.url.parse().map_err(config)?;
            let quic = relay.quic_port.map(iroh_relay_quic);
            let map = RelayMap::from_iter([RelayConfig::new(parsed.clone(), quic)]);
            builder = builder.relay_mode(RelayMode::Custom(map));
            if let Some(root) = &relay.root {
                let root = CertificateDer::from(root.clone());
                builder = builder.ca_tls_config(CaTlsConfig::custom_roots([root]));
            }
            url = Some(parsed);
        }
        let endpoint = builder.bind().await.map_err(config)?;
        let accepting = endpoint.clone();
        let accept_trust = Arc::clone(&trust);
        let inbox = Inbox::spawn(trust, |handshakes| {
            accept_loop(accepting, accept_trust, handshakes)
        });
        Ok(Self {
            endpoint,
            relay: url,
            dial_timeout: DIAL_TIMEOUT,
            inbox,
        })
    }

    /// Sets how long a dial may take, handshake included.
    #[must_use]
    pub fn with_dial_timeout(mut self, timeout: Duration) -> Self {
        self.dial_timeout = timeout;
        self
    }

    /// Waits until the relay is connected; it never returns while there is none.
    pub async fn online(&self) {
        self.endpoint.online().await;
    }

    /// Dials `peer` through the relay and at every one of `addrs` at once.
    pub async fn dial(
        &self,
        peer: NodeId,
        addrs: &[SocketAddr],
    ) -> Result<Box<dyn Connection>, TransportError> {
        Ok(Box::new(self.dial_iroh(peer, addrs).await?))
    }

    /// As `dial`, but keeps the iroh type, so a measurement can read its paths.
    pub async fn dial_iroh(
        &self,
        peer: NodeId,
        addrs: &[SocketAddr],
    ) -> Result<IrohConnection, TransportError> {
        let key = PublicKey::from_bytes(&peer.to_bytes()).map_err(config)?;
        let mut target = EndpointAddr::new(key);
        if let Some(url) = &self.relay {
            target = target.with_relay_url(url.clone());
        }
        for addr in addrs.iter().filter(|a| **a != NO_ADDR) {
            target = target.with_ip_addr(*addr);
        }
        if target.is_empty() {
            return Err(TransportError::NoAddress(peer));
        }
        let dialing = self.endpoint.connect(target, ALPN);
        let inner = tokio::time::timeout(self.dial_timeout, dialing)
            .await
            .map_err(|_| TransportError::Timeout(self.dial_timeout))?
            .map_err(|err| TransportError::Handshake {
                addr: addrs.first().copied().unwrap_or(NO_ADDR),
                source: format!("{err:#}").into(),
            })?;
        Ok(IrohConnection { inner, peer })
    }
}

fn iroh_relay_quic(port: u16) -> iroh_relay::RelayQuicConfig {
    iroh_relay::RelayQuicConfig::new(port)
}

/// Hands every incoming connection to `handshakes` until the endpoint closes.
async fn accept_loop(endpoint: iroh::Endpoint, trust: Arc<dyn Trust>, handshakes: Handshakes) {
    while let Some(incoming) = endpoint.accept().await {
        let source = match incoming.remote_addr() {
            IncomingAddr::Ip(addr) => {
                if !incoming.remote_addr_validated() {
                    let _ = incoming.retry();
                    continue;
                }
                addr
            }
            // The relay proved this id to itself, so a stranger is dropped
            // here, before it learns this node's addresses.
            IncomingAddr::Relay { endpoint_id, .. } => {
                refresh(&trust).await;
                if !trust.is_paired(node_id(endpoint_id)) {
                    tracing::debug!(peer = %node_id(endpoint_id), "refusing a stranger at the relay");
                    incoming.ignore();
                    continue;
                }
                source_of(endpoint_id)
            }
            _ => {
                incoming.refuse();
                continue;
            }
        };
        let handshake = async move {
            let inner = incoming.await.map_err(|err| TransportError::Handshake {
                addr: source,
                source: err.to_string().into(),
            })?;
            let peer = node_id(inner.remote_id());
            Ok(Box::new(IrohConnection { inner, peer }) as Box<dyn Connection>)
        };
        if !handshakes.run(source, handshake).await {
            return;
        }
    }
}

/// The per-source handshake cap counts addresses; a relayed peer counts by its key instead.
fn source_of(key: PublicKey) -> SocketAddr {
    let mut octets = [0u8; 16];
    for (to, from) in octets.iter_mut().zip(key.as_bytes()) {
        *to = *from;
    }
    SocketAddr::from((Ipv6Addr::from(octets), 0))
}

impl Transport for IrohTransport {
    fn kind(&self) -> TransportKind {
        TransportKind::Iroh
    }

    fn local_addr(&self) -> Result<SocketAddr, TransportError> {
        Ok(self
            .endpoint
            .bound_sockets()
            .first()
            .copied()
            .unwrap_or(NO_ADDR))
    }

    fn connect(
        &self,
        peer: NodeId,
        addr: SocketAddr,
    ) -> BoxFuture<'_, Result<Box<dyn Connection>, TransportError>> {
        Box::pin(async move { self.dial(peer, &[addr]).await })
    }

    fn accept(&self) -> BoxFuture<'_, Result<Box<dyn Connection>, TransportError>> {
        Box::pin(self.inbox.next())
    }
}

/// One iroh connection; its path can change while it lives.
#[derive(Debug)]
pub struct IrohConnection {
    inner: iroh::endpoint::Connection,
    peer: NodeId,
}

impl IrohConnection {
    /// The path in use: `relay`, `direct <addr>` or `none`, and its round trip.
    #[must_use]
    pub fn path(&self) -> (String, Duration) {
        self.inner
            .paths()
            .iter()
            .find(iroh::endpoint::Path::is_selected)
            .map_or_else(
                || ("none".to_owned(), Duration::ZERO),
                |path| match path.remote_addr() {
                    iroh::TransportAddr::Ip(addr) => (format!("direct {addr}"), path.rtt()),
                    _ => ("relay".to_owned(), path.rtt()),
                },
            )
    }
}

impl Connection for IrohConnection {
    fn peer(&self) -> NodeId {
        self.peer
    }

    fn kind(&self) -> TransportKind {
        TransportKind::Iroh
    }

    fn remote_addr(&self) -> SocketAddr {
        self.inner
            .paths()
            .iter()
            .find(iroh::endpoint::Path::is_selected)
            .and_then(|path| match path.remote_addr() {
                iroh::TransportAddr::Ip(addr) => Some(*addr),
                _ => None,
            })
            .unwrap_or(NO_ADDR)
    }

    fn open(&self) -> BoxFuture<'_, Result<Stream, TransportError>> {
        Box::pin(async {
            let (send, recv) = self.inner.open_bi().await.map_err(closed)?;
            Ok(Stream::new(SendHalf::new(send), recv))
        })
    }

    fn next(&self) -> BoxFuture<'_, Result<Stream, TransportError>> {
        Box::pin(async {
            let (send, recv) = self.inner.accept_bi().await.map_err(closed)?;
            Ok(Stream::new(SendHalf::new(send), recv))
        })
    }

    fn close(&self) {
        self.inner.close(VarInt::from_u32(0), b"close");
    }
}

/// As `quic::SendHalf`: a stream dropped in the middle of a write is reset, not finished.
struct SendHalf {
    inner: SendStream,
    mid_write: bool,
}

impl SendHalf {
    fn new(inner: SendStream) -> Self {
        Self {
            inner,
            mid_write: false,
        }
    }
}

impl AsyncWrite for SendHalf {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        let polled = AsyncWrite::poll_write(Pin::new(&mut self.inner), cx, data);
        self.mid_write = polled.is_pending();
        polled
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_flush(Pin::new(&mut self.inner), cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        AsyncWrite::poll_shutdown(Pin::new(&mut self.inner), cx)
    }
}

impl Drop for SendHalf {
    fn drop(&mut self) {
        if self.mid_write {
            let _ = self.inner.reset(VarInt::from_u32(0));
        }
    }
}
