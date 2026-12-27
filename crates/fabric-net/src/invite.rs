//! One-time invites: how two nodes pair without anyone copying a node id
//! (ADR 0033).
//!
//! Invariant: a node pairs a stranger only when that stranger, inside a
//! pinned TLS 1.3 connection that proves its own node id, sends the secret
//! of the one invite that is open here. The secret is random, lives in
//! memory as a hash, and is spent before the peer is written to the book,
//! so it never pairs two peers. With no invite open the protocol is not
//! offered at all, so a stranger is refused as it always was.
//!
//! The exchange runs under its own ALPN on the TCP wire: one request, one
//! answer, and the connection ends. It never becomes a `Connection`, so
//! nothing above this crate can serve it.

use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use fabric_core::id::{NodeId, base32};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

use crate::frame::{FrameError, read_frame, write_frame};
use crate::peers::{HostPort, MAX_ADDRS};
use crate::tls::{Trust, provider};
use crate::transport::TransportError;

/// The ALPN protocol of the join exchange.
pub(crate) const JOIN_ALPN: &[u8] = b"fabric-join/1";

/// The longest an invite stays open.
pub const MAX_TTL: Duration = Duration::from_mins(10);

/// How many wrong secrets close an invite.
const MAX_WRONG: u8 = 5;

/// The most bytes one message of the exchange takes: eight DNS names fit.
const MAX_FRAME: usize = 4096;

/// What a code starts with; the digit is the version of what follows.
const PREFIX: &str = "fabjoin1";

/// The most characters of a code this node decodes: eight DNS names fit.
const MAX_TEXT: usize = 8192;

const SECRET_LEN: usize = 16;
const CHECK_LEN: usize = 4;

/// Why a text is not a join code. It never repeats the text, which may hold a secret.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum CodeError {
    /// It does not start as a code does.
    #[error("this is not a join code; a code starts with {PREFIX}")]
    NotACode,
    /// It starts as a code and does not read as one.
    #[error("the join code is incomplete or mistyped; copy the whole code again")]
    Damaged,
}

/// The system's random source gave no bytes.
#[derive(Debug, Clone, Copy, thiserror::Error)]
#[error("the system random source failed")]
pub struct NoRandomness;

/// The secret of one invite. It prints redacted.
#[derive(Clone)]
pub struct Secret([u8; SECRET_LEN]);

impl Secret {
    /// A new secret: 128 bits from the operating system.
    pub fn generate() -> Result<Self, NoRandomness> {
        let mut bytes = [0; SECRET_LEN];
        provider()
            .secure_random
            .fill(&mut bytes)
            .map_err(|_| NoRandomness)?;
        Ok(Self(bytes))
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret(<redacted>)")
    }
}

/// What the user carries to the other machine: which node invites, where
/// it listens, and the secret it accepts once.
#[derive(Debug, Clone)]
pub struct InviteCode {
    node: NodeId,
    secret: Secret,
    addrs: Vec<HostPort>,
}

/// The bytes of a code before its checksum.
#[derive(Serialize, Deserialize)]
struct CodeBody {
    node: [u8; 32],
    secret: [u8; SECRET_LEN],
    addrs: Vec<String>,
}

impl InviteCode {
    /// The code of an invite `node` opened with `secret` and serves at `addrs`, in the order to try them.
    #[must_use]
    pub fn new(node: NodeId, secret: Secret, addrs: Vec<HostPort>) -> Self {
        Self {
            node,
            secret,
            addrs,
        }
    }

    /// The node that invites.
    #[must_use]
    pub fn node(&self) -> NodeId {
        self.node
    }

    /// Where it listens, in the order to try.
    #[must_use]
    pub fn addrs(&self) -> &[HostPort] {
        &self.addrs
    }

    /// The code as text. It holds the secret, so there is no `Display`.
    pub fn to_text(&self) -> Result<String, CodeError> {
        let body = CodeBody {
            node: self.node.to_bytes(),
            secret: self.secret.0,
            addrs: self.addrs.iter().map(ToString::to_string).collect(),
        };
        let mut bytes = postcard::to_stdvec(&body).map_err(|_| CodeError::Damaged)?;
        let check = blake3::hash(&bytes);
        bytes.extend_from_slice(&check.as_bytes()[..CHECK_LEN]);
        Ok(format!("{PREFIX}{}", base32::encode(&bytes)))
    }

    /// Reads a code, skipping white space a terminal may have wrapped into it.
    pub fn parse(text: &str) -> Result<Self, CodeError> {
        if text.len() > MAX_TEXT {
            return Err(CodeError::NotACode);
        }
        let text: String = text.split_ascii_whitespace().collect();
        let body = text.strip_prefix(PREFIX).ok_or(CodeError::NotACode)?;
        let bytes = base32::decode(body).map_err(|_| CodeError::Damaged)?;
        let (body, check) = bytes
            .len()
            .checked_sub(CHECK_LEN)
            .and_then(|at| bytes.split_at_checked(at))
            .ok_or(CodeError::Damaged)?;
        if blake3::hash(body).as_bytes()[..CHECK_LEN] != *check {
            return Err(CodeError::Damaged);
        }
        let body: CodeBody = postcard::from_bytes(body).map_err(|_| CodeError::Damaged)?;
        if body.addrs.is_empty() || body.addrs.len() > MAX_ADDRS {
            return Err(CodeError::Damaged);
        }
        Ok(Self {
            node: NodeId::from_bytes(body.node),
            secret: Secret(body.secret),
            addrs: parse_addrs(&body.addrs).ok_or(CodeError::Damaged)?,
        })
    }

    /// The first message of the exchange, from a node that listens at `ours`.
    pub(crate) fn request(&self, ours: &[HostPort], name: &str) -> Result<Vec<u8>, FrameError> {
        encode(&JoinRequest {
            secret: self.secret.0,
            name: name.to_owned(),
            addrs: ours
                .iter()
                .take(MAX_ADDRS)
                .map(ToString::to_string)
                .collect(),
        })
    }
}

fn parse_addrs(texts: &[String]) -> Option<Vec<HostPort>> {
    texts.iter().map(|text| text.parse().ok()).collect()
}

/// The invite open on this node, if any. A new one closes the one before.
#[derive(Debug, Default)]
pub(crate) struct Invites(Mutex<Option<Open>>);

#[derive(Debug)]
struct Open {
    hash: blake3::Hash,
    ttl: Duration,
    since: Instant,
    /// `Instant` can stand still while the machine sleeps, so the wall
    /// clock ends an invite too.
    since_wall: SystemTime,
    wrong: u8,
}

impl Open {
    fn live(&self) -> bool {
        self.since.elapsed() < self.ttl && self.since_wall.elapsed().unwrap_or_default() < self.ttl
    }
}

impl Invites {
    /// Opens an invite for `ttl`, at most `MAX_TTL`, and returns its secret.
    pub(crate) fn open(&self, ttl: Duration) -> Result<Secret, NoRandomness> {
        let secret = Secret::generate()?;
        *self.slot() = Some(Open {
            hash: blake3::hash(&secret.0),
            ttl: ttl.min(MAX_TTL),
            since: Instant::now(),
            since_wall: SystemTime::now(),
            wrong: 0,
        });
        Ok(secret)
    }

    /// Closes the open invite, if any.
    pub(crate) fn close(&self) {
        *self.slot() = None;
    }

    /// Whether an invite is open now.
    pub(crate) fn is_open(&self) -> bool {
        self.slot().as_ref().is_some_and(Open::live)
    }

    /// Spends the open invite if `secret` is its secret. The hashes are
    /// compared in constant time, and one lock covers the look and the
    /// spending, so of two peers that send one secret one is accepted.
    pub(crate) fn spend(&self, secret: &Secret) -> bool {
        let mut slot = self.slot();
        let Some(open) = slot.as_mut().filter(|open| open.live()) else {
            *slot = None;
            return false;
        };
        let right = blake3::hash(&secret.0) == open.hash;
        open.wrong += u8::from(!right);
        if right || open.wrong >= MAX_WRONG {
            *slot = None;
        }
        right
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Option<Open>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// What a joining node sends.
#[derive(Serialize, Deserialize)]
struct JoinRequest {
    secret: [u8; SECRET_LEN],
    /// Where the joining node can be dialed; empty when it only dials.
    addrs: Vec<String>,
    /// What the joining node calls itself; a label, cleaned on receipt.
    name: String,
}

/// What the inviting node answers. A refusal gives no reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum JoinAnswer {
    Paired {
        /// What the inviting node calls itself; a label, cleaned on receipt.
        name: String,
    },
    Refused,
}

/// Why a join did not pair the two nodes.
#[derive(Debug, thiserror::Error)]
pub enum JoinError {
    /// The inviting node has no such invite open: the code is wrong, spent or expired.
    #[error("the code was not accepted")]
    Refused,
    /// No address of the code led to the inviting node.
    #[error("the inviting node did not answer: {0}")]
    Unreachable(#[source] TransportError),
    /// The secret was sent and no answer came, so the inviting node may have paired this one.
    #[error("the inviting node gave no answer to the code: {0}")]
    NoAnswer(#[source] FrameError),
}

fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, FrameError> {
    postcard::to_stdvec(message).map_err(|err| FrameError::Io(std::io::Error::other(err)))
}

/// Answers the one request of a peer whose handshake proved it is `peer`.
pub(crate) async fn answer<S>(
    stream: &mut S,
    peer: NodeId,
    trust: Arc<dyn Trust>,
) -> Result<(), FrameError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let payload = read_frame(stream, MAX_FRAME).await?;
    let request = postcard::from_bytes::<JoinRequest>(&payload)
        .ok()
        .filter(|request| request.addrs.len() <= MAX_ADDRS)
        .and_then(|request| {
            let addrs = parse_addrs(&request.addrs)?;
            Some((Secret(request.secret), addrs, request.name))
        });
    let paired = match request {
        // It writes the peer book, so it runs off the connection threads.
        Some((secret, addrs, name)) => {
            tokio::task::spawn_blocking(move || trust.redeem(peer, &secret, &addrs, &name))
                .await
                .unwrap_or_default()
        }
        None => None,
    };
    let answer = paired.map_or(JoinAnswer::Refused, |name| JoinAnswer::Paired { name });
    write_frame(stream, &encode(&answer)?, MAX_FRAME).await?;
    stream.shutdown().await.map_err(FrameError::Io)
}

/// Sends `request` to the inviting node over a connection that proved it, and reads its answer.
pub(crate) async fn ask<S>(stream: &mut S, request: &[u8]) -> Result<String, JoinError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    write_frame(stream, request, MAX_FRAME)
        .await
        .map_err(JoinError::NoAnswer)?;
    let payload = read_frame(stream, MAX_FRAME)
        .await
        .map_err(JoinError::NoAnswer)?;
    match postcard::from_bytes(&payload) {
        Ok(JoinAnswer::Paired { name }) => Ok(name),
        Ok(JoinAnswer::Refused) => Err(JoinError::Refused),
        Err(err) => Err(JoinError::NoAnswer(FrameError::Io(std::io::Error::other(
            err,
        )))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code() -> InviteCode {
        InviteCode::new(
            NodeId::from_bytes([7; 32]),
            Secret([9; SECRET_LEN]),
            vec![
                "192.0.2.7:7777".parse().unwrap(),
                "air.example:7777".parse().unwrap(),
            ],
        )
    }

    #[test]
    fn a_code_reads_back_and_a_damaged_one_does_not() {
        let text = code().to_text().unwrap();
        let (start, end) = text.split_at(40);
        let read = InviteCode::parse(&format!(" {start}\n{end}\n")).unwrap();
        assert_eq!(read.node(), code().node());
        assert_eq!(read.addrs(), code().addrs());
        assert_eq!(read.secret.0, code().secret.0);

        assert_eq!(
            InviteCode::parse("fab1abc").unwrap_err(),
            CodeError::NotACode
        );
        for cut in PREFIX.len()..text.len() {
            assert_eq!(
                InviteCode::parse(&text[..cut]).unwrap_err(),
                CodeError::Damaged
            );
        }
        let last = if text.ends_with('a') { 'b' } else { 'a' };
        let changed = format!("{}{last}{}", &text[..60], &text[61..]);
        if changed != text {
            assert!(InviteCode::parse(&changed).is_err());
        }
    }

    #[test]
    fn a_secret_never_prints() {
        let shown = format!("{:?}", code());
        assert!(shown.contains("redacted"), "{shown}");
        assert!(!shown.contains("9, 9"), "{shown}");
    }

    #[test]
    fn a_secret_is_spent_once() {
        let invites = Invites::default();
        assert!(!invites.is_open());
        let secret = invites.open(MAX_TTL).unwrap();
        assert!(invites.is_open());
        assert!(invites.spend(&secret));
        assert!(!invites.is_open());
        assert!(!invites.spend(&secret));
    }

    #[test]
    fn an_expired_or_replaced_secret_is_refused() {
        let invites = Invites::default();
        let expired = invites.open(Duration::ZERO).unwrap();
        assert!(!invites.is_open());
        assert!(!invites.spend(&expired));

        let first = invites.open(MAX_TTL).unwrap();
        let second = invites.open(MAX_TTL).unwrap();
        assert!(!invites.spend(&first));
        assert!(invites.spend(&second));
    }

    #[test]
    fn an_invite_lives_no_longer_than_the_limit() {
        let invites = Invites::default();
        invites.open(MAX_TTL * 100).unwrap();
        assert_eq!(invites.slot().as_ref().unwrap().ttl, MAX_TTL);
    }

    #[test]
    fn wrong_secrets_close_the_invite() {
        let invites = Invites::default();
        let secret = invites.open(MAX_TTL).unwrap();
        for _ in 0..MAX_WRONG {
            assert!(invites.is_open());
            assert!(!invites.spend(&Secret::generate().unwrap()));
        }
        assert!(!invites.is_open());
        assert!(!invites.spend(&secret));
    }
}
