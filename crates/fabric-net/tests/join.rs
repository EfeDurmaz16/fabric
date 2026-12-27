//! Two nodes over loopback pair through a one-time invite (ADR 0033), and
//! nothing but the right secret at the right time pairs anyone.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use fabric_core::id::NodeId;
use fabric_net::endpoint::{DialOrder, Endpoint};
use fabric_net::identity::NodeIdentity;
use fabric_net::invite::{InviteCode, JoinError, MAX_TTL, Secret};
use fabric_net::peers::{HostPort, Peers};
use fabric_net::tls::Trust;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

struct Node {
    peers: Arc<Peers>,
    endpoint: Endpoint,
    _dir: tempfile::TempDir,
}

impl Node {
    fn new() -> Result<Self, Box<dyn Error + Send + Sync>> {
        let dir = tempfile::tempdir()?;
        let peers = Peers::open(dir.path().join("peers"))?;
        let trust: Arc<dyn Trust> = peers.clone();
        let endpoint = Endpoint::bind(
            &NodeIdentity::generate()?,
            &trust,
            ([127, 0, 0, 1], 0).into(),
        )?;
        Ok(Self {
            peers,
            endpoint,
            _dir: dir,
        })
    }

    fn id(&self) -> NodeId {
        self.endpoint.node_id()
    }

    fn addr(&self) -> Result<HostPort, Box<dyn Error + Send + Sync>> {
        Ok(self.endpoint.local_addr()?.into())
    }

    fn invite(&self, ttl: Duration) -> Result<InviteCode, Box<dyn Error + Send + Sync>> {
        self.code(self.peers.invite(ttl)?)
    }

    fn code(&self, secret: Secret) -> Result<InviteCode, Box<dyn Error + Send + Sync>> {
        Ok(InviteCode::new(self.id(), secret, vec![self.addr()?]))
    }

    fn pairs_nobody(&self) -> bool {
        self.peers.snapshot().iter().next().is_none()
    }
}

#[tokio::test]
async fn the_right_code_pairs_the_node_that_presents_it() -> TestResult {
    let (host, guest) = (Node::new()?, Node::new()?);
    host.peers.names().name_self(host.id(), "desk.local")?;
    let code = host.invite(MAX_TTL)?;
    // An address where nothing listens comes first and is passed over.
    let unused = std::net::TcpListener::bind("127.0.0.1:0")?;
    let closed = HostPort::from(unused.local_addr()?);
    drop(unused);
    let text = code.to_text()?;
    let read = InviteCode::parse(&text)?;
    assert_eq!(read.node(), host.id());

    let ours = vec![guest.addr()?, "guest.example:7777".parse()?];
    let reached = guest.endpoint.join(&code, &ours, "guest").await?;
    assert_eq!(reached.addr, host.addr()?);
    assert_eq!(reached.name, "desk");
    let names = host.peers.names().all();
    let kept = names.iter().find(|one| one.node == guest.id());
    assert_eq!(kept.ok_or("no name")?.name.as_str(), "guest");
    let book = host.peers.snapshot();
    assert_eq!(book.get(guest.id()).ok_or("not paired")?.addrs(), ours);
    assert_eq!(book.iter().count(), 1);

    // The exchange itself is no session: the host has nothing to serve
    // until the guest dials as the paired peer it now is.
    let queued = tokio::time::timeout(Duration::from_millis(200), host.endpoint.accept()).await;
    assert!(queued.is_err(), "the join surfaced as a connection");
    guest
        .endpoint
        .dial(host.id(), host.endpoint.local_addr()?)
        .await?;
    let session = tokio::time::timeout(Duration::from_secs(5), host.endpoint.accept()).await??;
    assert_eq!(session.peer(), guest.id());

    let mut detour = InviteCode::parse(&text)?;
    assert!(matches!(
        guest.endpoint.join(&detour, &[], "guest").await,
        Err(JoinError::Refused)
    ));
    detour = InviteCode::new(
        host.id(),
        host.peers.invite(MAX_TTL)?,
        vec![closed, host.addr()?],
    );
    assert_eq!(
        guest.endpoint.join(&detour, &[], "guest").await?.addr,
        host.addr()?
    );
    Ok(())
}

#[tokio::test]
async fn a_wrong_spent_or_expired_secret_pairs_nobody() -> TestResult {
    let (host, first, second) = (Node::new()?, Node::new()?, Node::new()?);
    let refused = |answer| matches!(answer, Err(JoinError::Refused));

    // No invite was ever open.
    let guess = host.code(Secret::generate()?)?;
    assert!(refused(second.endpoint.join(&guess, &[], "guest").await));

    let expired = host.invite(Duration::from_millis(1))?;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(refused(second.endpoint.join(&expired, &[], "guest").await));

    let code = host.invite(MAX_TTL)?;
    assert!(refused(second.endpoint.join(&guess, &[], "guest").await));
    assert!(host.pairs_nobody());

    first.endpoint.join(&code, &[], "guest").await?;
    assert!(refused(second.endpoint.join(&code, &[], "guest").await));
    let book = host.peers.snapshot();
    assert!(book.is_paired(first.id()));
    assert!(!book.is_paired(second.id()));
    Ok(())
}

#[tokio::test]
async fn of_two_nodes_with_one_code_one_is_paired() -> TestResult {
    let host = Node::new()?;
    let guests = [Node::new()?, Node::new()?, Node::new()?];
    let code = host.invite(MAX_TTL)?;
    let (a, b, c) = tokio::join!(
        guests[0].endpoint.join(&code, &[], "guest"),
        guests[1].endpoint.join(&code, &[], "guest"),
        guests[2].endpoint.join(&code, &[], "guest"),
    );
    assert_eq!([a, b, c].iter().filter(|joined| joined.is_ok()).count(), 1);
    assert_eq!(host.peers.snapshot().iter().count(), 1);
    Ok(())
}

/// An open invite lets a stranger present a secret, and nothing more.
#[tokio::test]
async fn a_stranger_gets_no_session_while_an_invite_is_open() -> TestResult {
    let (host, stranger) = (Node::new()?, Node::new()?);
    let _code = host.invite(MAX_TTL)?;
    let addr = host.endpoint.local_addr()?;
    let id = host.id();
    // On either wire the client may finish its own side before it reads
    // the refusal, so what counts is that the host queues nothing.
    let _quic = stranger.endpoint.dial(id, addr).await;
    let stranger = stranger.endpoint.with_dial_order(DialOrder::TcpOnly);
    let _tcp = stranger.dial(id, addr).await;
    let queued = tokio::time::timeout(Duration::from_millis(300), host.endpoint.accept()).await;
    assert!(queued.is_err(), "a stranger got a session");
    assert!(host.pairs_nobody());
    Ok(())
}

/// A node that answers in place of the one the code names never sees the secret.
#[tokio::test]
async fn an_impostor_at_the_address_does_not_get_the_secret() -> TestResult {
    let (host, impostor, guest) = (Node::new()?, Node::new()?, Node::new()?);
    let secret = host.peers.invite(MAX_TTL)?;
    let _open = impostor.peers.invite(MAX_TTL)?;
    let lured = InviteCode::new(host.id(), secret.clone(), vec![impostor.addr()?]);
    assert!(matches!(
        guest.endpoint.join(&lured, &[], "guest").await,
        Err(JoinError::Unreachable(_))
    ));
    assert!(impostor.pairs_nobody());
    // The secret was not spent, so it still works where it belongs.
    guest
        .endpoint
        .join(&host.code(secret)?, &[], "guest")
        .await?;
    Ok(())
}
