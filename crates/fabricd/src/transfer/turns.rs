//! One fetch of a snapshot from a peer at a time.
//!
//! A batch gives one machine many jobs that start from one snapshot. Each
//! used to fetch it on its own, so the peer sent the same objects once per
//! job. Now one task fetches and the others wait for their turn.
//!
//! Invariant: a turn grants the right to look, never a result. Who gets one
//! asks the catalog whether the snapshot is here whole, and fetches what is
//! missing if it is not. So a fetch that failed, or was dropped, hands on
//! what it stored and not its error.
//!
//! Nobody waits for a peer that sends nothing: when no object came from it
//! for `PATIENCE`, a waiting task goes on without a turn and fetches on its
//! own.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use fabric_core::id::{NodeId, SnapshotId};
use tokio::sync::OwnedMutexGuard;
use tokio::time::{Instant, timeout_at};

use crate::node::lock;

/// How long a peer may send no object before the waiting tasks fetch too.
/// The largest object, 8 MiB, arrives within it at 5 Mbit/s.
const PATIENCE: Duration = Duration::from_secs(15);

type Gate = Arc<tokio::sync::Mutex<()>>;

/// The right to fetch one snapshot from one peer. Dropping it ends the turn.
pub(super) type Turn = OwnedMutexGuard<()>;

/// Who fetches what from whom. A node keeps one.
#[derive(Debug)]
pub struct Turns {
    /// By peer too, so a slow peer never holds up a fetch from a fast one.
    gates: Mutex<HashMap<(NodeId, SnapshotId), Gate>>,
    /// When each peer last sent an object that is now stored.
    heard: Mutex<HashMap<NodeId, Instant>>,
    patience: Duration,
}

impl Default for Turns {
    fn default() -> Self {
        Self {
            gates: Mutex::default(),
            heard: Mutex::default(),
            patience: PATIENCE,
        }
    }
}

impl Turns {
    /// Notes that an object from `peer` was stored.
    pub(super) fn heard(&self, peer: NodeId) {
        lock(&self.heard).insert(peer, Instant::now());
    }

    /// Waits until no other task fetches `snapshot` from `peer`. `None` if
    /// `peer` was silent for too long: the caller then fetches without a turn.
    ///
    /// A task may take the turn of a bundle base while it holds the one of
    /// the snapshot above it, never the other way round, and a manifest
    /// names its base by hash, so no two tasks can wait for each other.
    pub(super) async fn take(&self, peer: NodeId, snapshot: SnapshotId) -> Option<Turn> {
        let gate = {
            let mut gates = lock(&self.gates);
            // Every task that holds or awaits a turn has a clone.
            gates.retain(|_, gate| Arc::strong_count(gate) > 1);
            Arc::clone(gates.entry((peer, snapshot)).or_default())
        };
        let mut since = Instant::now();
        loop {
            let turn = timeout_at(since + self.patience, Arc::clone(&gate).lock_owned());
            if let Ok(turn) = turn.await {
                return Some(turn);
            }
            match lock(&self.heard).get(&peer) {
                Some(at) if *at > since => since = *at,
                _ => break,
            }
        }
        tracing::info!(%peer, %snapshot, "the peer went silent in another fetch of the snapshot");
        None
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::future::poll_fn;
    use std::os::unix::fs::PermissionsExt as _;
    use std::pin::{Pin, pin};
    use std::sync::atomic::Ordering;
    use std::task::Poll;

    use fabric_core::git::GitOid;
    use fabric_core::id::JobId;
    use fabric_core::managed::SourceBinding;
    use fabric_core::path::{AbsPath, RelPath};
    use fabric_core::snapshot::{
        Entry, EntryKind, GitHead, GitState, HarnessState, Mode, Platform, SnapshotManifest,
    };
    use fabric_net::rpc::Session;
    use tokio::task::JoinSet;
    use tokio::time::{sleep, timeout};

    use super::*;
    use crate::node::Node;
    use crate::ops::tests::{node, node_at, paired};
    use crate::runner::tests::request;
    use crate::tool_env::ToolEnv;
    use crate::transfer::{fetch_bounded_snapshot, fetch_snapshot, is_complete};

    const PEER: NodeId = NodeId::from_bytes([1; 32]);
    const SOON: Duration = Duration::from_millis(100);
    /// Ends a test that hangs. No test is about how long something takes.
    const HANG: Duration = Duration::from_mins(3);

    /// Nobody goes on without a turn here, so one that is not handed on
    /// hangs, however slow the machine is.
    fn patient() -> Arc<Turns> {
        Arc::new(Turns {
            patience: Duration::from_hours(1),
            ..Turns::default()
        })
    }

    fn snap(n: u8) -> SnapshotId {
        SnapshotId::from_bytes([n; 32])
    }

    /// Publishes a snapshot of `files` files, unlike those of any other `name`.
    fn publish(node: &Node, name: &str, files: usize, base: Option<SnapshotId>) -> SnapshotId {
        let oid = GitOid::parse(&"0".repeat(40)).unwrap();
        let files = (0..files)
            .map(|n| {
                let mut bytes = format!("{name} {n}\n").into_bytes();
                bytes.resize(8 << 10, b'.');
                Entry {
                    rel_path: RelPath::parse(&format!("{n:04}")).unwrap(),
                    kind: EntryKind::File {
                        size: bytes.len() as u64,
                        chunks: vec![node.store.objects().put(&bytes).unwrap().id],
                    },
                    mode: Mode::new(0o644).unwrap(),
                    mtime_ns: 0,
                }
            })
            .collect();
        node.store
            .handle()
            .publish(&SnapshotManifest {
                job_id: JobId::from_bytes([1; 16]),
                root: AbsPath::parse("/workspace").unwrap(),
                root_meta: None,
                parent: None,
                created_at: 0,
                created_by: node.id(),
                platform: Platform {
                    os: "linux".into(),
                    arch: "x86_64".into(),
                },
                git: Some(GitState {
                    bundle: Vec::new(),
                    bundle_base: base,
                    refs: Vec::new(),
                    symbolic_refs: Vec::new(),
                    head: GitHead::Branch("main".parse().unwrap()),
                    index_commit: oid.clone(),
                    worktree_commit: oid,
                    worktree_mtimes: Vec::new(),
                    worktree_modes: Vec::new(),
                    config: Vec::new(),
                    exclude: None,
                }),
                files,
                harness_state: HarnessState::default(),
                env_spec: None,
                caches: Vec::new(),
                left_behind: Vec::new(),
            })
            .unwrap()
    }

    /// Fetches each of `snapshots` in a task of its own, all at once, and
    /// returns the bytes `source` served for them.
    async fn fetch_all(
        source: &Node,
        here: &Arc<Node>,
        session: &Arc<Session>,
        snapshots: &[SnapshotId],
    ) -> u64 {
        let turns = patient();
        let before = source.served_bytes.load(Ordering::Relaxed);
        let mut tasks = JoinSet::new();
        for &snapshot in snapshots {
            let (turns, here) = (Arc::clone(&turns), Arc::clone(here));
            let session = Arc::clone(session);
            tasks.spawn(
                async move { fetch_snapshot(&turns, &here.store, &session, snapshot).await },
            );
        }
        while let Some(fetched) = timeout(HANG, tasks.join_next()).await.unwrap() {
            fetched.unwrap().unwrap();
        }
        for &snapshot in snapshots {
            assert!(is_complete(&here.store, snapshot).await.unwrap());
        }
        assert!(lock(&turns.heard).contains_key(&source.id()));
        source.served_bytes.load(Ordering::Relaxed) - before
    }

    /// Runs `fetch` until `here` stored the first data object of `snapshot`,
    /// and no further. The catalog row comes at least one step later.
    async fn begin<F: Future>(
        mut fetch: Pin<&mut F>,
        source: &Node,
        here: &Node,
        snapshot: SnapshotId,
    ) {
        let manifest = source.store.manifest(snapshot).unwrap();
        let EntryKind::File { chunks, .. } = &manifest.files[0].kind else {
            panic!("not a file");
        };
        poll_fn(|cx| {
            assert!(fetch.as_mut().poll(cx).is_pending(), "it ended too soon");
            match here.store.objects().stored_len(chunks[0]) {
                Ok(_) => Poll::Ready(()),
                Err(_) => Poll::Pending,
            }
        })
        .await;
        assert!(!is_complete(&here.store, snapshot).await.unwrap());
    }

    /// Waits until `tasks` tasks hold or await the turn of `snapshot`.
    async fn queued(turns: &Turns, peer: NodeId, snapshot: SnapshotId, tasks: usize) {
        let there = || {
            let gates = lock(&turns.gates);
            gates.get(&(peer, snapshot)).map_or(0, Arc::strong_count) > tasks
        };
        let all_there = async {
            while !there() {
                sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(HANG, all_there).await.unwrap();
    }

    /// Twenty jobs on one snapshot cost the peer what one costs.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_fetches_its_snapshot_once() {
        let (_a, source) = node();
        let (_b, alone) = node();
        let (_c, many) = node();
        paired(&source, &alone).await;
        paired(&source, &many).await;
        let snapshot = publish(&source, "batch", 200, None);
        let session = alone.session(source.id()).await.unwrap();
        let once = fetch_all(&source, &alone, &session, &[snapshot]).await;
        let session = many.session(source.id()).await.unwrap();
        let batch = fetch_all(&source, &many, &session, &[snapshot; 20]).await;
        assert_eq!(batch, once);
    }

    /// Two snapshots over one base take its turn from above, so neither
    /// waits for the other for ever and the base arrives once.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_shared_base_is_fetched_once() {
        let (_a, source) = node();
        let (_b, alone) = node();
        let (_c, both) = node();
        paired(&source, &alone).await;
        paired(&source, &both).await;
        let base = publish(&source, "base", 200, None);
        let left = publish(&source, "left", 1, Some(base));
        let right = publish(&source, "right", 1, Some(base));
        let session = alone.session(source.id()).await.unwrap();
        let mut once = fetch_all(&source, &alone, &session, &[left]).await;
        once += fetch_all(&source, &alone, &session, &[right]).await;
        let session = both.session(source.id()).await.unwrap();
        let snapshots = [left, right, base, right, left];
        let fetched = fetch_all(&source, &both, &session, &snapshots);
        let shared = fetched.await;
        assert_eq!(shared, once);
    }

    /// A fetch that is dropped hands its turn on, with what it stored.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_fetch_does_not_end_the_next_one() {
        let (_a, source) = node();
        let (_b, here) = node();
        paired(&source, &here).await;
        let turns = patient();
        let snapshot = publish(&source, "dropped", 400, None);
        let session = here.session(source.id()).await.unwrap();
        let mut waiting = JoinSet::new();
        {
            let dropped = pin!(fetch_snapshot(&turns, &here.store, &session, snapshot));
            begin(dropped, &source, &here, snapshot).await;
            for _ in 0..3 {
                let (turns, here) = (Arc::clone(&turns), Arc::clone(&here));
                let session = Arc::clone(&session);
                waiting.spawn(async move {
                    fetch_snapshot(&turns, &here.store, &session, snapshot).await
                });
            }
            queued(&turns, source.id(), snapshot, 4).await;
        }
        while let Some(fetched) = timeout(HANG, waiting.join_next()).await.unwrap() {
            fetched.unwrap().unwrap();
        }
        assert!(is_complete(&here.store, snapshot).await.unwrap());
    }

    /// A task that waited asks the catalog again before it asks the peer.
    /// A prefetch takes no turn, so it can end while another task has it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_snapshot_that_came_during_the_wait_is_not_asked_for_again() {
        let (_a, source) = node();
        let (_b, here) = node();
        paired(&source, &here).await;
        let turns = patient();
        let snapshot = publish(&source, "during", 4, None);
        let session = here.session(source.id()).await.unwrap();
        let held = turns.take(source.id(), snapshot).await;
        let waiting = fetch_snapshot(&turns, &here.store, &session, snapshot);
        tokio::pin!(waiting);
        assert!(timeout(SOON, &mut waiting).await.is_err());
        fetch_bounded_snapshot(&here.store, &session, snapshot, u64::MAX)
            .await
            .unwrap();
        session.close();
        drop(held);
        timeout(HANG, waiting).await.unwrap().unwrap();
    }

    /// The connection of one fetch closes in the middle. That fetch fails;
    /// the one that waits has another connection and must not fail with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_fetch_does_not_fail_the_next_one() {
        let (_a, source) = node();
        let (_b, here) = node();
        paired(&source, &here).await;
        let turns = patient();
        let snapshot = publish(&source, "failed", 400, None);
        let _opened = source.session(here.id()).await.unwrap();
        let first = loop {
            if let Some(session) = here.open_session(source.id()) {
                break session;
            }
            sleep(Duration::from_millis(1)).await;
        };
        let second = here.dial(source.id()).await.unwrap();
        let mut failing = pin!(fetch_snapshot(&turns, &here.store, &first, snapshot));
        begin(failing.as_mut(), &source, &here, snapshot).await;
        let (shared, node) = (Arc::clone(&turns), Arc::clone(&here));
        let next =
            tokio::spawn(
                async move { fetch_snapshot(&shared, &node.store, &second, snapshot).await },
            );
        queued(&turns, source.id(), snapshot, 2).await;
        first.close();
        // The rest of the files is in a batch it did not ask for yet.
        assert!(timeout(HANG, failing).await.unwrap().is_err());
        // It ended, so its turn is over.
        timeout(HANG, next).await.unwrap().unwrap().unwrap();
        assert!(is_complete(&here.store, snapshot).await.unwrap());
    }

    /// A launch gives its seed two seconds, also when it only waits there
    /// for another job's fetch. Then the authority serves it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_launch_that_waits_at_the_seed_goes_on_to_the_authority() {
        let (_a, authority) = node();
        let (_b, seed) = node();
        let snapshot = publish(&authority, "seeded", 4, None);
        let dir = tempfile::Builder::new()
            .prefix("fops")
            .tempdir_in("/tmp")
            .unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let state = root.join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, fs::Permissions::from_mode(0o700)).unwrap();
        let route = state.join("seed.toml");
        let (from, at) = (authority.id(), seed.id());
        fs::write(
            &route,
            format!("authority='{from}'\nseed='{at}'\nsnapshots=['{snapshot}']"),
        )
        .unwrap();
        fs::set_permissions(&route, fs::Permissions::from_mode(0o600)).unwrap();
        let here = node_at(&root.join("home"), &state, ToolEnv::current());
        paired(&authority, &here).await;
        paired(&seed, &here).await;
        let mut launch = request(1);
        launch.source = SourceBinding::Snapshot { snapshot };
        let held = here.turns.take(at, snapshot).await;
        let start = Instant::now();
        let fetched = here.fetch_launch_base(Some(from), from, snapshot, &launch);
        timeout(HANG, fetched).await.unwrap().unwrap();
        assert!(start.elapsed() > SOON, "it did not wait at the seed");
        drop(held);
    }

    /// The launches of a batch share one connection. When it ends in the
    /// middle, the launch that fetches and those that wait go on over a
    /// new one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_that_ends_fails_no_launch_of_a_batch() {
        let (_a, source) = node();
        let (_b, here) = node();
        paired(&source, &here).await;
        let snapshot = publish(&source, "cut", 400, None);
        let session = here.session(source.id()).await.unwrap();
        let from = source.id();
        let mut launch = request(1);
        launch.source = SourceBinding::Snapshot { snapshot };
        let mut first = pin!(here.fetch_launch_base(Some(from), from, snapshot, &launch));
        begin(first.as_mut(), &source, &here, snapshot).await;
        let mut waiting = JoinSet::new();
        for _ in 0..3 {
            let (here, launch) = (Arc::clone(&here), launch.clone());
            waiting.spawn(async move {
                here.fetch_launch_base(Some(from), from, snapshot, &launch)
                    .await
            });
        }
        queued(&here.turns, from, snapshot, 4).await;
        session.close();
        timeout(HANG, first).await.unwrap().unwrap();
        while let Some(fetched) = timeout(HANG, waiting.join_next()).await.unwrap() {
            fetched.unwrap().unwrap();
        }
    }

    /// While objects arrive the tasks wait. Once the peer is silent they
    /// all go on, though the one that has the turn never ends it.
    #[tokio::test(start_paused = true)]
    async fn nobody_waits_for_a_silent_peer() {
        let turns = Turns::default();
        let silent = turns.take(PEER, snap(1)).await;
        let waiting = async { tokio::join!(turns.take(PEER, snap(1)), turns.take(PEER, snap(1))) };
        tokio::pin!(waiting);
        for _ in 0..20 {
            turns.heard(PEER);
            assert!(timeout(PATIENCE / 2, &mut waiting).await.is_err());
        }
        let both = timeout(PATIENCE, waiting).await.unwrap();
        assert!(matches!(both, (None, None)));
        drop(silent);
    }

    /// Only the same snapshot of the same peer waits, and a turn that
    /// ended leaves nothing behind.
    #[tokio::test]
    async fn turns_are_apart_by_peer_and_by_snapshot_and_leave_nothing() {
        let turns = Turns::default();
        let held = turns.take(PEER, snap(0)).await;
        for n in 0..100 {
            let other = timeout(SOON, turns.take(NodeId::from_bytes([2; 32]), snap(n)));
            assert!(other.await.unwrap().is_some());
            let other = timeout(SOON, turns.take(PEER, snap(n + 1)));
            assert!(other.await.unwrap().is_some());
        }
        assert!(timeout(SOON, turns.take(PEER, snap(0))).await.is_err());
        drop(held);
        drop(turns.take(PEER, snap(0)).await);
        assert_eq!(lock(&turns.gates).len(), 1);
    }
}
