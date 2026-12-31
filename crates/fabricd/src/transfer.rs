//! Fetching a snapshot from a peer into this node's store (ADR 0013, ADR 0014).
//!
//! Invariant: a snapshot enters the catalog only through `Store::publish`,
//! after every object it names is on disk and was checked against its hash
//! on arrival, so a fetch cut anywhere leaves at most objects without a row,
//! never a row without its objects. The manifest's bytes are joined and
//! checked against the snapshot id before they are decoded, and the chunks
//! a peer lists for a manifest are stored and joined only while what they
//! hold stays within the length it declared, a chunk listed twice or
//! already held counted each time it is listed. A retry asks only for what the store
//! still lacks, so a dropped connection costs the chunks in flight and
//! nothing more.

use std::time::{Duration, Instant};

use fabric_core::id::{ChunkId, SnapshotId};
use fabric_core::managed::GrantToken;
use fabric_core::snapshot::SnapshotManifest;
use fabric_net::rpc::Session;
use fabric_net::wire::{ChunkBatch, MAX_CHUNK_BATCH};
use fabric_store::objects::ObjectError;
use fabric_store::store::{Store, StoreError};

use crate::error::NodeError;
use crate::faults::{self, Point};

mod turns;
pub use turns::Turns;

/// How long a chunk stream may go without a byte before it is cut.
pub const CHUNK_IDLE: Duration = Duration::from_secs(30);

/// How long a manifest's chunk list may take to arrive.
pub const MANIFEST_DEADLINE: Duration = Duration::from_secs(30);

/// How many times a batch is asked for again after a failure.
const RETRIES: usize = 3;

/// The longest bundle chain followed: ADR 0014's links, as many as capture
/// makes, and the full bundle under them.
const MAX_CHAIN: usize = fabric_store::capture::MAX_BUNDLE_CHAIN as usize + 1;

/// Runs `work` on the store off the async runtime, on a handle of its own.
///
/// Works on other handles run beside it: a capture or a restore no
/// longer holds a peer's chunk request or another job's suspend for as
/// long as it runs. Publishes still run one at a time inside the store,
/// and gc, which needs the store alone, is refused while a handle lives
/// (M2-19).
pub(crate) async fn with_store<T, F>(store: &Store, work: F) -> Result<T, NodeError>
where
    T: Send + 'static,
    F: FnOnce(&mut Store) -> Result<T, NodeError> + Send + 'static,
{
    let mut store = store.handle();
    tokio::task::spawn_blocking(move || work(&mut store))
        .await
        .map_err(|e| NodeError::Task(e.to_string()))?
}

/// True when the store holds `snapshot` whole: publish wrote its row only after every object.
pub(crate) async fn is_complete(store: &Store, snapshot: SnapshotId) -> Result<bool, NodeError> {
    with_store(store, move |store| match store.snapshot(snapshot) {
        Ok(_) => Ok(true),
        Err(StoreError::UnknownSnapshot(_)) => Ok(false),
        Err(e) => Err(e.into()),
    })
    .await
}

/// Fetches `snapshot`, and the bundle bases it needs, from the peer behind
/// `session`. Tasks that ask for one snapshot of one peer take turns.
pub async fn fetch_snapshot(
    turns: &Turns,
    store: &Store,
    session: &Session,
    snapshot: SnapshotId,
) -> Result<(), NodeError> {
    fetch_snapshot_inner(Some(turns), store, session, snapshot, None, None).await
}

pub(crate) async fn fetch_recovery_snapshot(
    turns: &Turns,
    store: &Store,
    session: &Session,
    snapshot: SnapshotId,
    token: GrantToken,
) -> Result<(), NodeError> {
    fetch_snapshot_inner(Some(turns), store, session, snapshot, Some(token), None).await
}

/// Fetches one snapshot with a shared budget for manifests and missing data.
///
/// It takes no turn: a launch never waits for a prefetch, whose budget may
/// end it before the snapshot is here.
pub(crate) async fn fetch_bounded_snapshot(
    store: &Store,
    session: &Session,
    snapshot: SnapshotId,
    limit: u64,
) -> Result<(), NodeError> {
    fetch_snapshot_inner(None, store, session, snapshot, None, Some(limit)).await
}

pub(crate) fn log_transfer_phase(token: Option<GrantToken>, phase: &'static str, start: Instant) {
    if let Some(token) = token {
        tracing::info!(
            job = %token.job,
            attempt = %token.attempt,
            generation = token.generation.get(),
            phase,
            elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX),
            "managed runner phase"
        );
    }
}

#[derive(Default)]
struct DataFetchTiming {
    lookup: Duration,
    open: Duration,
    receive_verify: Duration,
    persist: Duration,
    stream_end: Duration,
    requests: u64,
    chunks: u64,
    bytes: u64,
    compressed_bytes: u64,
}

impl DataFetchTiming {
    fn log(&self, token: GrantToken, snapshot: SnapshotId, complete: bool) {
        tracing::info!(
            job = %token.job,
            attempt = %token.attempt,
            generation = token.generation.get(),
            %snapshot,
            lookup_us = u64::try_from(self.lookup.as_micros()).unwrap_or(u64::MAX),
            open_us = u64::try_from(self.open.as_micros()).unwrap_or(u64::MAX),
            receive_verify_us = u64::try_from(self.receive_verify.as_micros()).unwrap_or(u64::MAX),
            persist_us = u64::try_from(self.persist.as_micros()).unwrap_or(u64::MAX),
            stream_end_us = u64::try_from(self.stream_end.as_micros()).unwrap_or(u64::MAX),
            requests = self.requests,
            chunks = self.chunks,
            bytes = self.bytes,
            compressed_bytes = self.compressed_bytes,
            complete,
            "managed checkpoint data phases"
        );
    }
}

async fn fetch_snapshot_inner(
    turns: Option<&Turns>,
    store: &Store,
    session: &Session,
    snapshot: SnapshotId,
    trace: Option<GrantToken>,
    mut remaining: Option<u64>,
) -> Result<(), NodeError> {
    let fail = |reason: String| NodeError::Fetch {
        snapshot,
        peer: session.peer(),
        reason,
    };
    // Bundle bases are published first: publish refuses a base it lacks.
    let mut pending = vec![snapshot];
    let mut manifests: Vec<(Option<turns::Turn>, SnapshotId, SnapshotManifest)> = Vec::new();
    while let Some(next) = pending.pop() {
        if is_complete(store, next).await? {
            continue;
        }
        let mut turn = None;
        if let Some(turns) = turns {
            turn = turns.take(session.peer(), next).await;
            // Whoever had the turn before may have published it.
            if is_complete(store, next).await? {
                continue;
            }
        }
        if manifests.len() >= MAX_CHAIN {
            return Err(fail(format!("the bundle chain is longer than {MAX_CHAIN}")));
        }
        let manifest = fetch_manifest(turns, store, session, next, trace, &mut remaining).await?;
        if let Some(base) = manifest.git.as_ref().and_then(|git| git.bundle_base) {
            pending.push(base);
        }
        manifests.push((turn, next, manifest));
    }
    // Each turn ends when its snapshot is in the catalog.
    for (_turn, id, manifest) in manifests.into_iter().rev() {
        // The manifest hashed to its id, so its chunk ids are its own.
        let data_start = Instant::now();
        let mut timing = trace.map(|_| DataFetchTiming::default());
        let fetched = fetch_chunks(
            turns,
            store,
            session,
            Store::data_chunks(&manifest),
            true,
            remaining,
            timing.as_mut(),
        )
        .await;
        if fetched.is_ok() {
            log_transfer_phase(trace, "checkpoint_data_fetch", data_start);
        }
        if let Some((token, timing)) = trace.zip(timing) {
            timing.log(token, id, fetched.is_ok());
        }
        let bytes = fetched?;
        if let Some(room) = &mut remaining {
            *room -= bytes;
        }
        let publish_start = Instant::now();
        let published = with_store(store, move |store| Ok(store.publish(&manifest)?)).await?;
        log_transfer_phase(trace, "checkpoint_publish", publish_start);
        if published != id {
            return Err(fail(format!("the manifest published as {published}")));
        }
        tracing::info!(snapshot = %id, peer = %session.peer(), "fetched");
    }
    Ok(())
}

async fn fetch_manifest(
    turns: Option<&Turns>,
    store: &Store,
    session: &Session,
    snapshot: SnapshotId,
    trace: Option<GrantToken>,
    remaining: &mut Option<u64>,
) -> Result<SnapshotManifest, NodeError> {
    let fail = |reason: String| NodeError::Fetch {
        snapshot,
        peer: session.peer(),
        reason,
    };
    let list_start = Instant::now();
    let listed = session
        .want_snapshot(snapshot, MANIFEST_DEADLINE)
        .await
        .map_err(|e| fail(e.to_string()))?;
    log_transfer_phase(trace, "checkpoint_manifest_list", list_start);
    let ids = listed.ids().to_vec();
    let len = listed.byte_len();
    if let Some(room) = remaining {
        *room = room
            .checked_sub(len)
            .ok_or_else(|| fail("checkpoint exceeds the prefetch byte budget".into()))?;
    }
    // The ids are the peer's word until the joined bytes hash to the
    // snapshot id, so what they hold is bounded by the declared length.
    let fetch_start = Instant::now();
    fetch_chunks(turns, store, session, ids.clone(), false, Some(len), None).await?;
    log_transfer_phase(trace, "checkpoint_manifest_fetch", fetch_start);
    let decode_start = Instant::now();
    let peer = session.peer();
    let bytes = with_store(store, move |store| {
        let mut bytes = Vec::new();
        for id in ids {
            let chunk = store.objects().read(id).map_err(StoreError::from)?;
            // The fetch counted each new chunk once. One listed again, or
            // one this store already held, is counted here, so the join
            // never grows past the declared length.
            if (bytes.len() + chunk.len()) as u64 > len {
                return Err(past_declared(peer, len));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes)
    })
    .await?;
    if bytes.len() as u64 != len || SnapshotId::of(&bytes) != snapshot {
        return Err(fail(
            "the manifest bytes do not hash to the snapshot id".to_owned(),
        ));
    }
    let decoded = SnapshotManifest::decode(&bytes).map_err(|e| fail(e.to_string()))?;
    log_transfer_phase(trace, "checkpoint_manifest_decode", decode_start);
    Ok(decoded)
}

/// Fetches every chunk in `ids` the store lacks, in batches, asking again for what a failure left out.
///
/// `data` marks the fetch of a snapshot's data objects, where the
/// `mid_transfer` fault point sits. With `limit`, the fetch stops before
/// it stores a chunk that takes the bytes fetched past it.
async fn fetch_chunks(
    turns: Option<&Turns>,
    store: &Store,
    session: &Session,
    ids: Vec<ChunkId>,
    data: bool,
    limit: Option<u64>,
    mut timing: Option<&mut DataFetchTiming>,
) -> Result<u64, NodeError> {
    let lookup_start = timing.as_ref().map(|_| Instant::now());
    let lookup = with_store(store, move |store| {
        let mut missing = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for id in ids {
            if !seen.insert(id) {
                continue;
            }
            match store.objects().stored_len(id) {
                Ok(_) => {}
                Err(ObjectError::Missing { .. }) => missing.push(id),
                Err(e) => return Err(StoreError::from(e).into()),
            }
        }
        Ok(missing)
    })
    .await;
    if let Some((timing, start)) = timing.as_deref_mut().zip(lookup_start) {
        timing.lookup += start.elapsed();
    }
    let mut missing = lookup?;
    let mut first = data;
    let mut room = limit;
    while !missing.is_empty() {
        let rest = missing.split_off(missing.len().min(MAX_CHUNK_BATCH));
        let batch = std::mem::replace(&mut missing, rest);
        let mut wanted = batch;
        let mut attempt = 0;
        while !wanted.is_empty() {
            match fetch_batch(
                turns,
                store,
                session,
                wanted.clone(),
                &mut first,
                &mut room,
                timing.as_deref_mut(),
            )
            .await
            {
                Ok(()) => wanted.clear(),
                Err(BatchError::PastLimit) => {
                    return Err(past_declared(session.peer(), limit.unwrap_or_default()));
                }
                Err(BatchError::Retry(left, reason)) => {
                    attempt += 1;
                    if attempt > RETRIES {
                        return Err(NodeError::Peer {
                            peer: session.peer(),
                            reason: format!("chunks did not arrive: {reason}"),
                        });
                    }
                    tracing::info!(peer = %session.peer(), left = left.len(), %reason, "asking again for chunks");
                    wanted = left;
                }
            }
        }
    }
    Ok(limit.zip(room).map_or(0, |(limit, room)| limit - room))
}

/// The chunks `peer` listed for a manifest hold more than the `len` bytes it declared.
fn past_declared(peer: fabric_core::id::NodeId, len: u64) -> NodeError {
    NodeError::Peer {
        peer,
        reason: format!("its chunks hold more than the {len} bytes it declared"),
    }
}

/// Why a batch stopped.
enum BatchError {
    /// The ids that did not arrive, and why; they are asked for again.
    Retry(Vec<ChunkId>, String),
    /// A chunk would take the bytes fetched past the limit; nothing is asked again.
    PastLimit,
}

/// Fetches one batch, storing no chunk that does not fit in `room`, which
/// each stored chunk shrinks.
async fn fetch_batch(
    turns: Option<&Turns>,
    store: &Store,
    session: &Session,
    ids: Vec<ChunkId>,
    first: &mut bool,
    room: &mut Option<u64>,
    mut timing: Option<&mut DataFetchTiming>,
) -> Result<(), BatchError> {
    let retry = |ids: &[ChunkId], reason: String| BatchError::Retry(ids.to_vec(), reason);
    let batch = ChunkBatch::new(ids.clone()).map_err(|e| retry(&ids, e.to_string()))?;
    let open_start = timing.as_ref().map(|_| Instant::now());
    let opened = session.want_chunks(batch, CHUNK_IDLE).await;
    if let Some((timing, start)) = timing.as_deref_mut().zip(open_start) {
        timing.open += start.elapsed();
        timing.requests += 1;
    }
    let mut stream = opened.map_err(|e| retry(&ids, e.to_string()))?;
    loop {
        let read_start = timing
            .as_ref()
            .map(|_| (Instant::now(), stream.missing().next().is_none()));
        let next = stream.next().await;
        if let Some((timing, (start, marker_expected))) = timing.as_deref_mut().zip(read_start) {
            if marker_expected {
                timing.stream_end += start.elapsed();
            } else {
                timing.receive_verify += start.elapsed();
            }
        }
        match next {
            Ok(Some(chunk)) => {
                let len = chunk.bytes().len() as u64;
                let (id, frame) = chunk.into_stored();
                if let Some(timing) = timing.as_deref_mut() {
                    timing.chunks += 1;
                    timing.bytes += len;
                    timing.compressed_bytes += frame.len() as u64;
                }
                if room.is_some_and(|room| len > room) {
                    return Err(BatchError::PastLimit);
                }
                let persist_start = timing.as_ref().map(|_| Instant::now());
                let stored = with_store(store, move |store| {
                    Ok(store
                        .objects()
                        .put_stored(id, &frame)
                        .map_err(StoreError::from)?)
                })
                .await;
                if let Some((timing, start)) = timing.as_deref_mut().zip(persist_start) {
                    timing.persist += start.elapsed();
                }
                let reason = match stored {
                    Ok(stored) if stored.id == id => None,
                    Ok(stored) => Some(format!("chunk {id} stored as {}", stored.id)),
                    Err(e) => Some(e.to_string()),
                };
                if let Some(reason) = reason {
                    // The stream counts the chunk as arrived; it is not stored.
                    let mut left: Vec<ChunkId> = stream.missing().collect();
                    left.push(id);
                    return Err(BatchError::Retry(left, reason));
                }
                if let Some(turns) = turns {
                    turns.heard(session.peer());
                }
                if let Some(room) = room.as_mut() {
                    *room -= len;
                }
                if std::mem::take(first) {
                    faults::hit(Point::MidTransfer).await;
                }
            }
            Ok(None) => return Ok(()),
            Err(e) => return Err(BatchError::Retry(stream.missing().collect(), e.to_string())),
        }
    }
}

#[cfg(test)]
mod peer_bench;

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use fabric_core::BoxFuture;
    use fabric_core::id::{MoveId, NodeId, RecordHash};
    use fabric_core::lease::FencingToken;
    use fabric_core::moves::MoveOffer;
    use fabric_net::identity::NodeIdentity;
    use fabric_net::rpc::{JobFuture, ServeLimits, Service};
    use fabric_net::tcp::TcpTlsTransport;
    use fabric_net::tls::Trust;
    use fabric_net::transport::{Connection, Transport};
    use fabric_net::wire::{
        Appended, Facts, Fault, FaultText, KnownWriter, ManifestChunks, MoveRequested, MoveState,
        Offered, Pulled, RecordBytes, RecordPage, VersionText,
    };
    use fabric_store::objects::ChunkParams;

    use super::*;

    const DEADLINE: Duration = Duration::from_secs(5);

    #[derive(Debug)]
    struct Anyone;

    impl Trust for Anyone {
        fn is_paired(&self, _: NodeId) -> bool {
            true
        }
    }

    /// A peer whose manifest says it is 16 bytes long and lists chunks of
    /// 1 MiB each.
    struct Lying {
        store: Store,
        ids: Vec<ChunkId>,
    }

    fn not_here<T>() -> JobFuture<'static, T> {
        Box::pin(async { Err(Fault::Internal(FaultText::truncated("not in this test"))) })
    }

    impl Service for Lying {
        fn pull(&self, _: NodeId, _: FencingToken, _: Option<RecordHash>) -> JobFuture<'_, Pulled> {
            not_here()
        }

        fn append(&self, _: NodeId, _: FencingToken, _: RecordPage) -> JobFuture<'_, Appended> {
            not_here()
        }

        fn move_request(&self, _: NodeId, _: FencingToken) -> JobFuture<'_, MoveRequested> {
            not_here()
        }

        fn offer(&self, _: NodeId, _: FencingToken, _: MoveOffer) -> JobFuture<'_, Offered> {
            not_here()
        }

        fn move_status(&self, _: NodeId, _: FencingToken, _: MoveId) -> JobFuture<'_, MoveState> {
            not_here()
        }

        fn move_abort(&self, _: NodeId, _: FencingToken, _: MoveId) -> JobFuture<'_, RecordBytes> {
            not_here()
        }

        fn known_writer(&self, _: NodeId, _: FencingToken) -> JobFuture<'_, KnownWriter> {
            not_here()
        }

        fn manifest(
            &self,
            _: NodeId,
            _: SnapshotId,
        ) -> BoxFuture<'_, Result<ManifestChunks, Fault>> {
            let listed = ManifestChunks::new(16, self.ids.clone())
                .map_err(|e| Fault::Internal(FaultText::truncated(&e.to_string())));
            Box::pin(async move { listed })
        }

        fn chunk(&self, _: NodeId, id: ChunkId) -> BoxFuture<'_, Result<Vec<u8>, Fault>> {
            let stored = self
                .store
                .objects()
                .read_stored(id)
                .map_err(|e| Fault::Internal(FaultText::truncated(&e.to_string())));
            Box::pin(async move { stored })
        }

        fn facts(&self, _: NodeId) -> BoxFuture<'_, Result<Facts, Fault>> {
            Box::pin(async { Err(Fault::Internal(FaultText::truncated("not in this test"))) })
        }
    }

    /// A session with a paired peer that serves `source` and lists `ids`
    /// as the chunks of a 16-byte manifest.
    async fn ask_liar(source: Store, ids: Vec<ChunkId>) -> Session {
        let (liar, asker) = (
            NodeIdentity::generate().unwrap(),
            NodeIdentity::generate().unwrap(),
        );
        let (liar_id, asker_id) = (liar.node_id(), asker.node_id());
        let loopback: SocketAddr = ([127, 0, 0, 1], 0).into();
        let serving: Arc<dyn Transport> =
            Arc::new(TcpTlsTransport::bind(&liar, Arc::new(Anyone), loopback).unwrap());
        let addr = serving.local_addr().unwrap();
        let service = Arc::new(Lying { store: source, ids });
        tokio::spawn(async move {
            let connection: Arc<dyn Connection> = Arc::from(serving.accept().await.unwrap());
            let session = Session::accept(
                connection,
                liar_id,
                VersionText::new("test").unwrap(),
                DEADLINE,
            )
            .await
            .unwrap();
            session
                .serve(service, Arc::new(Anyone), &ServeLimits::new())
                .await
        });
        let dialing = TcpTlsTransport::bind(&asker, Arc::new(Anyone), loopback).unwrap();
        let connection = Arc::from(dialing.connect(liar_id, addr).await.unwrap());
        Session::connect(
            connection,
            asker_id,
            VersionText::new("test").unwrap(),
            DEADLINE,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn data_timing_counts_only_verified_objects_received_on_the_stream() {
        let dir = tempfile::tempdir().unwrap();
        let source = Store::create(&dir.path().join("source"), ChunkParams::DEFAULT).unwrap();
        let here = Store::create(&dir.path().join("here"), ChunkParams::DEFAULT).unwrap();
        let sent = b"only this object crosses the link";
        let id = source.objects().put(sent).unwrap().id;
        let frame = source.objects().read_stored(id).unwrap();
        let held = here.objects().put(b"already cached").unwrap().id;
        let session = ask_liar(source, vec![id]).await;
        let mut timing = DataFetchTiming::default();

        fetch_chunks(
            None,
            &here,
            &session,
            vec![id, id, held],
            true,
            None,
            Some(&mut timing),
        )
        .await
        .unwrap();

        assert_eq!(
            (timing.requests, timing.chunks, timing.bytes),
            (1, 1, sent.len() as u64)
        );
        assert_eq!(timing.compressed_bytes, frame.len() as u64);
        assert_eq!(here.objects().read_stored(id).unwrap(), frame);
        assert_eq!(here.objects().read(id).unwrap(), sent);
    }

    /// M2-19: one mutex covered the node's whole store, so a capture or a
    /// restore, which runs for as long as git and the files take, held
    /// every other store call for that long: a peer's chunk request, the
    /// check of a snapshot a move needs, another job's suspend. A short
    /// call now runs beside a long one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_short_store_call_runs_beside_a_long_one() {
        let (_dir, node) = crate::ops::tests::node();
        let (entered, inside) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let long = tokio::spawn({
            let node = Arc::clone(&node);
            async move {
                with_store(&node.store, move |_| {
                    entered.send(()).unwrap();
                    released.recv().unwrap();
                    Ok(())
                })
                .await
            }
        });
        tokio::task::spawn_blocking(move || inside.recv().unwrap())
            .await
            .unwrap();
        let unknown = SnapshotId::from_bytes([7; 32]);
        let short = tokio::time::timeout(DEADLINE, is_complete(&node.store, unknown)).await;
        release.send(()).unwrap();
        long.await.unwrap().unwrap();
        assert!(
            matches!(short, Ok(Ok(false))),
            "the short call waited for the long one: {short:?}"
        );
    }

    /// A paired peer that declares a manifest of 16 bytes and lists
    /// chunks of 1 MiB each must not get them stored: the fetch stops at
    /// the first byte past the declared length, before the store and the
    /// memory that joins the manifest fill up.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_manifest_whose_chunks_outgrow_its_length_is_cut_off() {
        let dir = tempfile::tempdir().unwrap();
        let source = Store::create(&dir.path().join("source"), ChunkParams::DEFAULT).unwrap();
        let ids: Vec<ChunkId> = (0..3_u8)
            .map(|n| source.objects().put(&vec![n; 1 << 20]).unwrap().id)
            .collect();
        let here = Store::create(&dir.path().join("here"), ChunkParams::DEFAULT).unwrap();
        let session = ask_liar(source, ids.clone()).await;

        let fetched = fetch_snapshot(
            &Turns::default(),
            &here,
            &session,
            SnapshotId::of(b"a snapshot"),
        )
        .await;
        assert!(fetched.is_err(), "{fetched:?}");
        let stored: Vec<&ChunkId> = ids
            .iter()
            .filter(|id| here.objects().stored_len(**id).is_ok())
            .collect();
        assert!(
            stored.is_empty(),
            "chunks past the declared length were stored: {stored:?}"
        );
    }

    /// The fetch counts a chunk against the declared length when it
    /// arrives, so a chunk the store already holds, listed sixteen times
    /// under a 16-byte manifest, costs the fetch nothing. Joining the
    /// manifest must count it each time it is listed and stop at the
    /// first byte past the length, before it reads the chunk again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_held_chunk_listed_again_and_again_is_cut_off_at_the_length() {
        let dir = tempfile::tempdir().unwrap();
        let source = Store::create(&dir.path().join("source"), ChunkParams::DEFAULT).unwrap();
        let held = source.objects().put(&vec![7; 1 << 20]).unwrap().id;
        let here = Store::create(&dir.path().join("here"), ChunkParams::DEFAULT).unwrap();
        here.objects().put(&vec![7; 1 << 20]).unwrap();
        let session = ask_liar(source, vec![held; 16]).await;

        let fetched = fetch_snapshot(
            &Turns::default(),
            &here,
            &session,
            SnapshotId::of(b"a snapshot"),
        )
        .await;
        assert!(
            matches!(
                &fetched,
                Err(NodeError::Peer { reason, .. }) if reason.contains("more than the 16 bytes")
            ),
            "{fetched:?}"
        );
    }
}
