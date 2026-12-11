//! Request and response over per-request streams (ADR 0005).
//!
//! Invariant: a session speaks for the application only after both nodes
//! exchanged `Hello` and agreed on the protocol version and on who the peer
//! is; every call carries a deadline that fires on the caller whatever the
//! peer does; and the caller trusts a chunk only after its bytes hash to
//! the id it asked for. One stream carries one request and its answer, so
//! a slow answer never holds up another. A serving session answers only a
//! peer that is still paired: it checks the trust decision before each
//! request and asks it again every `TRUST_RECHECK`, and closes the
//! connection once the peer is unpaired, however long the connection lives.
//! The work a node runs for one peer is capped over all the peer's
//! sessions, and so are the bytes of the requests it holds for the peer,
//! read or being read, so a peer that connects again, or holds several
//! connections, gets no more than one session's worth.
//!
//! The wire types `RequestBody`, `ResponseBody` and `JobResponse` are built
//! and matched here only. A caller asks through one typed method per
//! request, per-job requests included, and a `Service` answers through one
//! typed method per request, each with its own answer type, so neither can
//! pair a request with an answer of the wrong kind: a service cannot build
//! one, and a caller refuses one as `RpcError::UnexpectedResponse`. `Hello`
//! and `Ping` belong to this layer and never reach a service.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use fabric_core::BoxFuture;
use fabric_core::harness::HarnessKind;
use fabric_core::id::{ChunkId, Epoch, JobId, MoveId, NodeId, RecordHash, SnapshotId};
use fabric_core::lease::FencingToken;
use fabric_core::managed::launch::{
    GrantToken, Heartbeat, HeartbeatAnswer, InstructAnswer, Instruction, LaunchAnswer,
    LaunchRequest, Report, ReportAnswer,
};
use fabric_core::moves::MoveOffer;
use fabric_core::snapshot::MAX_CHUNK_LEN;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::time::timeout;

use crate::accept::refresh;
use crate::frame::{
    FrameError, MAX_BULK_FRAME, MAX_CONTROL_FRAME, MAX_FACADE_FRAME, MAX_STORED_CHUNK, Room,
    read_frame, read_header, read_payload, write_frame,
};
use crate::idle::{IdleReader, StallWriter};
use crate::tls::Trust;
use crate::transport::{Connection, Stream, TransportError, TransportKind};
use crate::wire::{
    AdvertWire, Appended, BoundedList, ChunkBatch, FacadeAnswer, FacadeMessage, Facts, Fault,
    FaultText, Fenced, Hello, JobAnswer, JobRequest, JobResponse, KnownWriter, ManifestChunks,
    MoveRequested, MoveState, Offered, PROTOCOL_VERSION, Pulled, RecordBytes, RecordPage, Request,
    RequestBody, RequestId, Response, ResponseBody, SecretNameText, Tools, VersionText, WireError,
    decode, encode, wall_clock_ms,
};

/// A clock difference between two nodes above this is logged at `Hello`.
pub const CLOCK_SKEW_WARN_MS: u64 = 10_000;

/// How often a serving session re-reads the trust decision, so an unpair ends a connection that stays open.
pub const TRUST_RECHECK: Duration = Duration::from_secs(5);

/// How long a peer may take to send one whole request on a stream it opened.
///
/// A request is at most one control frame, so this allows a link of about
/// 35 KiB/s, and a peer that sends part of a frame and stops gives its
/// stream back.
pub const REQUEST_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a reply may wait with no byte taken by the peer before its stream is dropped.
///
/// Only time spent waiting on flow control counts, not the time the
/// service takes, so a peer that asks and then stops reading gives its
/// stream, and a chunk batch its slot, back.
pub const REPLY_STALL_TIMEOUT: Duration = Duration::from_secs(30);

/// The most per-job requests a node runs at once for one peer, over all its sessions, counting work that outlived its caller's budget.
pub const MAX_JOB_WORK: usize = 16;

/// The most chunk batches a node sends one peer at once, over all its sessions; each holds up to one chunk frame while it waits on flow control.
pub const MAX_CHUNK_RUNS: usize = 4;

/// The most request bytes a node holds for one peer at once, over all its
/// sessions: a whole control frame for each per-job request it may run
/// (M2-15).
///
/// A request takes its payload's length of this room once its header is
/// read and before its payload is, and gives it back once it is answered,
/// or, for per-job work that outlives its budget, once the work ends. A
/// request with no room waits for it for at most `REQUEST_READ_TIMEOUT`,
/// its payload unread at the peer past what the transport takes before
/// anyone reads: on TCP the multiplexer gives a stream the peer opens its
/// first 16 KiB of credit and more only as the request is read, and QUIC
/// holds at most the connection's receive window, about 6 MB, of a peer's
/// unread bytes. So a peer's requests cost this node this room, and at
/// most that much more on each of its connections.
pub const MAX_REQUEST_BYTES: usize = MAX_JOB_WORK * MAX_CONTROL_FRAME;

const _: () = assert!(
    MAX_CONTROL_FRAME <= MAX_REQUEST_BYTES && MAX_REQUEST_BYTES <= Semaphore::MAX_PERMITS,
    "every request fits the room"
);

/// Why a call failed.
#[derive(Debug, thiserror::Error)]
pub enum RpcError {
    /// The connection or stream failed.
    #[error(transparent)]
    Transport(#[from] TransportError),
    /// A frame could not be read or written.
    #[error(transparent)]
    Frame(#[from] FrameError),
    /// A message did not decode or encode.
    #[error(transparent)]
    Wire(#[from] WireError),
    /// No answer arrived within the deadline.
    #[error("no answer within {0:?}")]
    Deadline(Duration),
    /// The peer speaks another protocol version.
    #[error("peer speaks protocol {theirs}, this node speaks {ours}")]
    ProtocolVersion {
        /// This node's version.
        ours: u16,
        /// The peer's version.
        theirs: u16,
    },
    /// The peer's `Hello` names a node other than the one the handshake proved.
    #[error("the hello claims {claimed} but the handshake proved {proved}")]
    HelloMismatch {
        /// The id the TLS handshake proved.
        proved: NodeId,
        /// The id the `Hello` claims.
        claimed: NodeId,
    },
    /// The first request of a session was something other than `Hello`.
    #[error("the first request of the session was not a hello")]
    NotAHello,
    /// The response carries another request number than the one sent.
    #[error("response {got} answers another request than {sent}")]
    WrongRequestId {
        /// The number sent.
        sent: RequestId,
        /// The number received.
        got: RequestId,
    },
    /// The peer answered with a body of the wrong kind.
    #[error("expected {expected}, got {got}")]
    UnexpectedResponse {
        /// The kind expected.
        expected: &'static str,
        /// The kind received.
        got: &'static str,
    },
    /// The chunk does not decompress, within `MAX_CHUNK_LEN`, to bytes that hash to its id; it is dropped.
    #[error("chunk {id} did not decompress to bytes that hash to its id")]
    ChunkMismatch {
        /// The id claimed.
        id: ChunkId,
    },
    /// The peer sent a chunk that was not asked for, or sent one twice.
    #[error("chunk {id} was not asked for or already arrived")]
    UnrequestedChunk {
        /// The id sent.
        id: ChunkId,
    },
    /// The peer said it was done while chunks were still missing.
    #[error("the peer stopped with {missing} chunks still missing")]
    Incomplete {
        /// How many asked chunks never arrived.
        missing: usize,
    },
    /// The peer understood the request and could not serve it.
    #[error("the peer could not serve the request: {0}")]
    Fault(Fault),
    /// The peer's epoch verdict does not fit the epoch sent: it names another sender epoch, or a current epoch on the wrong side of it.
    #[error("the peer's epoch verdict says {yours} and {current} for epoch {sent}")]
    BadVerdict {
        /// The epoch this side sent in its token.
        sent: Epoch,
        /// The sender epoch the verdict names.
        yours: Epoch,
        /// The receiver epoch the verdict names.
        current: Epoch,
    },
    /// The peer answered a standalone request with a grant verdict, or a
    /// managed request with an epoch verdict (ADR 0028).
    #[error("the peer answered a {request} request with a {verdict} verdict")]
    WrongFence {
        /// The request's kind: `standalone` or `managed`.
        request: &'static str,
        /// The verdict's kind.
        verdict: &'static str,
    },
    /// The peer's move status names another move than the one asked about.
    #[error("asked about move {asked}, the peer answered for move {got}")]
    WrongMove {
        /// The move asked about.
        asked: MoveId,
        /// The move the answer names.
        got: MoveId,
    },
    /// The peer's answer to an offer names another snapshot to push than the one offered.
    #[error("offered snapshot {offered}, the peer asked for snapshot {got}")]
    WrongSnapshot {
        /// The snapshot the offer named.
        offered: SnapshotId,
        /// The snapshot the answer names.
        got: SnapshotId,
    },
    /// An earlier error ended this chunk stream; ask for `missing` in a new request.
    #[error("the chunk stream already failed; ask for the missing chunks again")]
    Interrupted,
    /// The peer is no longer paired, so the serving side closed the connection.
    #[error("{0} is no longer paired")]
    Unpaired(NodeId),
}

/// A per-job answer from a service, or why it could not serve.
pub type JobFuture<'a, T> = BoxFuture<'a, Result<Fenced<T>, Fault>>;

/// What a node serves to its peers: per-job messages, manifests and chunks.
///
/// Every per-job method answers a message from `peer` sent under the
/// fencing `token`, and runs the ADR 0003 epoch check before it acts on the
/// rest, except `pull`, `move_status` and `known_writer`: all are reads,
/// the asker of a pull is catching up, the source asking for a move's
/// decision is one epoch behind once the target imported, and a node about
/// to pull the job asks its owner for the known writer from any epoch. A per-job message can write ledger records, so its future always
/// runs to its end, even after the caller's budget ran out and the caller
/// was told `Fault::Deadline`. The caller then treats the outcome as
/// unknown and asks again, with `MoveStatus` for a move.
pub trait Service: Send + Sync {
    /// Answers `Pull`: the records after `after`, or from the first record when it is `None`, one page at a time.
    fn pull(
        &self,
        peer: NodeId,
        token: FencingToken,
        after: Option<RecordHash>,
    ) -> JobFuture<'_, Pulled>;
    /// Answers `Append`: links `records` to this node's ledger, or says where its head is.
    fn append(
        &self,
        peer: NodeId,
        token: FencingToken,
        records: RecordPage,
    ) -> JobFuture<'_, Appended>;
    /// Answers `MoveRequest`: starts a move of the job toward `peer`, or says why not.
    fn move_request(&self, peer: NodeId, token: FencingToken) -> JobFuture<'_, MoveRequested>;
    /// Answers `MoveOffer`: `offer` names the job the token names.
    fn offer(&self, peer: NodeId, token: FencingToken, offer: MoveOffer) -> JobFuture<'_, Offered>;
    /// Answers `MoveStatus`: this node's decision on `move_id`, if it made one.
    fn move_status(
        &self,
        peer: NodeId,
        token: FencingToken,
        move_id: MoveId,
    ) -> JobFuture<'_, MoveState>;
    /// Answers `MoveAbort`: decides against `move_id` unless already decided, and returns the decision record.
    fn move_abort(
        &self,
        peer: NodeId,
        token: FencingToken,
        move_id: MoveId,
    ) -> JobFuture<'_, RecordBytes>;
    /// Answers `KnownWriter`: the newest version of the job's harness known to have written its session, when this node owns the job.
    fn known_writer(&self, peer: NodeId, token: FencingToken) -> JobFuture<'_, KnownWriter>;
    /// Returns the length and chunk list of `snapshot`'s manifest for `peer`.
    fn manifest(
        &self,
        peer: NodeId,
        snapshot: SnapshotId,
    ) -> BoxFuture<'_, Result<ManifestChunks, Fault>>;
    /// Returns one chunk for `peer` as the store keeps it: one zstd frame of its bytes (ADR 0004).
    ///
    /// It goes out as is; the receiver decompresses and checks it.
    /// `Fault::UnknownChunk` says this node does not hold it; a chunk it
    /// holds and could not read is `Fault::Internal`, so the peer never
    /// mistakes a failed read for a missing chunk.
    fn chunk(&self, peer: NodeId, id: ChunkId) -> BoxFuture<'_, Result<Vec<u8>, Fault>>;
    /// Returns what this node measured about itself, for `peer`'s `fabric doctor` (ADR 0008).
    fn facts(&self, peer: NodeId) -> BoxFuture<'_, Result<Facts, Fault>>;
    /// Returns what this node measured about itself for `peer`'s preflight
    /// of a move or pull of a job under `harness` (issue #16): the facts of
    /// `tools`, the ones the job reads, and for an ACP job also where this
    /// node finds the agent and the `state_dir` it gives it.
    ///
    /// The default answers `facts` alone. A service that keeps it answers
    /// without the ACP facts, and the asking node then refuses the push,
    /// since a missing fact never reads as a present one.
    fn facts_for(
        &self,
        peer: NodeId,
        harness: HarnessKind,
        tools: Tools,
    ) -> BoxFuture<'_, Result<Facts, Fault>> {
        let _ = (harness, tools);
        self.facts(peer)
    }
    /// Answers a per-job message for a managed job under `token` (ADR
    /// 0028): the authority runs the fence first and answers
    /// `GrantRefused` when the grant is not the job's live one. The
    /// default serves no managed job.
    fn managed_job(
        &self,
        peer: NodeId,
        token: GrantToken,
        body: JobRequest,
    ) -> BoxFuture<'_, Result<JobResponse, Fault>> {
        let _ = (peer, token, body);
        Box::pin(async {
            Err(Fault::BadRequest(FaultText::truncated(
                "this node serves no managed job",
            )))
        })
    }
    /// Answers `Advertise`: what this node offers for the placement of a
    /// job (ADR 0026), measured now. The default refuses: a node that
    /// does not advertise is no candidate, and the asking node records
    /// the fault as that node's exclusion.
    fn advertise(&self, peer: NodeId, ask: Advertise) -> BoxFuture<'_, Result<AdvertWire, Fault>> {
        let _ = (peer, ask);
        Box::pin(async {
            Err(Fault::BadRequest(FaultText::truncated(
                "this node does not advertise for placements",
            )))
        })
    }
    /// Answers `Facade`: one facade message for this node's authority
    /// (ADR 0027), answered with the authority's bytes unchanged. The
    /// default refuses; the asking node answers its client `unavailable`.
    fn facade(
        &self,
        peer: NodeId,
        message: FacadeMessage,
    ) -> BoxFuture<'_, Result<FacadeAnswer, Fault>> {
        let _ = (peer, message);
        Box::pin(async {
            Err(Fault::BadRequest(FaultText::truncated(
                "this node serves no facade",
            )))
        })
    }
    /// Answers `Launch`: the authority asks this node to run an attempt
    /// it granted it (docs/managed-jobs.md, "Launch path"). The answer
    /// says whether the node took the grant, never what came of it. The
    /// default refuses: a node that runs no attempts is asked none.
    fn launch(
        &self,
        peer: NodeId,
        request: LaunchRequest,
    ) -> BoxFuture<'_, Result<LaunchAnswer, Fault>> {
        let _ = (peer, request);
        Box::pin(async {
            Err(Fault::BadRequest(FaultText::truncated(
                "this node runs no attempts",
            )))
        })
    }
    /// Answers `Instruct`: spawn, cut or stop an attempt this node runs.
    /// The default refuses.
    fn instruct(
        &self,
        peer: NodeId,
        token: GrantToken,
        instruction: Instruction,
    ) -> BoxFuture<'_, Result<InstructAnswer, Fault>> {
        let _ = (peer, token, instruction);
        Box::pin(async {
            Err(Fault::BadRequest(FaultText::truncated(
                "this node runs no attempts",
            )))
        })
    }
    /// Answers `Report`: one observation from the node that runs an
    /// attempt, for this node's authority. The default refuses.
    fn report(&self, peer: NodeId, report: Report) -> BoxFuture<'_, Result<ReportAnswer, Fault>> {
        let _ = (peer, report);
        Box::pin(async {
            Err(Fault::BadRequest(FaultText::truncated(
                "this node takes no reports",
            )))
        })
    }
    /// Answers `Heartbeat` from `peer`: the fence's verdict on each grant
    /// it names (ADR 0028). The default refuses.
    fn heartbeat(
        &self,
        peer: NodeId,
        beat: Heartbeat,
    ) -> BoxFuture<'_, Result<HeartbeatAnswer, Fault>> {
        let _ = (peer, beat);
        Box::pin(async {
            Err(Fault::BadRequest(FaultText::truncated(
                "this node takes no heartbeats",
            )))
        })
    }
}

/// What `RequestBody::Advertise` asks, as one value a service takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Advertise {
    /// The job.
    pub job: JobId,
    /// The harness the job's primary task runs under.
    pub harness: HarnessKind,
    /// The job's root on the asking node.
    pub root: fabric_core::path::AbsPath,
    /// The snapshot the job would start from or continue.
    pub snapshot: Option<SnapshotId>,
    /// The secrets the job's policy names.
    pub secrets: Vec<SecretNameText>,
}

/// An authenticated connection after the `Hello` exchange.
pub struct Session {
    connection: Arc<dyn Connection>,
    remote: Hello,
    clock_skew_ms: i64,
    next_id: AtomicU64,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session")
            .field("peer", &self.remote.node)
            .field("kind", &self.connection.kind())
            .finish_non_exhaustive()
    }
}

fn budget(deadline: Duration) -> u32 {
    u32::try_from(deadline.as_millis()).unwrap_or(u32::MAX)
}

fn unexpected(expected: &'static str, got: &ResponseBody) -> RpcError {
    RpcError::UnexpectedResponse {
        expected,
        got: kind_of(got),
    }
}

/// Refuses an epoch verdict that contradicts the epoch sent: it must name
/// that epoch as the sender's, a stale one a newer current epoch, and an
/// ahead-of-us one an older current epoch.
fn check_verdict<T>(sent: Epoch, fenced: &Fenced<T>) -> Result<(), RpcError> {
    let (yours, current, fits) = match *fenced {
        Fenced::Answer(_) => return Ok(()),
        Fenced::StaleEpoch { yours, current } => (yours, current, current > sent),
        Fenced::AheadOfUs { yours, current } => (yours, current, current < sent),
        Fenced::GrantRefused { .. } => {
            return Err(RpcError::WrongFence {
                request: "standalone",
                verdict: "grant",
            });
        }
    };
    if yours == sent && fits {
        Ok(())
    } else {
        Err(RpcError::BadVerdict {
            sent,
            yours,
            current,
        })
    }
}

/// Accepts a move status only if an undecided answer names the move asked about.
fn check_move(asked: MoveId, fenced: &Fenced<MoveState>) -> Result<(), RpcError> {
    match *fenced {
        Fenced::Answer(MoveState::Undecided { move_id }) if move_id != asked => {
            Err(RpcError::WrongMove {
                asked,
                got: move_id,
            })
        }
        _ => Ok(()),
    }
}

/// Accepts an offer's answer only if an incomplete-snapshot answer names the snapshot offered.
fn check_offered(offered: SnapshotId, fenced: &Fenced<Offered>) -> Result<(), RpcError> {
    match *fenced {
        Fenced::Answer(Offered::SnapshotIncomplete { snapshot }) if snapshot != offered => {
            Err(RpcError::WrongSnapshot {
                offered,
                got: snapshot,
            })
        }
        _ => Ok(()),
    }
}

fn check_id(sent: RequestId, got: RequestId) -> Result<(), RpcError> {
    if sent == got {
        Ok(())
    } else {
        Err(RpcError::WrongRequestId { sent, got })
    }
}

fn kind_of(body: &ResponseBody) -> &'static str {
    match body {
        ResponseBody::Hello(_) => "hello",
        ResponseBody::Pong => "pong",
        ResponseBody::Job(_) => "job",
        ResponseBody::ManifestChunks(_) => "manifest chunks",
        ResponseBody::Chunk { .. } => "chunk",
        ResponseBody::ChunksDone => "chunks done",
        ResponseBody::Fault(_) => "fault",
        ResponseBody::Facts(_) => "facts",
        ResponseBody::Advert(_) => "advert",
        ResponseBody::Facade(_) => "facade",
        ResponseBody::Launch(_) => "launch",
        ResponseBody::Instruct(_) => "instruct",
        ResponseBody::Report(_) => "report",
        ResponseBody::Heartbeat(_) => "heartbeat",
    }
}

// Request IDs correlate the wire reply with its call within a session.
// The grant identity also correlates the runner's admission on another host.
#[derive(Clone, Copy)]
struct LaunchRpcTrace {
    peer: NodeId,
    request_id: RequestId,
    token: GrantToken,
}

impl LaunchRpcTrace {
    fn for_request(peer: NodeId, request: &Request) -> Option<Self> {
        let RequestBody::Launch(launch) = &request.body else {
            return None;
        };
        tracing::enabled!(target: "fabric_recovery_perf", tracing::Level::DEBUG).then_some(Self {
            peer,
            request_id: request.id,
            token: launch.token,
        })
    }

    fn phase(self, side: &'static str, phase: &'static str, elapsed: Duration) {
        tracing::debug!(
            target: "fabric_recovery_perf",
            peer = %self.peer,
            job = %self.token.job,
            attempt = %self.token.attempt,
            generation = self.token.generation.get(),
            request_id = self.request_id.0,
            side,
            phase,
            elapsed_us = elapsed.as_micros(),
            "managed launch RPC phase"
        );
    }
}

async fn send_request(
    connection: &dyn Connection,
    request: &Request,
) -> Result<Box<dyn AsyncRead + Send + Unpin>, RpcError> {
    let trace = LaunchRpcTrace::for_request(connection.peer(), request);
    let open_started = trace.map(|_| std::time::Instant::now());
    let (mut send, recv) = connection.open().await?.split();
    if let Some((trace, started)) = trace.zip(open_started) {
        trace.phase("caller", "open_stream", started.elapsed());
    }
    let write_started = trace.map(|_| std::time::Instant::now());
    write_frame(&mut send, &encode(request)?, MAX_CONTROL_FRAME).await?;
    send.shutdown().await.map_err(FrameError::Io)?;
    if let Some((trace, started)) = trace.zip(write_started) {
        trace.phase("caller", "request_write", started.elapsed());
    }
    Ok(recv)
}

async fn read_response(
    recv: &mut (dyn AsyncRead + Send + Unpin),
    id: RequestId,
    max: usize,
) -> Result<ResponseBody, RpcError> {
    read_response_inner(recv, id, max, None).await
}

async fn read_response_inner(
    recv: &mut (dyn AsyncRead + Send + Unpin),
    id: RequestId,
    max: usize,
    mut timing: Option<&mut ChunkReceiveTiming>,
) -> Result<ResponseBody, RpcError> {
    let start = timing.as_ref().map(|_| Instant::now());
    let frame = read_frame(recv, max).await;
    if let Some((timing, start)) = timing.as_deref_mut().zip(start) {
        timing.wire_wait += start.elapsed();
    }
    let bytes = frame?;
    let start = timing.as_ref().map(|_| Instant::now());
    let decoded = decode(&bytes);
    if let Some((timing, start)) = timing.zip(start) {
        timing.wire_decode += start.elapsed();
    }
    let response: Response = decoded?;
    check_id(id, response.id)?;
    Ok(response.body)
}

/// This node's `Hello` for this protocol version, with the clock read now.
fn hello(local: NodeId, fabric_version: VersionText) -> Hello {
    Hello {
        node: local,
        protocol_version: PROTOCOL_VERSION,
        fabric_version,
        clock_ms: wall_clock_ms(),
    }
}

impl Session {
    /// Runs the dialer's half of the handshake: sends this node's `Hello`, expects the peer's.
    ///
    /// `local` is this node's id; the hello's clock is read as it is sent.
    pub async fn connect(
        connection: Arc<dyn Connection>,
        local: NodeId,
        fabric_version: VersionText,
        deadline: Duration,
    ) -> Result<Session, RpcError> {
        let local = hello(local, fabric_version);
        let request = Request {
            id: RequestId(0),
            budget_ms: budget(deadline),
            body: RequestBody::Hello(local),
        };
        let exchange = async {
            let mut recv = send_request(connection.as_ref(), &request).await?;
            match read_response(recv.as_mut(), RequestId(0), MAX_CONTROL_FRAME).await? {
                ResponseBody::Hello(remote) => Ok((remote, wall_clock_ms())),
                ResponseBody::Fault(fault) => Err(RpcError::Fault(fault)),
                other => Err(unexpected("hello", &other)),
            }
        };
        let (remote, received_ms) = timeout(deadline, exchange)
            .await
            .map_err(|_| RpcError::Deadline(deadline))??;
        Self::finish(connection, remote, received_ms)
    }

    /// Runs the acceptor's half of the handshake: expects the peer's `Hello` first, answers with this node's.
    ///
    /// `local` is this node's id; the hello's clock is read as it is sent.
    pub async fn accept(
        connection: Arc<dyn Connection>,
        local: NodeId,
        fabric_version: VersionText,
        deadline: Duration,
    ) -> Result<Session, RpcError> {
        let exchange = async {
            let (mut send, mut recv) = connection.next().await?.split();
            let bytes = read_frame(&mut recv, MAX_CONTROL_FRAME).await?;
            let request: Request = decode(&bytes)?;
            let local = hello(local, fabric_version);
            let received_ms = local.clock_ms;
            let (body, remote) = match request.body {
                RequestBody::Hello(remote) => (ResponseBody::Hello(local), Some(remote)),
                _ => (
                    ResponseBody::Fault(Fault::BadRequest(FaultText::truncated(
                        "the first request must be a hello",
                    ))),
                    None,
                ),
            };
            reply(send.as_mut(), request.id, body, MAX_CONTROL_FRAME).await?;
            send.shutdown().await.map_err(FrameError::Io)?;
            let remote = remote.ok_or(RpcError::NotAHello)?;
            Ok::<_, RpcError>((remote, received_ms))
        };
        let (remote, received_ms) = timeout(deadline, exchange)
            .await
            .map_err(|_| RpcError::Deadline(deadline))??;
        Self::finish(connection, remote, received_ms)
    }

    /// Checks the peer's `Hello` against the handshake; the skew is its clock against ours when it arrived.
    fn finish(
        connection: Arc<dyn Connection>,
        remote: Hello,
        received_ms: u64,
    ) -> Result<Session, RpcError> {
        let proved = connection.peer();
        if remote.node != proved {
            connection.close();
            return Err(RpcError::HelloMismatch {
                proved,
                claimed: remote.node,
            });
        }
        if remote.protocol_version != PROTOCOL_VERSION {
            connection.close();
            return Err(RpcError::ProtocolVersion {
                ours: PROTOCOL_VERSION,
                theirs: remote.protocol_version,
            });
        }
        let theirs = i64::try_from(remote.clock_ms).unwrap_or(i64::MAX);
        let ours = i64::try_from(received_ms).unwrap_or(i64::MAX);
        let session = Session {
            connection,
            remote,
            clock_skew_ms: theirs.saturating_sub(ours),
            next_id: AtomicU64::new(1),
        };
        if session.clock_skew_ms.unsigned_abs() > CLOCK_SKEW_WARN_MS {
            tracing::warn!(peer = %session.peer(), skew_ms = session.clock_skew_ms, "peer clock differs");
        }
        tracing::info!(peer = %session.peer(), kind = %session.kind(), "session open");
        Ok(session)
    }

    /// The peer's node id, proved by the handshake and confirmed by its `Hello`.
    #[must_use]
    pub fn peer(&self) -> NodeId {
        self.remote.node
    }

    /// The peer's `Hello`.
    #[must_use]
    pub fn remote(&self) -> &Hello {
        &self.remote
    }

    /// The wire under the session.
    #[must_use]
    pub fn kind(&self) -> TransportKind {
        self.connection.kind()
    }

    /// The peer's address as last seen.
    #[must_use]
    pub fn remote_addr(&self) -> std::net::SocketAddr {
        self.connection.remote_addr()
    }

    /// The peer's clock when it sent its `Hello` minus this node's clock when it arrived, in milliseconds.
    #[must_use]
    pub fn clock_skew_ms(&self) -> i64 {
        self.clock_skew_ms
    }

    /// Closes the connection under the session.
    ///
    /// Answers in flight are lost; the caller closes, the server lets
    /// `serve` end with the connection instead.
    pub fn close(&self) {
        self.connection.close();
    }

    fn next_request_id(&self) -> RequestId {
        RequestId(self.next_id.fetch_add(1, Ordering::Relaxed))
    }

    /// Sends one request and waits at most `deadline` for its answer.
    ///
    /// The peer stops work when the budget it was given runs out and says
    /// so with `Fault::Deadline`. That is the same outcome as this side's
    /// timer firing first, so both are `RpcError::Deadline`.
    async fn call(&self, body: RequestBody, deadline: Duration) -> Result<ResponseBody, RpcError> {
        self.call_bounded(body, deadline, MAX_CONTROL_FRAME).await
    }

    /// `call`, reading the answer under `answer_max` bytes: the control
    /// frame for every message but a facade answer (`MAX_FACADE_FRAME`).
    async fn call_bounded(
        &self,
        body: RequestBody,
        deadline: Duration,
        answer_max: usize,
    ) -> Result<ResponseBody, RpcError> {
        let id = self.next_request_id();
        let request = Request {
            id,
            budget_ms: budget(deadline),
            body,
        };
        let exchange = async {
            let mut recv = send_request(self.connection.as_ref(), &request).await?;
            let trace = LaunchRpcTrace::for_request(self.peer(), &request);
            let started = trace.map(|_| std::time::Instant::now());
            let answer = read_response(recv.as_mut(), id, answer_max).await;
            if let Some((trace, started)) = trace.zip(started) {
                trace.phase("caller", "wait_for_reply", started.elapsed());
            }
            match answer? {
                ResponseBody::Fault(Fault::Deadline) => Err(RpcError::Deadline(deadline)),
                ResponseBody::Fault(fault) => Err(RpcError::Fault(fault)),
                body => Ok(body),
            }
        };
        timeout(deadline, exchange)
            .await
            .map_err(|_| RpcError::Deadline(deadline))?
    }

    /// Sends `Ping` and waits at most `deadline` for `Pong`.
    pub async fn ping(&self, deadline: Duration) -> Result<(), RpcError> {
        match self.call(RequestBody::Ping, deadline).await? {
            ResponseBody::Pong => Ok(()),
            other => Err(unexpected("pong", &other)),
        }
    }

    /// Sends one per-job message and reads the answer as the kind the request takes.
    async fn job<T: JobAnswer>(
        &self,
        token: FencingToken,
        request: JobRequest,
        deadline: Duration,
    ) -> Result<Fenced<T>, RpcError> {
        let body = RequestBody::Job {
            token,
            body: request,
        };
        match self.call(body, deadline).await? {
            ResponseBody::Job(response) => {
                let fenced = Fenced::from_response(response).map_err(|other| {
                    RpcError::UnexpectedResponse {
                        expected: T::KIND,
                        got: other.kind(),
                    }
                })?;
                check_verdict(token.epoch, &fenced)?;
                Ok(fenced)
            }
            other => Err(unexpected(T::KIND, &other)),
        }
    }

    /// Asks what the peer measured about itself, waiting at most `deadline`.
    pub async fn facts(&self, deadline: Duration) -> Result<Facts, RpcError> {
        self.ask_facts(RequestBody::Facts, deadline).await
    }

    /// Asks the peer for the facts of `tools` for a job under `harness`,
    /// waiting at most `deadline` (`FactsFor`).
    pub async fn facts_for(
        &self,
        harness: &HarnessKind,
        tools: Tools,
        deadline: Duration,
    ) -> Result<Facts, RpcError> {
        let body = RequestBody::FactsFor {
            harness: harness.clone(),
            tools,
        };
        self.ask_facts(body, deadline).await
    }

    async fn ask_facts(&self, body: RequestBody, deadline: Duration) -> Result<Facts, RpcError> {
        match self.call(body, deadline).await? {
            ResponseBody::Facts(facts) => Ok(facts),
            other => Err(unexpected("facts", &other)),
        }
    }

    /// Asks the peer for its advert for a job's placement (ADR 0026),
    /// waiting at most `deadline`; the placement's probe bound.
    pub async fn advertise(
        &self,
        ask: Advertise,
        deadline: Duration,
    ) -> Result<AdvertWire, RpcError> {
        let body = RequestBody::Advertise {
            job: ask.job,
            harness: ask.harness,
            root: ask.root,
            snapshot: ask.snapshot,
            secrets: BoundedList::new(ask.secrets)?,
        };
        match self.call(body, deadline).await? {
            ResponseBody::Advert(advert) => Ok(*advert),
            other => Err(unexpected("advert", &other)),
        }
    }

    /// Sends one facade message to the peer's authority (ADR 0027) and
    /// returns its answer unchanged, waiting at most `deadline`. The
    /// answer is read under the facade's own bound.
    pub async fn facade(
        &self,
        message: FacadeMessage,
        deadline: Duration,
    ) -> Result<FacadeAnswer, RpcError> {
        match self
            .call_bounded(RequestBody::Facade(message), deadline, MAX_FACADE_FRAME)
            .await?
        {
            ResponseBody::Facade(answer) => Ok(answer),
            other => Err(unexpected("facade", &other)),
        }
    }

    /// Asks the peer to run the attempt `request` grants it, waiting at
    /// most `deadline` for its answer; the answer says whether it took
    /// the grant (`Started` comes later, by report).
    pub async fn launch(
        &self,
        request: LaunchRequest,
        deadline: Duration,
    ) -> Result<LaunchAnswer, RpcError> {
        let body = RequestBody::Launch(Box::new(request));
        body.check_bounds()?;
        match self.call(body, deadline).await? {
            ResponseBody::Launch(answer) => Ok(answer),
            other => Err(unexpected("launch", &other)),
        }
    }

    /// Sends one instruction for the attempt `token` names to the peer
    /// that runs it, waiting at most `deadline` for its answer.
    pub async fn instruct(
        &self,
        token: GrantToken,
        instruction: Instruction,
        deadline: Duration,
    ) -> Result<InstructAnswer, RpcError> {
        let body = RequestBody::Instruct { token, instruction };
        match self.call(body, deadline).await? {
            ResponseBody::Instruct(answer) => Ok(answer),
            other => Err(unexpected("instruct", &other)),
        }
    }

    /// Reports one observation to the peer's authority, waiting at most
    /// `deadline` for its answer.
    pub async fn report(
        &self,
        report: Report,
        deadline: Duration,
    ) -> Result<ReportAnswer, RpcError> {
        match self
            .call(RequestBody::Report(Box::new(report)), deadline)
            .await?
        {
            ResponseBody::Report(answer) => Ok(answer),
            other => Err(unexpected("report", &other)),
        }
    }

    /// Names every grant this node runs to the peer's authority, waiting
    /// at most `deadline` for the fence's verdict on each (ADR 0028).
    pub async fn heartbeat(
        &self,
        beat: Heartbeat,
        deadline: Duration,
    ) -> Result<HeartbeatAnswer, RpcError> {
        let body = RequestBody::Heartbeat(beat);
        body.check_bounds()?;
        match self.call(body, deadline).await? {
            ResponseBody::Heartbeat(answer) => Ok(answer),
            other => Err(unexpected("heartbeat", &other)),
        }
    }

    /// Asks for the records after `after`, or from the first record when it is `None`, under `token`, waiting at most `deadline`.
    pub async fn pull(
        &self,
        token: FencingToken,
        after: Option<RecordHash>,
        deadline: Duration,
    ) -> Result<Fenced<Pulled>, RpcError> {
        self.job(token, JobRequest::Pull { after }, deadline).await
    }

    /// Replicates one page of records under `token`, waiting at most `deadline`.
    pub async fn append(
        &self,
        token: FencingToken,
        records: RecordPage,
        deadline: Duration,
    ) -> Result<Fenced<Appended>, RpcError> {
        self.job(token, JobRequest::Append { records }, deadline)
            .await
    }

    /// Appends one page of records to a managed job's ledger under the
    /// grant `token` (ADR 0028), waiting at most `deadline`. The answer is
    /// `GrantRefused` when the authority's fence refused the grant; an
    /// epoch verdict is never a valid answer here.
    pub async fn managed_append(
        &self,
        token: GrantToken,
        records: RecordPage,
        deadline: Duration,
    ) -> Result<Fenced<Appended>, RpcError> {
        let body = RequestBody::ManagedJob {
            token,
            body: JobRequest::Append { records },
        };
        match self.call(body, deadline).await? {
            ResponseBody::Job(response) => {
                let fenced: Fenced<Appended> =
                    Fenced::from_response(response).map_err(|other| {
                        RpcError::UnexpectedResponse {
                            expected: Appended::KIND,
                            got: other.kind(),
                        }
                    })?;
                if let Fenced::StaleEpoch { .. } | Fenced::AheadOfUs { .. } = fenced {
                    return Err(RpcError::WrongFence {
                        request: "managed",
                        verdict: "epoch",
                    });
                }
                Ok(fenced)
            }
            other => Err(unexpected(Appended::KIND, &other)),
        }
    }

    /// Asks the owner to start a move toward this node under `token`, waiting at most `deadline`.
    pub async fn move_request(
        &self,
        token: FencingToken,
        deadline: Duration,
    ) -> Result<Fenced<MoveRequested>, RpcError> {
        self.job(token, JobRequest::MoveRequest, deadline).await
    }

    /// Sends the owner's `offer` at `epoch`, waiting at most `deadline`.
    ///
    /// The token is built from the offer's job, so the two cannot name different jobs.
    pub async fn offer(
        &self,
        epoch: Epoch,
        offer: MoveOffer,
        deadline: Duration,
    ) -> Result<Fenced<Offered>, RpcError> {
        let token = FencingToken {
            job_id: offer.job_id,
            epoch,
        };
        let offered = offer.snapshot;
        let answer = self
            .job(token, JobRequest::MoveOffer(offer.into()), deadline)
            .await?;
        check_offered(offered, &answer)?;
        Ok(answer)
    }

    /// Asks the target for its decision on `move_id` again under `token`, waiting at most `deadline`.
    pub async fn move_status(
        &self,
        token: FencingToken,
        move_id: MoveId,
        deadline: Duration,
    ) -> Result<Fenced<MoveState>, RpcError> {
        let state = self
            .job(token, JobRequest::MoveStatus { move_id }, deadline)
            .await?;
        check_move(move_id, &state)?;
        Ok(state)
    }

    /// Asks the target to decide against `move_id` under `token`, waiting at most `deadline`; returns its decision record.
    pub async fn move_abort(
        &self,
        token: FencingToken,
        move_id: MoveId,
        deadline: Duration,
    ) -> Result<Fenced<RecordBytes>, RpcError> {
        self.job(token, JobRequest::MoveAbort { move_id }, deadline)
            .await
    }

    /// Asks the owner for the newest version of the job's harness known to have written its session under `token`, waiting at most `deadline`.
    pub async fn known_writer(
        &self,
        token: FencingToken,
        deadline: Duration,
    ) -> Result<Fenced<KnownWriter>, RpcError> {
        self.job(token, JobRequest::KnownWriter, deadline).await
    }

    /// Asks for the length and chunk list of `snapshot`'s manifest, waiting at most `deadline`.
    pub async fn want_snapshot(
        &self,
        snapshot: SnapshotId,
        deadline: Duration,
    ) -> Result<ManifestChunks, RpcError> {
        match self
            .call(RequestBody::WantSnapshot { snapshot }, deadline)
            .await?
        {
            ResponseBody::ManifestChunks(manifest) => Ok(manifest),
            other => Err(unexpected("manifest chunks", &other)),
        }
    }

    /// Asks for a batch of chunks; each one arrives through the returned stream, verified.
    ///
    /// `idle` bounds the time without any byte arriving, not the time for a
    /// chunk or the batch, so a slow link that keeps moving is never cut. On
    /// any error the caller keeps what arrived, asks `ChunkStream::missing`
    /// what did not, and sends a new batch, on this session or a new one.
    pub async fn want_chunks(
        &self,
        batch: ChunkBatch,
        idle: Duration,
    ) -> Result<ChunkStream, RpcError> {
        let id = self.next_request_id();
        let wanted: BTreeSet<ChunkId> = batch.ids().iter().copied().collect();
        let request = Request {
            id,
            budget_ms: budget(idle),
            body: RequestBody::WantChunks(batch),
        };
        let recv = timeout(idle, send_request(self.connection.as_ref(), &request))
            .await
            .map_err(|_| RpcError::Deadline(idle))??;
        Ok(ChunkStream::new(recv, id, wanted, idle))
    }

    /// Answers the peer's requests with `service` while `trust` pairs the peer, and returns why it stopped.
    ///
    /// A connection either side closed comes back as
    /// `RpcError::Transport(TransportError::Closed(_))`. A peer that `trust`
    /// no longer pairs, seen before a request or at a recheck every
    /// `TRUST_RECHECK`, has its connection closed and comes back as
    /// `RpcError::Unpaired`; requests in flight then fail with it.
    ///
    /// `limits` is the node's one `ServeLimits`: every session with the
    /// same peer counts against the same caps, so work a closed session
    /// left running still counts against the next.
    pub async fn serve(
        &self,
        service: Arc<dyn Service>,
        trust: Arc<dyn Trust>,
        limits: &ServeLimits,
    ) -> RpcError {
        let peer = self.peer();
        let limits = limits.of(peer);
        let requests = async {
            loop {
                let stream = match self.connection.next().await {
                    Ok(stream) => stream,
                    Err(err) => return err.into(),
                };
                if !trust.is_paired(peer) {
                    return RpcError::Unpaired(peer);
                }
                let service = service.clone();
                let limits = limits.clone();
                tokio::spawn(async move {
                    if let Err(err) = handle(peer, stream, service, &limits).await {
                        tracing::debug!(%peer, error = %err, "request ended early");
                    }
                });
            }
        };
        let recheck = async {
            loop {
                tokio::time::sleep(TRUST_RECHECK).await;
                refresh(&trust).await;
                if !trust.is_paired(peer) {
                    return RpcError::Unpaired(peer);
                }
            }
        };
        let ended = tokio::select! {
            ended = requests => ended,
            ended = recheck => ended,
        };
        if let RpcError::Unpaired(_) = ended {
            tracing::info!(%peer, "peer unpaired; closing its connection");
            self.connection.close();
        }
        ended
    }
}

/// One chunk that arrived and was checked: its zstd encoding is at most
/// `MAX_STORED_CHUNK` bytes and decompresses to at most `MAX_CHUNK_LEN`
/// bytes, and those bytes hash to its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedChunk {
    id: ChunkId,
    stored: Vec<u8>,
    bytes: Vec<u8>,
}

impl VerifiedChunk {
    /// Decompresses `stored` within the chunk bound and keeps it only if the bytes hash to `id`.
    ///
    /// The size the frame declares is checked before anything is
    /// decompressed, and a frame that declares none is decompressed into at
    /// most `MAX_CHUNK_LEN`, so a small frame cannot make this node
    /// allocate more than one chunk.
    fn check(
        id: ChunkId,
        stored: Vec<u8>,
        mut timing: Option<&mut ChunkReceiveTiming>,
    ) -> Option<Self> {
        // The bulk frame leaves room for the envelope, so a stored chunk
        // could be a little longer than any the store writes; it is not
        // kept, so the store never holds one past its own bound.
        if stored.len() > MAX_STORED_CHUNK {
            return None;
        }
        let capacity = match zstd::zstd_safe::get_frame_content_size(&stored) {
            Ok(Some(declared)) => usize::try_from(declared)
                .ok()
                .filter(|n| *n <= MAX_CHUNK_LEN)?,
            Ok(None) => MAX_CHUNK_LEN,
            Err(_) => return None,
        };
        let start = timing.as_ref().map(|_| Instant::now());
        let decompressed = zstd::bulk::decompress(&stored, capacity);
        if let Some((timing, start)) = timing.as_deref_mut().zip(start) {
            timing.zstd_decode += start.elapsed();
        }
        let bytes = decompressed.ok()?;
        crate::tap::record(&bytes);
        let start = timing.as_ref().map(|_| Instant::now());
        let computed = ChunkId::of(&bytes);
        if let Some((timing, start)) = timing.zip(start) {
            timing.digest += start.elapsed();
        }
        (computed == id).then_some(Self { id, stored, bytes })
    }

    /// The chunk's id: blake3 of its bytes.
    #[must_use]
    pub fn id(&self) -> ChunkId {
        self.id
    }

    /// The chunk's bytes.
    #[must_use]
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// Returns the id and the zstd frame, which a store keeps as is.
    #[must_use]
    pub fn into_stored(self) -> (ChunkId, Vec<u8>) {
        (self.id, self.stored)
    }

    /// Returns the id and the decompressed bytes.
    #[must_use]
    pub fn into_bytes(self) -> (ChunkId, Vec<u8>) {
        (self.id, self.bytes)
    }
}

/// Where a chunk stream is: reading, done, or ended by an error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    Open,
    Done,
    Broken,
}

/// Optional totals for the receive and verification steps of bulk chunks.
#[derive(Debug, Default)]
pub struct ChunkReceiveTiming {
    /// Time in frame reads, including framing, peer work and local wakeups.
    pub wire_wait: Duration,
    /// Time spent decoding the response envelope.
    pub wire_decode: Duration,
    /// Time spent decompressing stored chunk bytes.
    pub zstd_decode: Duration,
    /// Time spent hashing decompressed bytes to verify their chunk ID.
    pub digest: Duration,
}

/// The chunks of one `WantChunks` request as they arrive.
///
/// The first error ends the stream: it may have stopped inside a frame, so
/// every later `next` returns `Interrupted` instead of reading payload
/// bytes as a frame header.
pub struct ChunkStream {
    recv: IdleReader<Box<dyn AsyncRead + Send + Unpin>>,
    id: RequestId,
    wanted: BTreeSet<ChunkId>,
    idle: Duration,
    progress: Progress,
}

impl std::fmt::Debug for ChunkStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChunkStream")
            .field("request", &self.id)
            .field("missing", &self.wanted.len())
            .field("progress", &self.progress)
            .finish_non_exhaustive()
    }
}

impl ChunkStream {
    fn new(
        recv: Box<dyn AsyncRead + Send + Unpin>,
        id: RequestId,
        wanted: BTreeSet<ChunkId>,
        idle: Duration,
    ) -> Self {
        Self {
            recv: IdleReader::new(recv, idle),
            id,
            wanted,
            idle,
            progress: Progress::Open,
        }
    }

    /// Returns the next chunk, verified, or `None` once the peer sent every asked chunk.
    ///
    /// Cancelling the call ends the stream, as an error does: it may have
    /// stopped inside a frame, so the next call returns `Interrupted`.
    pub async fn next(&mut self) -> Result<Option<VerifiedChunk>, RpcError> {
        self.next_inner(None).await
    }

    /// Like `next`, with elapsed times added to the supplied totals.
    pub async fn next_timed(
        &mut self,
        timing: &mut ChunkReceiveTiming,
    ) -> Result<Option<VerifiedChunk>, RpcError> {
        self.next_inner(Some(timing)).await
    }

    async fn next_inner(
        &mut self,
        timing: Option<&mut ChunkReceiveTiming>,
    ) -> Result<Option<VerifiedChunk>, RpcError> {
        match self.progress {
            Progress::Open => {}
            Progress::Done => return Ok(None),
            Progress::Broken => return Err(RpcError::Interrupted),
        }
        // Broken until a whole frame is read, so a cancelled call leaves it broken.
        self.progress = Progress::Broken;
        let next = self.read_one(timing).await;
        self.progress = match &next {
            Ok(Some(_)) => Progress::Open,
            Ok(None) => Progress::Done,
            Err(_) => Progress::Broken,
        };
        next
    }

    async fn read_one(
        &mut self,
        mut timing: Option<&mut ChunkReceiveTiming>,
    ) -> Result<Option<VerifiedChunk>, RpcError> {
        let body = match read_response_inner(
            &mut self.recv,
            self.id,
            MAX_BULK_FRAME,
            timing.as_deref_mut(),
        )
        .await
        {
            Err(RpcError::Frame(FrameError::Io(err))) if err.kind() == io::ErrorKind::TimedOut => {
                return Err(RpcError::Deadline(self.idle));
            }
            other => other?,
        };
        match body {
            ResponseBody::Chunk { id, zstd } => {
                if !self.wanted.remove(&id) {
                    return Err(RpcError::UnrequestedChunk { id });
                }
                let Some(chunk) = VerifiedChunk::check(id, zstd, timing) else {
                    self.wanted.insert(id);
                    return Err(RpcError::ChunkMismatch { id });
                };
                Ok(Some(chunk))
            }
            ResponseBody::ChunksDone => {
                if self.wanted.is_empty() {
                    Ok(None)
                } else {
                    Err(RpcError::Incomplete {
                        missing: self.wanted.len(),
                    })
                }
            }
            // The peer's budget ran out finding a chunk: the same outcome as `call` reports.
            ResponseBody::Fault(Fault::Deadline) => Err(RpcError::Deadline(self.idle)),
            ResponseBody::Fault(fault) => Err(RpcError::Fault(fault)),
            other => Err(unexpected("chunk", &other)),
        }
    }

    /// The asked chunks that have not arrived verified.
    pub fn missing(&self) -> impl Iterator<Item = ChunkId> + '_ {
        self.wanted.iter().copied()
    }
}

async fn reply(
    send: &mut (dyn AsyncWrite + Send + Unpin),
    id: RequestId,
    body: ResponseBody,
    max: usize,
) -> Result<(), RpcError> {
    let frame = encode(&Response { id, body })?;
    write_frame(send, &frame, max).await?;
    Ok(())
}

/// What a node runs at once for each peer, counted over all of that peer's sessions.
///
/// A node keeps one and hands it to every `Session::serve`, so a paired
/// peer cannot grow the node's work or memory without bound by connecting
/// again or by holding several connections: the work a closed session
/// left running past its caller's budget still holds its place. A peer
/// with no session and no work left is forgotten, since fresh caps count
/// the same.
#[derive(Debug, Default)]
pub struct ServeLimits {
    peers: Mutex<HashMap<NodeId, Limits>>,
}

impl ServeLimits {
    /// Caps that count no work yet.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The caps every session with `peer` shares.
    fn of(&self, peer: NodeId) -> Limits {
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        peers.retain(|_, limits| limits.in_use());
        peers.entry(peer).or_insert_with(Limits::new).clone()
    }
}

/// What one peer's sessions may run at once.
#[derive(Debug, Clone)]
struct Limits {
    /// Held by each per-job request's work until the work ends, budget or not.
    job_work: Arc<Semaphore>,
    /// Held by each chunk batch while it is sent.
    chunk_runs: Arc<Semaphore>,
    /// `MAX_REQUEST_BYTES`, a permit per byte, held by each request's
    /// payload from before it is read until the request is done.
    request_bytes: Arc<Semaphore>,
}

impl Limits {
    fn new() -> Self {
        Self {
            job_work: Arc::new(Semaphore::new(MAX_JOB_WORK)),
            chunk_runs: Arc::new(Semaphore::new(MAX_CHUNK_RUNS)),
            request_bytes: Arc::new(Semaphore::new(MAX_REQUEST_BYTES)),
        }
    }

    /// Whether a session or its work holds these caps besides the `ServeLimits` that keeps them.
    ///
    /// Each serving session and each request it runs holds a clone, and
    /// work past its budget holds a `job_work` and a `request_bytes`
    /// permit, so the counts drop to one only when nothing but the map is
    /// left. Nothing can take a new clone then except through the map,
    /// under its lock.
    fn in_use(&self) -> bool {
        Arc::strong_count(&self.job_work) > 1
            || Arc::strong_count(&self.chunk_runs) > 1
            || Arc::strong_count(&self.request_bytes) > 1
    }
}

async fn handle(
    peer: NodeId,
    stream: Stream,
    service: Arc<dyn Service>,
    limits: &Limits,
) -> Result<(), RpcError> {
    let (send, mut recv) = stream.split();
    let mut send = StallWriter::new(send, REPLY_STALL_TIMEOUT);
    // We only know the request kind after decoding it.
    let reading = tracing::enabled!(target: "fabric_recovery_perf", tracing::Level::DEBUG)
        .then(std::time::Instant::now);
    // `held` keeps the request's bytes counted until the request is done.
    let (request, held) = timeout(
        REQUEST_READ_TIMEOUT,
        read_request(&mut recv, &limits.request_bytes),
    )
    .await
    .map_err(|_| RpcError::Deadline(REQUEST_READ_TIMEOUT))??;
    let trace = LaunchRpcTrace::for_request(peer, &request);
    if let Some((trace, started)) = trace.zip(reading) {
        trace.phase("runner", "request_read", started.elapsed());
    }
    let budget = Duration::from_millis(u64::from(request.budget_ms));
    let id = request.id;
    let body = match request.body {
        RequestBody::Hello(_) => ResponseBody::Fault(Fault::BadRequest(FaultText::truncated(
            "hello after the handshake",
        ))),
        RequestBody::Ping => ResponseBody::Pong,
        RequestBody::Job { token, body } => {
            let service = Arc::clone(&service);
            job_answer(limits, held, budget, async move {
                answer_job(service.as_ref(), peer, token, body).await
            })
            .await
        }
        RequestBody::ManagedJob { token, body } => {
            let service = Arc::clone(&service);
            job_answer(limits, held, budget, async move {
                service.managed_job(peer, token, body).await
            })
            .await
        }
        RequestBody::WantSnapshot { snapshot } => timeout(budget, service.manifest(peer, snapshot))
            .await
            .unwrap_or(Err(Fault::Deadline))
            .map_or_else(ResponseBody::Fault, ResponseBody::ManifestChunks),
        RequestBody::Facts => timeout(budget, service.facts(peer))
            .await
            .unwrap_or(Err(Fault::Deadline))
            .map_or_else(ResponseBody::Fault, ResponseBody::Facts),
        RequestBody::FactsFor { harness, tools } => {
            timeout(budget, service.facts_for(peer, harness, tools))
                .await
                .unwrap_or(Err(Fault::Deadline))
                .map_or_else(ResponseBody::Fault, ResponseBody::Facts)
        }
        RequestBody::Advertise {
            job,
            harness,
            root,
            snapshot,
            secrets,
        } => {
            let ask = Advertise {
                job,
                harness,
                root,
                snapshot,
                secrets: secrets.into_inner(),
            };
            timeout(budget, service.advertise(peer, ask))
                .await
                .unwrap_or(Err(Fault::Deadline))
                .map_or_else(ResponseBody::Fault, |a| ResponseBody::Advert(Box::new(a)))
        }
        body @ (RequestBody::Launch(_)
        | RequestBody::Instruct { .. }
        | RequestBody::Report(_)
        | RequestBody::Heartbeat(_)) => {
            answer_launch_path(peer, body, service, limits, held, budget, trace).await
        }
        RequestBody::Facade(message) => {
            let body = answer_facade(peer, message, service, limits, held, budget).await;
            reply(&mut send, id, body, MAX_FACADE_FRAME).await?;
            send.shutdown().await.map_err(FrameError::Io)?;
            return Ok(());
        }
        RequestBody::WantChunks(batch) => {
            let Ok(Ok(_run)) = timeout(budget, limits.chunk_runs.acquire()).await else {
                reply(
                    &mut send,
                    id,
                    ResponseBody::Fault(Fault::Deadline),
                    MAX_CONTROL_FRAME,
                )
                .await?;
                send.shutdown().await.map_err(FrameError::Io)?;
                return Ok(());
            };
            send_chunks(peer, id, batch, budget, &mut send, service.as_ref()).await?;
            send.shutdown().await.map_err(FrameError::Io)?;
            return Ok(());
        }
    };
    reply_control(&mut send, id, body, trace).await
}

/// Writes and half-closes the reply, keeping timing on the runner's clock.
async fn reply_control(
    send: &mut (dyn AsyncWrite + Send + Unpin),
    id: RequestId,
    body: ResponseBody,
    trace: Option<LaunchRpcTrace>,
) -> Result<(), RpcError> {
    let started = trace.map(|_| std::time::Instant::now());
    reply(send, id, body, MAX_CONTROL_FRAME).await?;
    send.shutdown().await.map_err(FrameError::Io)?;
    if let Some((trace, started)) = trace.zip(started) {
        trace.phase("runner", "reply_write", started.elapsed());
    }
    Ok(())
}

/// Runs one per-job message's work under the peer's job-work permit. Only
/// the answer races the budget; the work is never dropped halfway. The
/// work holds its permit to its end, so work left behind by a spent
/// budget still counts against the cap.
async fn job_answer<F>(
    limits: &Limits,
    held: OwnedSemaphorePermit,
    budget: Duration,
    work: F,
) -> ResponseBody
where
    F: std::future::Future<Output = Result<JobResponse, Fault>> + Send + 'static,
{
    let job_work = Arc::clone(&limits.job_work);
    let run = async move {
        let Ok(permit) = job_work.acquire_owned().await else {
            return Err(Fault::Internal(FaultText::truncated(
                "the session takes no more job requests",
            )));
        };
        tokio::spawn(async move {
            let _held = (permit, held);
            work.await
        })
        .await
        .unwrap_or_else(|_| {
            Err(Fault::Internal(FaultText::truncated(
                "the job request failed",
            )))
        })
    };
    match timeout(budget, run).await {
        Ok(answer) => answer.map_or_else(ResponseBody::Fault, ResponseBody::Job),
        Err(_) => ResponseBody::Fault(Fault::Deadline),
    }
}

/// Serves one facade message under the per-peer job work cap, as a
/// per-job message is served (docs/managed-jobs.md, fabric-net): a watch
/// holds one slot for at most its wait. The work is never dropped
/// halfway; only the answer races the budget.
async fn answer_facade(
    peer: NodeId,
    message: FacadeMessage,
    service: Arc<dyn Service>,
    limits: &Limits,
    held: OwnedSemaphorePermit,
    budget: Duration,
) -> ResponseBody {
    let job_work = Arc::clone(&limits.job_work);
    let work = async move {
        let Ok(permit) = job_work.acquire_owned().await else {
            return Err(Fault::Internal(FaultText::truncated(
                "the session takes no more job requests",
            )));
        };
        tokio::spawn(async move {
            let _held = (permit, held);
            service.facade(peer, message).await
        })
        .await
        .unwrap_or_else(|_| {
            Err(Fault::Internal(FaultText::truncated(
                "the facade request failed",
            )))
        })
    };
    match timeout(budget, work).await {
        Ok(answer) => answer.map_or_else(ResponseBody::Fault, ResponseBody::Facade),
        Err(_) => ResponseBody::Fault(Fault::Deadline),
    }
}

/// Serves one launch path message under the per-peer job work cap, as a
/// facade message is: a report writes the journal, so its work runs to
/// its end even after the budget ran out; only the answer races it.
async fn answer_launch_path(
    peer: NodeId,
    body: RequestBody,
    service: Arc<dyn Service>,
    limits: &Limits,
    held: OwnedSemaphorePermit,
    budget: Duration,
    trace: Option<LaunchRpcTrace>,
) -> ResponseBody {
    let job_work = Arc::clone(&limits.job_work);
    let work = async move {
        let waiting = trace.map(|_| std::time::Instant::now());
        let Ok(permit) = job_work.acquire_owned().await else {
            return Err(Fault::Internal(FaultText::truncated(
                "the session takes no more job requests",
            )));
        };
        if let Some((trace, started)) = trace.zip(waiting) {
            trace.phase("runner", "admission_queue", started.elapsed());
        }
        let queued = trace.map(|_| std::time::Instant::now());
        tokio::spawn(async move {
            let _held = (permit, held);
            match body {
                RequestBody::Launch(request) => {
                    if let Some((trace, started)) = trace.zip(queued) {
                        trace.phase("runner", "service_task_queue", started.elapsed());
                    }
                    let started = trace.map(|_| std::time::Instant::now());
                    let answer = service.launch(peer, *request).await;
                    if let Some((trace, started)) = trace.zip(started) {
                        trace.phase("runner", "service_call", started.elapsed());
                    }
                    answer.map(ResponseBody::Launch)
                }
                RequestBody::Instruct { token, instruction } => service
                    .instruct(peer, token, instruction)
                    .await
                    .map(ResponseBody::Instruct),
                RequestBody::Report(report) => service
                    .report(peer, *report)
                    .await
                    .map(ResponseBody::Report),
                RequestBody::Heartbeat(beat) => service
                    .heartbeat(peer, beat)
                    .await
                    .map(ResponseBody::Heartbeat),
                _ => Err(Fault::Internal(FaultText::truncated(
                    "not a launch path message",
                ))),
            }
        })
        .await
        .unwrap_or_else(|_| {
            Err(Fault::Internal(FaultText::truncated(
                "the launch path request failed",
            )))
        })
    };
    match timeout(budget, work).await {
        Ok(answer) => answer.unwrap_or_else(ResponseBody::Fault),
        Err(_) => ResponseBody::Fault(Fault::Deadline),
    }
}

/// Reads one request from a stream the peer opened, counting its payload's
/// length against the peer's `room` from before the payload is read, and
/// returns it with the permit that keeps it counted (M2-15). The frame's
/// bytes are dropped once decoded, so a request held for its work holds
/// its decoded form alone.
async fn read_request(
    recv: &mut (dyn AsyncRead + Send + Unpin),
    room: &Arc<Semaphore>,
) -> Result<(Request, OwnedSemaphorePermit), RpcError> {
    let len = read_header(recv, MAX_CONTROL_FRAME).await?;
    let permits = u32::try_from(len).map_err(|_| FrameError::TooLarge {
        len,
        max: MAX_CONTROL_FRAME,
    })?;
    let held = Arc::clone(room)
        .acquire_many_owned(permits)
        .await
        .map_err(|_| FrameError::Io(io::Error::other("the peer's request room is closed")))?;
    let payload = read_payload(recv, len, Room::Held).await?;
    Ok((Request::from_control_payload(&payload)?, held))
}

/// Hands one per-job message to the service method for its kind and puts the answer on the wire.
async fn answer_job(
    service: &dyn Service,
    peer: NodeId,
    token: FencingToken,
    request: JobRequest,
) -> Result<JobResponse, Fault> {
    Ok(match request {
        JobRequest::Pull { after } => service.pull(peer, token, after).await?.into_response(),
        JobRequest::Append { records } => {
            service.append(peer, token, records).await?.into_response()
        }
        JobRequest::MoveRequest => service.move_request(peer, token).await?.into_response(),
        JobRequest::MoveOffer(offer) => service
            .offer(peer, token, offer.for_job(token.job_id))
            .await?
            .into_response(),
        JobRequest::MoveStatus { move_id } => service
            .move_status(peer, token, move_id)
            .await?
            .into_response(),
        JobRequest::MoveAbort { move_id } => service
            .move_abort(peer, token, move_id)
            .await?
            .into_response(),
        JobRequest::KnownWriter => service.known_writer(peer, token).await?.into_response(),
    })
}

/// Streams the chunks of one batch, each found within `budget`, then `ChunksDone`; the first fault ends the run.
async fn send_chunks(
    peer: NodeId,
    id: RequestId,
    batch: ChunkBatch,
    budget: Duration,
    send: &mut (dyn AsyncWrite + Send + Unpin),
    service: &dyn Service,
) -> Result<(), RpcError> {
    for chunk in batch.ids() {
        let body = match timeout(budget, service.chunk(peer, *chunk)).await {
            Ok(Ok(zstd)) => ResponseBody::Chunk { id: *chunk, zstd },
            Ok(Err(fault)) => ResponseBody::Fault(fault),
            Err(_) => ResponseBody::Fault(Fault::Deadline),
        };
        let fault = matches!(body, ResponseBody::Fault(_));
        reply(send, id, body, MAX_BULK_FRAME).await?;
        if fault {
            return Ok(());
        }
    }
    reply(send, id, ResponseBody::ChunksDone, MAX_CONTROL_FRAME).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: Duration = Duration::from_millis(150);

    /// A verdict that names another sender epoch, or puts the current epoch on the wrong side, is not trusted.
    #[test]
    fn an_epoch_verdict_that_contradicts_the_sent_epoch_is_refused() {
        let [one, two, three] = [1, 2, 3].map(|n| Epoch::new(n).unwrap());
        let stale = |yours, current| Fenced::<Pulled>::StaleEpoch { yours, current };
        let ahead = |yours, current| Fenced::<Pulled>::AheadOfUs { yours, current };
        assert!(check_verdict(two, &stale(two, three)).is_ok());
        assert!(check_verdict(two, &ahead(two, one)).is_ok());
        for bad in [
            stale(one, three),
            stale(two, two),
            stale(two, one),
            ahead(three, one),
            ahead(two, two),
            ahead(two, three),
        ] {
            assert!(
                matches!(check_verdict(two, &bad), Err(RpcError::BadVerdict { .. })),
                "{bad:?}"
            );
        }
    }

    /// An undecided status for another move is not an answer about the move asked.
    #[test]
    fn a_move_status_for_another_move_is_refused() {
        let [asked, other] = [1, 2].map(|n| MoveId::from_bytes([n; 16]));
        let undecided = |move_id| Fenced::Answer(MoveState::Undecided { move_id });
        assert!(check_move(asked, &undecided(asked)).is_ok());
        assert!(matches!(
            check_move(asked, &undecided(other)),
            Err(RpcError::WrongMove { asked: a, got }) if a == asked && got == other
        ));
    }

    /// An incomplete-snapshot answer for another snapshot is not an answer to the offer sent.
    #[test]
    fn an_offer_answer_for_another_snapshot_is_refused() {
        let [offered, other] = [1, 2].map(|n| SnapshotId::from_bytes([n; 32]));
        let incomplete = |snapshot| Fenced::Answer(Offered::SnapshotIncomplete { snapshot });
        assert!(check_offered(offered, &incomplete(offered)).is_ok());
        assert!(matches!(
            check_offered(offered, &incomplete(other)),
            Err(RpcError::WrongSnapshot { offered: o, got }) if o == offered && got == other
        ));
    }

    /// A chunk whose zstd encoding is longer than any the store writes is
    /// refused, even when it decompresses to bytes that hash to its id, as
    /// one padded with a skippable frame does.
    #[test]
    fn a_stored_chunk_past_the_stored_bound_is_refused() {
        let bytes = b"chunk".to_vec();
        let id = ChunkId::of(&bytes);
        let mut stored = zstd::bulk::compress(&bytes, 3).unwrap();
        assert!(VerifiedChunk::check(id, stored.clone(), None).is_some());
        let pad = MAX_STORED_CHUNK + 1 - stored.len() - 8;
        stored.extend_from_slice(&0x184D_2A50_u32.to_le_bytes());
        stored.extend_from_slice(&u32::try_from(pad).unwrap().to_le_bytes());
        stored.resize(MAX_STORED_CHUNK + 1, 0);
        assert_eq!(zstd::bulk::decompress(&stored, 64).unwrap(), bytes);
        assert!(VerifiedChunk::check(id, stored, None).is_none());
    }

    fn frame(body: ResponseBody) -> Vec<u8> {
        let payload = encode(&Response {
            id: RequestId(1),
            body,
        })
        .unwrap();
        let mut bytes = u32::try_from(payload.len() + 1)
            .unwrap()
            .to_le_bytes()
            .to_vec();
        bytes.push(crate::frame::FRAME_VERSION);
        bytes.extend_from_slice(&payload);
        bytes
    }

    /// A chunk response carrying `bytes` as zstd stores them.
    fn chunk(id: ChunkId, bytes: &[u8]) -> ResponseBody {
        ResponseBody::Chunk {
            id,
            zstd: zstd::bulk::compress(bytes, 3).unwrap(),
        }
    }

    fn stream_over(recv: tokio::io::DuplexStream, ids: &[ChunkId]) -> ChunkStream {
        ChunkStream::new(
            Box::new(recv),
            RequestId(1),
            ids.iter().copied().collect(),
            IDLE,
        )
    }

    /// `idle` is the time without a byte, so a chunk that takes many idle
    /// periods to arrive over a slow but moving link is not cut.
    #[tokio::test]
    async fn a_slow_chunk_that_keeps_moving_arrives() {
        let bytes = vec![7u8; 256 << 10];
        let id = ChunkId::of(&bytes);
        let (mut send, recv) = tokio::io::duplex(1 << 20);
        let mut stream = stream_over(recv, &[id]);
        let wire = [frame(chunk(id, &bytes)), frame(ResponseBody::ChunksDone)].concat();
        tokio::spawn(async move {
            for piece in wire.chunks(wire.len() / 16) {
                tokio::time::sleep(IDLE / 3).await;
                send.write_all(piece).await.unwrap();
            }
        });
        let started = tokio::time::Instant::now();
        assert_eq!(stream.next().await.unwrap().unwrap().bytes(), bytes);
        assert!(started.elapsed() > IDLE * 4, "the link was not slow");
        assert!(stream.next().await.unwrap().is_none());
    }

    /// A call cancelled inside a frame, by the caller's own timeout or
    /// `select!`, ends the stream too: the rest of the frame is never read
    /// as a header.
    #[tokio::test]
    async fn a_call_cancelled_inside_a_frame_ends_the_stream() {
        let id = ChunkId::of(b"x");
        let (mut send, recv) = tokio::io::duplex(1 << 10);
        let mut stream = stream_over(recv, &[id]);
        let whole = frame(chunk(id, b"x"));
        send.write_all(&whole[..3]).await.unwrap();
        let cancelled = tokio::time::timeout(IDLE / 5, stream.next()).await;
        assert!(cancelled.is_err(), "the call must still be waiting");
        send.write_all(&whole[3..]).await.unwrap();
        assert!(matches!(stream.next().await, Err(RpcError::Interrupted)));
    }

    /// A peer whose budget ran out while it looked for a chunk reports a
    /// deadline, which the caller sees as from any other call.
    #[tokio::test]
    async fn a_peer_deadline_on_a_chunk_is_the_callers_deadline() {
        let id = ChunkId::of(b"x");
        let (mut send, recv) = tokio::io::duplex(1 << 10);
        let mut stream = stream_over(recv, &[id]);
        send.write_all(&frame(ResponseBody::Fault(Fault::Deadline)))
            .await
            .unwrap();
        assert!(matches!(stream.next().await, Err(RpcError::Deadline(d)) if d == IDLE));
    }

    /// A chunk is kept only once its bytes hash to the id it came under;
    /// one that does not is refused and stays missing.
    #[tokio::test]
    async fn a_chunk_whose_bytes_do_not_hash_to_its_id_is_refused() {
        let id = ChunkId::of(b"x");
        let (mut send, recv) = tokio::io::duplex(1 << 10);
        let mut stream = stream_over(recv, &[id]);
        send.write_all(&frame(chunk(id, b"y"))).await.unwrap();
        assert!(
            matches!(stream.next().await, Err(RpcError::ChunkMismatch { id: bad }) if bad == id)
        );
        assert_eq!(stream.missing().collect::<Vec<_>>(), [id]);
    }

    /// A small zstd frame that decompresses past the chunk bound is refused
    /// even when the bytes would hash to the id, so a peer cannot make this
    /// node allocate more than one chunk.
    #[tokio::test]
    async fn a_chunk_that_decompresses_past_the_bound_is_refused() {
        let bomb = vec![0u8; MAX_CHUNK_LEN + 1];
        let id = ChunkId::of(&bomb);
        let (mut send, recv) = tokio::io::duplex(1 << 20);
        let mut stream = stream_over(recv, &[id]);
        send.write_all(&frame(chunk(id, &bomb))).await.unwrap();
        assert!(
            matches!(stream.next().await, Err(RpcError::ChunkMismatch { id: bad }) if bad == id)
        );
    }

    /// The missing set stays exact: a chunk nobody asked for, or one that
    /// already arrived, is a protocol error and not a second copy.
    #[tokio::test]
    async fn a_chunk_not_asked_for_or_sent_twice_is_refused() {
        let (x, y) = (ChunkId::of(b"x"), ChunkId::of(b"y"));
        let (mut send, recv) = tokio::io::duplex(1 << 10);
        let mut stream = stream_over(recv, &[x]);
        send.write_all(&frame(chunk(y, b"y"))).await.unwrap();
        assert!(matches!(stream.next().await, Err(RpcError::UnrequestedChunk { id }) if id == y));

        let (mut send, recv) = tokio::io::duplex(1 << 10);
        let mut stream = stream_over(recv, &[x]);
        let once = frame(chunk(x, b"x"));
        send.write_all(&[once.clone(), once].concat())
            .await
            .unwrap();
        assert_eq!(stream.next().await.unwrap().unwrap().id(), x);
        assert!(matches!(stream.next().await, Err(RpcError::UnrequestedChunk { id }) if id == x));
    }

    /// A peer that says it is done while asked chunks never came is not done.
    #[tokio::test]
    async fn done_with_chunks_still_missing_is_incomplete() {
        let (x, y) = (ChunkId::of(b"x"), ChunkId::of(b"y"));
        let (mut send, recv) = tokio::io::duplex(1 << 10);
        let mut stream = stream_over(recv, &[x, y]);
        let wire = [frame(chunk(x, b"x")), frame(ResponseBody::ChunksDone)].concat();
        send.write_all(&wire).await.unwrap();
        assert!(stream.next().await.unwrap().is_some());
        assert!(matches!(
            stream.next().await,
            Err(RpcError::Incomplete { missing: 1 })
        ));
        assert_eq!(stream.missing().collect::<Vec<_>>(), [y]);
    }

    /// Two nodes on different protocol versions refuse each other at the
    /// hello instead of misreading each other's requests.
    #[tokio::test]
    async fn a_hello_from_another_protocol_version_is_refused() {
        use crate::mux::{Mux, Side};

        let node = NodeId::from_bytes([3; 32]);
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 1));
        let (a, b) = tokio::io::duplex(1 << 16);
        let dialer = Mux::spawn(a, Side::Dialer, node, addr);
        let acceptor: Arc<dyn Connection> = Arc::new(Mux::spawn(b, Side::Acceptor, node, addr));
        let accepting = tokio::spawn(Session::accept(
            acceptor,
            node,
            VersionText::truncated("this"),
            IDLE * 10,
        ));
        let newer = Request {
            id: RequestId(0),
            budget_ms: 1_000,
            body: RequestBody::Hello(Hello {
                node,
                protocol_version: PROTOCOL_VERSION + 1,
                fabric_version: VersionText::truncated("next"),
                clock_ms: wall_clock_ms(),
            }),
        };
        let _answer = send_request(&dialer, &newer).await.unwrap();
        assert!(matches!(
            accepting.await.unwrap(),
            Err(RpcError::ProtocolVersion { ours: PROTOCOL_VERSION, theirs })
                if theirs == PROTOCOL_VERSION + 1
        ));
    }

    /// A trust decision the test flips.
    #[derive(Debug)]
    struct Revocable(std::sync::atomic::AtomicBool);

    impl Trust for Revocable {
        fn is_paired(&self, _node: NodeId) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// A service that serves nothing; with `hang` set, a pull or a chunk never ends; with `chunk_len` set, every chunk is that many bytes.
    #[derive(Default)]
    struct Nothing {
        hang: bool,
        chunk_len: usize,
        /// How many pulls and chunks were asked for.
        started: std::sync::atomic::AtomicUsize,
    }

    impl Nothing {
        fn hanging() -> Arc<Self> {
            Arc::new(Self {
                hang: true,
                ..Self::default()
            })
        }

        fn start<T: Send + 'static>(
            &self,
            answer: Result<T, Fault>,
        ) -> BoxFuture<'_, Result<T, Fault>> {
            self.started.fetch_add(1, Ordering::SeqCst);
            if self.hang {
                Box::pin(std::future::pending())
            } else {
                Box::pin(async move { answer })
            }
        }
    }

    fn no_job<T>() -> JobFuture<'static, T> {
        Box::pin(async { Err(Fault::UnknownJob) })
    }

    impl Service for Nothing {
        fn pull(&self, _: NodeId, _: FencingToken, _: Option<RecordHash>) -> JobFuture<'_, Pulled> {
            self.start(Err(Fault::UnknownJob))
        }

        fn append(&self, _: NodeId, _: FencingToken, _: RecordPage) -> JobFuture<'_, Appended> {
            self.start(Err(Fault::UnknownJob))
        }

        fn move_request(&self, _: NodeId, _: FencingToken) -> JobFuture<'_, MoveRequested> {
            no_job()
        }

        fn offer(&self, _: NodeId, _: FencingToken, _: MoveOffer) -> JobFuture<'_, Offered> {
            no_job()
        }

        fn move_status(&self, _: NodeId, _: FencingToken, _: MoveId) -> JobFuture<'_, MoveState> {
            no_job()
        }

        fn move_abort(&self, _: NodeId, _: FencingToken, _: MoveId) -> JobFuture<'_, RecordBytes> {
            no_job()
        }

        fn known_writer(&self, _: NodeId, _: FencingToken) -> JobFuture<'_, KnownWriter> {
            no_job()
        }

        fn manifest(
            &self,
            _peer: NodeId,
            _snapshot: SnapshotId,
        ) -> BoxFuture<'_, Result<ManifestChunks, Fault>> {
            Box::pin(async { Err(Fault::UnknownSnapshot) })
        }

        fn chunk(&self, _peer: NodeId, id: ChunkId) -> BoxFuture<'_, Result<Vec<u8>, Fault>> {
            if self.chunk_len > 0 {
                return self.start(Ok(vec![0; self.chunk_len]));
            }
            self.start(Err(Fault::UnknownChunk(id)))
        }

        fn facts(&self, _peer: NodeId) -> BoxFuture<'_, Result<Facts, Fault>> {
            Box::pin(async { Ok(Facts::default()) })
        }

        fn facts_for(
            &self,
            _peer: NodeId,
            harness: HarnessKind,
            tools: Tools,
        ) -> BoxFuture<'_, Result<Facts, Fault>> {
            Box::pin(async move {
                let tools: Vec<&str> = tools.iter().collect();
                Facts::new(vec![
                    (
                        crate::wire::FactName::truncated("harness"),
                        crate::wire::FactValue::truncated(&harness.to_string()),
                    ),
                    (
                        crate::wire::FactName::truncated("tools"),
                        crate::wire::FactValue::truncated(&tools.join(",")),
                    ),
                ])
                .map_err(|e| Fault::Internal(crate::wire::FaultText::truncated(&e.to_string())))
            })
        }
    }

    /// A service that answers a facade message with its bytes and a word
    /// more, and an advert built from the question.
    struct Echo;
    impl Service for Echo {
        fn pull(&self, _: NodeId, _: FencingToken, _: Option<RecordHash>) -> JobFuture<'_, Pulled> {
            no_job()
        }
        fn append(&self, _: NodeId, _: FencingToken, _: RecordPage) -> JobFuture<'_, Appended> {
            no_job()
        }
        fn move_request(&self, _: NodeId, _: FencingToken) -> JobFuture<'_, MoveRequested> {
            no_job()
        }
        fn offer(&self, _: NodeId, _: FencingToken, _: MoveOffer) -> JobFuture<'_, Offered> {
            no_job()
        }
        fn move_status(&self, _: NodeId, _: FencingToken, _: MoveId) -> JobFuture<'_, MoveState> {
            no_job()
        }
        fn move_abort(&self, _: NodeId, _: FencingToken, _: MoveId) -> JobFuture<'_, RecordBytes> {
            no_job()
        }
        fn known_writer(&self, _: NodeId, _: FencingToken) -> JobFuture<'_, KnownWriter> {
            no_job()
        }
        fn manifest(
            &self,
            _: NodeId,
            _: SnapshotId,
        ) -> BoxFuture<'_, Result<ManifestChunks, Fault>> {
            Box::pin(async { Err(Fault::UnknownSnapshot) })
        }
        fn chunk(&self, _: NodeId, id: ChunkId) -> BoxFuture<'_, Result<Vec<u8>, Fault>> {
            Box::pin(async move { Err(Fault::UnknownChunk(id)) })
        }
        fn facts(&self, _: NodeId) -> BoxFuture<'_, Result<Facts, Fault>> {
            Box::pin(async { Ok(Facts::default()) })
        }
        fn facade(
            &self,
            _: NodeId,
            message: FacadeMessage,
        ) -> BoxFuture<'_, Result<FacadeAnswer, Fault>> {
            Box::pin(async move {
                let mut bytes = message.into_inner();
                bytes.extend_from_slice(b" answered");
                FacadeAnswer::new(bytes)
                    .map_err(|e| Fault::Internal(FaultText::truncated(&e.to_string())))
            })
        }
        fn advertise(&self, _: NodeId, ask: Advertise) -> BoxFuture<'_, Result<AdvertWire, Fault>> {
            Box::pin(async move {
                Ok(AdvertWire {
                    node: NodeId::from_bytes([7; 32]),
                    os: crate::wire::PlatformText::truncated("macos"),
                    arch: crate::wire::PlatformText::truncated("arm64"),
                    harnesses: BoundedList::new(vec![(
                        ask.harness,
                        VersionText::truncated("2.1.0"),
                    )])
                    .unwrap(),
                    home: fabric_core::path::AbsPath::parse("/Users/me").unwrap(),
                    root: ask.root,
                    load_1m_milli: 120,
                    free_disk_bytes: 1 << 40,
                    bundle_chain: ask.snapshot.is_some(),
                    workspace: false,
                    measured_at_ms: 5,
                    secrets_unresolved: BoundedList::new(ask.secrets).unwrap(),
                })
            })
        }
    }

    /// ADR 0027: a facade message reaches the peer's service as the bytes
    /// the client wrote and its answer comes back as the authority wrote
    /// it; a peer whose service serves no facade answers a fault, never a
    /// silent empty answer, and an advert comes back whole.
    #[tokio::test]
    async fn a_facade_message_and_an_advert_cross_the_link_unchanged() {
        let (session, _serving) =
            serving_pair_wrapped(paired(), Arc::new(Echo), Arc::default(), |c| c).await;
        let message = FacadeMessage::new(b"{\"type\":\"inspect\"}".to_vec()).unwrap();
        let answer = session.facade(message, IDLE * 10).await.unwrap();
        assert_eq!(answer.as_bytes(), b"{\"type\":\"inspect\"} answered");
        let ask = Advertise {
            job: JobId::from_bytes([1; 16]),
            harness: HarnessKind::Codex,
            root: fabric_core::path::AbsPath::parse("/Users/me/fabric/j").unwrap(),
            snapshot: Some(SnapshotId::from_bytes([2; 32])),
            secrets: vec![SecretNameText::truncated("API_TOKEN")],
        };
        let advert = session.advertise(ask, IDLE * 10).await.unwrap();
        assert_eq!(advert.node, NodeId::from_bytes([7; 32]));
        assert!(advert.bundle_chain);
        assert_eq!(
            advert.secrets_unresolved.as_slice()[0].as_str(),
            "API_TOKEN"
        );

        // A service without a facade or an advert refuses, as the defaults say.
        let (session, _serving) = serving_pair(paired(), Arc::default()).await;
        let refused = session
            .facade(FacadeMessage::new(Vec::new()).unwrap(), IDLE * 10)
            .await;
        assert!(
            matches!(refused, Err(RpcError::Fault(Fault::BadRequest(_)))),
            "{refused:?}"
        );
    }

    /// Issue #16: a question for the facts of a job's target carries the
    /// job's harness to the peer's service, which a question with none
    /// does not reach; item 19 of the A/B lab: and the tools the asking
    /// node reads for the job.
    #[tokio::test]
    async fn a_question_for_a_jobs_facts_names_its_harness_and_its_tools() {
        let (session, _serving) = serving_pair(paired(), Arc::default()).await;
        let acp = HarnessKind::Acp {
            program: fabric_core::harness::ProgramName::parse("some-agent").unwrap(),
            args: vec!["--acp".to_owned()],
        };
        let tools = crate::wire::Tools::new(vec![
            crate::wire::ToolName::truncated("git"),
            crate::wire::ToolName::truncated("node"),
        ])
        .unwrap();
        let facts = session.facts_for(&acp, tools, IDLE * 10).await.unwrap();
        assert_eq!(facts.get("harness"), Some("acp:some-agent --acp"));
        assert_eq!(facts.get("tools"), Some("git,node"));
        assert_eq!(session.facts(IDLE * 10).await.unwrap().get("harness"), None);
    }

    fn paired() -> Arc<Revocable> {
        Arc::new(Revocable(true.into()))
    }

    /// A dialer's session and an acceptor's session that serves `service` under `trust`, over the multiplexer in memory.
    async fn serving_pair(
        trust: Arc<Revocable>,
        service: Arc<Nothing>,
    ) -> (Session, tokio::task::JoinHandle<RpcError>) {
        serving_pair_under(trust, service, Arc::default()).await
    }

    /// `serving_pair`, served under `limits`; the dialer is the same peer on every call.
    async fn serving_pair_under(
        trust: Arc<Revocable>,
        service: Arc<Nothing>,
        limits: Arc<ServeLimits>,
    ) -> (Session, tokio::task::JoinHandle<RpcError>) {
        serving_pair_wrapped(trust, service, limits, |acceptor| acceptor).await
    }

    /// `serving_pair_under`, with the acceptor's connection passed through `wrap`.
    async fn serving_pair_wrapped(
        trust: Arc<Revocable>,
        service: Arc<dyn Service>,
        limits: Arc<ServeLimits>,
        wrap: impl FnOnce(Arc<dyn Connection>) -> Arc<dyn Connection>,
    ) -> (Session, tokio::task::JoinHandle<RpcError>) {
        use crate::mux::{Mux, Side};

        let (dialer_id, acceptor_id) = (NodeId::from_bytes([1; 32]), NodeId::from_bytes([2; 32]));
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 1));
        let (a, b) = tokio::io::duplex(1 << 16);
        let dialer: Arc<dyn Connection> = Arc::new(Mux::spawn(a, Side::Dialer, acceptor_id, addr));
        let acceptor: Arc<dyn Connection> =
            wrap(Arc::new(Mux::spawn(b, Side::Acceptor, dialer_id, addr)));
        let version = VersionText::truncated("test");
        let (dialer_session, acceptor_session) = tokio::join!(
            Session::connect(dialer, dialer_id, version.clone(), IDLE * 10),
            Session::accept(acceptor, acceptor_id, version, IDLE * 10),
        );
        let accepted = acceptor_session.unwrap();
        let serving = tokio::spawn(async move { accepted.serve(service, trust, &limits).await });
        (dialer_session.unwrap(), serving)
    }

    /// A peer unpaired while its connection is idle loses the connection
    /// at the next recheck; keep-alives do not keep its access.
    #[tokio::test(start_paused = true)]
    async fn an_idle_connection_ends_once_its_peer_is_unpaired() {
        let trust = Arc::new(Revocable(true.into()));
        let (session, serving) = serving_pair(Arc::clone(&trust), Arc::default()).await;
        session.ping(IDLE * 10).await.unwrap();
        trust.0.store(false, Ordering::SeqCst);
        let unpaired = tokio::time::Instant::now();
        assert!(matches!(serving.await.unwrap(), RpcError::Unpaired(_)));
        assert!(unpaired.elapsed() <= TRUST_RECHECK);
        assert!(session.ping(IDLE * 10).await.is_err());
    }

    /// A request that arrives after the trust decision dropped the peer is
    /// not served, even before the next recheck.
    #[tokio::test(start_paused = true)]
    async fn a_request_after_an_unpair_is_not_served() {
        let trust = Arc::new(Revocable(true.into()));
        let (session, serving) = serving_pair(Arc::clone(&trust), Arc::default()).await;
        trust.0.store(false, Ordering::SeqCst);
        let started = tokio::time::Instant::now();
        assert!(session.ping(IDLE * 10).await.is_err());
        assert!(matches!(serving.await.unwrap(), RpcError::Unpaired(_)));
        assert!(started.elapsed() < TRUST_RECHECK);
    }

    /// A paired peer that sends part of a request and stops gets its stream
    /// ended after `REQUEST_READ_TIMEOUT`; it does not hold the stream and
    /// its task for as long as keep-alives hold the connection.
    #[tokio::test(start_paused = true)]
    async fn a_request_that_stops_halfway_loses_its_stream() {
        let (session, _serving) = serving_pair(paired(), Arc::default()).await;
        let mut stream = session.connection.open().await.unwrap();
        stream.write_all(&[64, 0, 0]).await.unwrap();
        let started = tokio::time::Instant::now();
        let mut answer = Vec::new();
        let ended = timeout(
            REQUEST_READ_TIMEOUT * 2,
            tokio::io::AsyncReadExt::read_to_end(&mut stream, &mut answer),
        )
        .await;
        assert!(ended.is_ok(), "the server kept the stream");
        assert!(answer.is_empty());
        assert!(started.elapsed() >= REQUEST_READ_TIMEOUT);
    }

    /// Work a per-job request leaves behind when its budget runs out still
    /// counts against the peer's cap after its session closed, so a peer
    /// cannot pile up ledger work by sending requests whose budget is spent
    /// at once, then connecting again and sending more.
    #[tokio::test(start_paused = true)]
    async fn job_work_past_its_budget_is_bounded_per_peer() {
        let service = Nothing::hanging();
        let limits = Arc::new(ServeLimits::new());
        let token = FencingToken {
            job_id: fabric_core::id::JobId::from_bytes([1; 16]),
            epoch: Epoch::FIRST,
        };
        for _ in 0..2 {
            let (session, serving) =
                serving_pair_under(paired(), Arc::clone(&service), Arc::clone(&limits)).await;
            for _ in 0..MAX_JOB_WORK {
                let pulled = session.pull(token, None, Duration::from_millis(1)).await;
                assert!(matches!(pulled, Err(RpcError::Deadline(_))), "{pulled:?}");
            }
            session.close();
            serving.await.unwrap();
        }
        tokio::time::sleep(IDLE).await;
        assert_eq!(service.started.load(Ordering::SeqCst), MAX_JOB_WORK);
    }

    /// A connection whose streams count the bytes this side reads from them.
    struct Counted {
        inner: Arc<dyn Connection>,
        read: Arc<std::sync::atomic::AtomicUsize>,
    }

    /// The read half of a stream of a `Counted` connection.
    struct CountedRead {
        inner: Box<dyn AsyncRead + Send + Unpin>,
        read: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl AsyncRead for CountedRead {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            let before = buf.filled().len();
            let polled = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
            let n = buf.filled().len() - before;
            self.read.fetch_add(n, Ordering::SeqCst);
            polled
        }
    }

    impl Connection for Counted {
        fn peer(&self) -> NodeId {
            self.inner.peer()
        }

        fn kind(&self) -> TransportKind {
            self.inner.kind()
        }

        fn remote_addr(&self) -> std::net::SocketAddr {
            self.inner.remote_addr()
        }

        fn open(&self) -> BoxFuture<'_, Result<Stream, TransportError>> {
            self.inner.open()
        }

        fn next(&self) -> BoxFuture<'_, Result<Stream, TransportError>> {
            Box::pin(async move {
                let (send, recv) = self.inner.next().await?.split();
                let read = Arc::clone(&self.read);
                Ok(Stream::new(send, CountedRead { inner: recv, read }))
            })
        }

        fn close(&self) {
            self.inner.close();
        }
    }

    /// M2-15: the work a node runs for one peer was capped over all its
    /// sessions, but not the requests waiting for that work: each was read
    /// whole and held, so a peer could pile up request frames by opening
    /// streams on several connections. A node now reads a request's
    /// payload only once the peer's requests in hand leave room for it,
    /// over all the peer's sessions, so with the work full a peer's other
    /// requests wait unread, past their headers, at the peer.
    #[tokio::test(start_paused = true)]
    async fn request_bytes_held_for_a_peer_are_bounded_over_its_sessions() {
        use crate::frame::MAX_CONTROL_FRAME;
        use crate::wire::{JobRequest, RecordBytes, RecordPage};

        const REQUESTS: usize = 24;
        let service = Nothing::hanging();
        let limits = Arc::new(ServeLimits::new());
        let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let token = FencingToken {
            job_id: fabric_core::id::JobId::from_bytes([1; 16]),
            epoch: Epoch::FIRST,
        };
        let page = RecordPage::new(
            RecordBytes::new(vec![7; fabric_core::ledger::MAX_RECORD_LEN]).unwrap(),
        );
        let mut held = Vec::new();
        for _ in 0..2 {
            let counted = Arc::clone(&read);
            let service: Arc<Nothing> = Arc::clone(&service);
            let (session, serving) =
                serving_pair_wrapped(paired(), service, Arc::clone(&limits), move |inner| {
                    Arc::new(Counted {
                        inner,
                        read: counted,
                    })
                })
                .await;
            for n in 0..REQUESTS {
                let request = Request {
                    id: RequestId(u64::try_from(n).unwrap() + 1),
                    budget_ms: 600_000,
                    body: RequestBody::Job {
                        token,
                        body: JobRequest::Append {
                            records: page.clone(),
                        },
                    },
                };
                let connection = Arc::clone(&session.connection);
                held.push(tokio::spawn(async move {
                    let _answer = send_request(connection.as_ref(), &request).await;
                    std::future::pending::<()>().await;
                }));
            }
            held.push(tokio::spawn(async move {
                let _keep = (session, serving);
                std::future::pending::<()>().await;
            }));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        let read = read.load(Ordering::SeqCst);
        let headers = 2 * REQUESTS * 5;
        assert!(
            read <= MAX_JOB_WORK * MAX_CONTROL_FRAME + headers,
            "{read} request bytes were read for one peer"
        );
        assert_eq!(service.started.load(Ordering::SeqCst), MAX_JOB_WORK);
    }

    /// A byte stream whose reads are counted: the bytes one side read off
    /// the wire, before its multiplexer buffers them.
    struct CountedWire<T> {
        inner: T,
        read: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl<T: AsyncRead + Unpin> AsyncRead for CountedWire<T> {
        fn poll_read(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            let before = buf.filled().len();
            let polled = std::pin::Pin::new(&mut self.inner).poll_read(cx, buf);
            let n = buf.filled().len() - before;
            self.read.fetch_add(n, Ordering::SeqCst);
            polled
        }
    }

    impl<T: AsyncWrite + Unpin> AsyncWrite for CountedWire<T> {
        fn poll_write(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
            buf: &[u8],
        ) -> std::task::Poll<io::Result<usize>> {
            std::pin::Pin::new(&mut self.inner).poll_write(cx, buf)
        }

        fn poll_flush(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::pin::Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    /// A serving pair over the TCP multiplexer whose serving side counts
    /// every byte it reads off the wire into `read`.
    async fn serving_pair_on_a_counted_wire(
        service: Arc<Nothing>,
        limits: Arc<ServeLimits>,
        read: Arc<std::sync::atomic::AtomicUsize>,
    ) -> (Session, tokio::task::JoinHandle<RpcError>) {
        use crate::mux::{Mux, Side};

        let (dialer_id, acceptor_id) = (NodeId::from_bytes([1; 32]), NodeId::from_bytes([2; 32]));
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 1));
        let (a, b) = tokio::io::duplex(1 << 16);
        let dialer: Arc<dyn Connection> = Arc::new(Mux::spawn(a, Side::Dialer, acceptor_id, addr));
        let wire = CountedWire { inner: b, read };
        let acceptor: Arc<dyn Connection> =
            Arc::new(Mux::spawn(wire, Side::Acceptor, dialer_id, addr));
        let version = VersionText::truncated("test");
        let (dialer_session, acceptor_session) = tokio::join!(
            Session::connect(dialer, dialer_id, version.clone(), IDLE * 10),
            Session::accept(acceptor, acceptor_id, version, IDLE * 10),
        );
        let accepted = acceptor_session.unwrap();
        let serving = tokio::spawn(async move { accepted.serve(service, paired(), &limits).await });
        (dialer_session.unwrap(), serving)
    }

    /// Review of PR #31: M2-15 counted a request's bytes against the
    /// peer's room before its payload was read, but on TCP the multiplexer
    /// gave each stream a whole buffer of credit up front, so it read about
    /// 1 MiB of every waiting request off the wire anyway: 50 MB for the
    /// 48 requests of two sessions, where the room holds 16. A stream the
    /// peer opens now starts with `OPEN_CREDIT`, and gets more only once
    /// the request holds room and its reader asks, so a waiting request
    /// costs this node at most that much.
    #[tokio::test(start_paused = true)]
    async fn request_bytes_read_off_the_wire_for_a_peer_are_bounded() {
        use crate::mux::OPEN_CREDIT;
        use crate::wire::{JobRequest, RecordBytes, RecordPage};

        const REQUESTS: usize = 24;
        let service = Nothing::hanging();
        let limits = Arc::new(ServeLimits::new());
        let read = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let token = FencingToken {
            job_id: fabric_core::id::JobId::from_bytes([1; 16]),
            epoch: Epoch::FIRST,
        };
        let page = RecordPage::new(
            RecordBytes::new(vec![7; fabric_core::ledger::MAX_RECORD_LEN]).unwrap(),
        );
        let mut held = Vec::new();
        for _ in 0..2 {
            let (session, serving) = serving_pair_on_a_counted_wire(
                Arc::clone(&service),
                Arc::clone(&limits),
                Arc::clone(&read),
            )
            .await;
            for n in 0..REQUESTS {
                let request = Request {
                    id: RequestId(u64::try_from(n).unwrap() + 1),
                    budget_ms: 600_000,
                    body: RequestBody::Job {
                        token,
                        body: JobRequest::Append {
                            records: page.clone(),
                        },
                    },
                };
                let connection = Arc::clone(&session.connection);
                held.push(tokio::spawn(async move {
                    let _answer = send_request(connection.as_ref(), &request).await;
                    std::future::pending::<()>().await;
                }));
            }
            held.push(tokio::spawn(async move {
                let _keep = (session, serving);
                std::future::pending::<()>().await;
            }));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(service.started.load(Ordering::SeqCst), MAX_JOB_WORK);
        let read = read.load(Ordering::SeqCst);
        let waiting = 2 * REQUESTS - MAX_JOB_WORK;
        // The multiplexer's frame headers, the hellos and the credit frames.
        let framing = 64 << 10;
        assert!(
            read <= MAX_REQUEST_BYTES + waiting * OPEN_CREDIT + framing,
            "{read} bytes of one peer's requests were read off the wire and held, past \
             MAX_REQUEST_BYTES {MAX_REQUEST_BYTES} and {waiting} waiting requests of {OPEN_CREDIT}"
        );
    }

    /// A peer that asks for chunks and reads none holds at most
    /// `MAX_CHUNK_RUNS` batches in flight over all its connections; the
    /// next one waits its budget and is told so, instead of pinning another
    /// chunk's memory.
    #[tokio::test(start_paused = true)]
    async fn chunk_batches_in_flight_are_bounded_per_peer() {
        let service = Nothing::hanging();
        let limits = Arc::new(ServeLimits::new());
        let (first, _serving) =
            serving_pair_under(paired(), Arc::clone(&service), Arc::clone(&limits)).await;
        let mut held = Vec::new();
        for n in 0..MAX_CHUNK_RUNS {
            let batch = ChunkBatch::new(vec![ChunkId::of(&n.to_le_bytes())]).unwrap();
            held.push(first.want_chunks(batch, IDLE).await.unwrap());
        }
        let (second, _serving) = serving_pair_under(paired(), Arc::clone(&service), limits).await;
        let batch = ChunkBatch::new(vec![ChunkId::of(b"over")]).unwrap();
        let mut over = second.want_chunks(batch, IDLE).await.unwrap();
        assert!(matches!(over.next().await, Err(RpcError::Deadline(_))));
        assert_eq!(service.started.load(Ordering::SeqCst), MAX_CHUNK_RUNS);
    }

    /// The caps of a peer with no session and no work left are dropped, so
    /// the node keeps no entry for every peer it ever served.
    #[test]
    fn caps_nothing_holds_are_forgotten() {
        let limits = ServeLimits::new();
        let [a, b] = [1, 2].map(|n| NodeId::from_bytes([n; 32]));
        let _held = limits.of(a);
        drop(limits.of(b));
        limits.of(a);
        let peers = limits.peers.lock().unwrap();
        assert_eq!(peers.keys().collect::<Vec<_>>(), [&a]);
    }

    /// A peer that asks for chunks and stops reading them loses those
    /// batches after `REPLY_STALL_TIMEOUT`, so they give their slots back
    /// instead of holding them as long as keep-alives hold the connection.
    #[tokio::test(start_paused = true)]
    async fn a_reply_the_peer_stops_reading_gives_its_slot_back() {
        let service = Arc::new(Nothing {
            chunk_len: 4 << 20,
            ..Nothing::default()
        });
        let (session, _serving) = serving_pair(paired(), Arc::clone(&service)).await;
        let mut unread = Vec::new();
        for n in 0..MAX_CHUNK_RUNS {
            let batch = ChunkBatch::new(vec![ChunkId::of(&n.to_le_bytes())]).unwrap();
            unread.push(session.want_chunks(batch, IDLE).await.unwrap());
        }
        tokio::time::sleep(REPLY_STALL_TIMEOUT + IDLE).await;
        let batch = ChunkBatch::new(vec![ChunkId::of(b"next")]).unwrap();
        let mut next = session.want_chunks(batch, IDLE).await.unwrap();
        assert!(
            matches!(next.next().await, Err(RpcError::ChunkMismatch { .. })),
            "the batch was not served"
        );
        assert_eq!(service.started.load(Ordering::SeqCst), MAX_CHUNK_RUNS + 1);
    }

    /// A stream that failed inside a frame never reads again.
    #[tokio::test]
    async fn a_stalled_stream_fails_once_and_then_stays_failed() {
        let id = ChunkId::of(b"x");
        let (mut send, recv) = tokio::io::duplex(1 << 10);
        let mut stream = stream_over(recv, &[id]);
        let whole = frame(chunk(id, b"x"));
        send.write_all(&whole[..3]).await.unwrap();
        assert!(matches!(stream.next().await, Err(RpcError::Deadline(d)) if d == IDLE));
        send.write_all(&whole[3..]).await.unwrap();
        assert!(matches!(stream.next().await, Err(RpcError::Interrupted)));
        assert_eq!(stream.missing().collect::<Vec<_>>(), [id]);
    }
}
