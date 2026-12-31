//! The real [`Capturer`] of the executor (ADR 0023, the launch path): the
//! harness task's checkpoint through its adapter's suspend path into the
//! store, the cut's capture of the attempt's root, and the node's facts.
//!
//! Invariant: what a cut captures leaves this node only as the job's
//! policy lets it: the store's ignore policy with the job's export
//! allowlist, nothing wider, so a path a secret pattern matches stays
//! here unless the job named it. A harness state goes into the snapshot
//! only as its adapter captured it, redacted, the way `job suspend`
//! captures it, and only from a stopped or provably held harness. With no session
//! to capture, or a harness still running, the snapshot holds the
//! workspace alone, and no native-session continuation is offered from it.
//! The cut that follows a harness checkpoint holds the same harness state,
//! so a continuation restores the session from the cut alone, and once
//! that cut is recorded the adapter's departure record is confirmed, as
//! `job suspend` confirms it after its snapshot is published (ADR 0015).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use fabric_core::BoxFuture;
use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId, SnapshotId};
use fabric_core::managed::{AttemptId, TaskId};
use fabric_core::path::{AbsPath, RelPath};
use fabric_core::session::SessionId;
use fabric_store::capture::{CaptureRequest, CarryKeys, UnmeasuredKeys, capture};
use fabric_store::policy::IgnorePolicy;
use fabric_store::store::Store;

use crate::executor::{Capturer, HarnessRun};
use crate::facts::FinalKeys;
use crate::node::lock;
use crate::transfer::with_store;

/// What the capturer knows of one attempt this node runs.
#[derive(Debug, Clone)]
pub(crate) struct Attempt {
    /// The job.
    pub job: JobId,
    /// The root its tasks run in.
    pub root: AbsPath,
    /// The harness of its primary task.
    pub harness: HarnessKind,
    /// The paths that may leave although a secret pattern matches them.
    pub export: Vec<RelPath>,
    /// The harness's session, once its adapter named it.
    pub session: Option<SessionId>,
}

/// The suspend path of a harness: its adapter's capture of a session's
/// state into a directory. The node wires the adapters; the tests a fake.
pub(crate) trait Suspend: Send + Sync {
    /// Captures `session`'s state for `attempt` into `out`, redacted.
    fn suspend<'a>(
        &'a self,
        attempt: &'a Attempt,
        session: &'a SessionId,
        out: &'a Path,
    ) -> BoxFuture<'a, Result<(), String>>;
    /// Confirms the departure of the state `suspend` captured into `dir`
    /// (ADR 0015); a capture that kept no departure record is not an error.
    fn confirm<'a>(
        &'a self,
        attempt: &'a Attempt,
        dir: &'a Path,
    ) -> BoxFuture<'a, Result<(), String>>;
}

/// The facts of this node a cut records, measured when it is taken.
pub(crate) trait Facts: Send + Sync {
    /// The facts, sorted by name.
    fn measure(&self) -> BoxFuture<'_, Vec<(String, String)>>;
}

/// The capturer the node wires into its executor.
pub(crate) struct NodeCapturer {
    store: Store,
    node: NodeId,
    /// Where a harness state is captured before it goes into the store.
    states: PathBuf,
    suspend: Mutex<Arc<dyn Suspend>>,
    facts: Mutex<Arc<dyn Facts>>,
    attempts: Mutex<BTreeMap<AttemptId, Attempt>>,
    /// The harness state each attempt's last harness checkpoint captured,
    /// held for the cut of the same quiescence.
    states_for_cut: Mutex<BTreeMap<AttemptId, PathBuf>>,
    /// The harness state each attempt's last cut carried, held until the
    /// cut is recorded and its departure confirmed.
    departing: Mutex<BTreeMap<AttemptId, PathBuf>>,
    /// The facts the last capture measured, which the cut then records.
    measured: Mutex<Vec<(String, String)>>,
}

impl std::fmt::Debug for NodeCapturer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "NodeCapturer({})", self.states.display())
    }
}

impl NodeCapturer {
    /// A capturer over `store` for `node`; harness states are staged under `states`.
    pub(crate) fn new(
        store: Store,
        node: NodeId,
        states: PathBuf,
        suspend: Arc<dyn Suspend>,
        facts: Arc<dyn Facts>,
    ) -> Self {
        NodeCapturer {
            store,
            node,
            states,
            suspend: Mutex::new(suspend),
            facts: Mutex::new(facts),
            attempts: Mutex::new(BTreeMap::new()),
            states_for_cut: Mutex::new(BTreeMap::new()),
            departing: Mutex::new(BTreeMap::new()),
            measured: Mutex::new(Vec::new()),
        }
    }

    /// Binds the suspend path and the facts once the node exists.
    pub(crate) fn bind(&self, suspend: Arc<dyn Suspend>, facts: Arc<dyn Facts>) {
        *lock(&self.suspend) = suspend;
        *lock(&self.facts) = facts;
    }

    /// Names the attempt's root and policy, before anything runs in it;
    /// `None` forgets it once it ended.
    pub(crate) fn set(&self, attempt: AttemptId, what: Option<Attempt>) {
        if let Some(what) = what {
            lock(&self.attempts).insert(attempt, what);
        } else {
            lock(&self.attempts).remove(&attempt);
            lock(&self.states_for_cut).remove(&attempt);
            lock(&self.departing).remove(&attempt);
        }
    }

    /// Records the harness's session once its adapter named it.
    pub(crate) fn set_session(&self, attempt: AttemptId, session: SessionId) {
        if let Some(what) = lock(&self.attempts).get_mut(&attempt) {
            what.session = Some(session);
        }
    }

    fn attempt(&self, attempt: AttemptId) -> Result<Attempt, String> {
        lock(&self.attempts)
            .get(&attempt)
            .cloned()
            .ok_or_else(|| format!("attempt {attempt} has no root on this node"))
    }

    /// Captures the attempt's root, and `state` as its harness state when
    /// given, into a published snapshot under the job's export allowlist.
    ///
    /// The snapshot of a `finished` job leaves out the folders that can be
    /// made again (`FinalKeys`); any other holds them all, since the job
    /// goes on from it.
    async fn snapshot(
        &self,
        what: &Attempt,
        state: Option<PathBuf>,
        finished: bool,
    ) -> Result<SnapshotId, String> {
        let facts = Arc::clone(&lock(&self.facts));
        *lock(&self.measured) = facts.measure().await;
        let root = PathBuf::from(what.root.as_str());
        let job = what.job;
        let node = self.node;
        let export = what.export.clone();
        with_store(&self.store, move |store| {
            let mut policy = IgnorePolicy::default();
            policy
                .load_fabricignore(&root)
                .map_err(|e| crate::error::NodeError::Task(e.to_string()))?;
            let last = finished.then(|| FinalKeys::of(&root, &export)).flatten();
            for path in export {
                policy.allow_export(path);
            }
            let capture_with = |keys: &dyn CarryKeys| {
                capture(
                    store,
                    &CaptureRequest {
                        root: &root,
                        job_id: job,
                        created_by: node,
                        created_at: crate::clock::now_ms(),
                        parent: None,
                        policy: &policy,
                        carry_keys: keys,
                        harness_state: state.as_deref(),
                        env_spec: None,
                        allow_large_untracked: false,
                    },
                )
                .map_err(|e| crate::error::NodeError::Task(e.to_string()))
            };
            if let Some(keys) = last {
                let mut captured = capture_with(&keys)?;
                if keys.hold_for(&mut captured.manifest) {
                    return Ok(store.publish(&captured.manifest)?);
                }
            }
            Ok(store.publish(&capture_with(&UnmeasuredKeys)?.manifest)?)
        })
        .await
        .map_err(|e| e.to_string())
    }

    /// The capture of a cut, of a job that `finished` or goes on.
    async fn capture_cut(&self, attempt: AttemptId, finished: bool) -> Result<SnapshotId, String> {
        let what = self.attempt(attempt)?;
        // The cut carries the harness state the quiescence before it
        // captured, once: a later cut without a checkpoint carries none.
        let state = lock(&self.states_for_cut).remove(&attempt);
        let snapshot = self.snapshot(&what, state.clone(), finished).await?;
        let mut departing = lock(&self.departing);
        match state {
            Some(dir) => departing.insert(attempt, dir),
            None => departing.remove(&attempt),
        };
        Ok(snapshot)
    }
}

impl Capturer for NodeCapturer {
    fn checkpoint_harness(
        &self,
        attempt: AttemptId,
        _task: TaskId,
        run: HarnessRun,
    ) -> BoxFuture<'_, Result<SnapshotId, String>> {
        Box::pin(async move {
            let what = self.attempt(attempt)?;
            let (Some(session), HarnessRun::Stopped) = (what.session.clone(), run) else {
                // No session to carry, or a harness that still holds it:
                // the workspace is what the turn left.
                lock(&self.states_for_cut).remove(&attempt);
                return self.snapshot(&what, None, false).await;
            };
            let out = self.states.join(attempt.to_string());
            std::fs::create_dir_all(&out).map_err(|e| format!("{}: {e}", out.display()))?;
            let suspend = Arc::clone(&lock(&self.suspend));
            suspend.suspend(&what, &session, &out).await?;
            let snapshot = self.snapshot(&what, Some(out.clone()), false).await?;
            lock(&self.states_for_cut).insert(attempt, out);
            Ok(snapshot)
        })
    }

    fn held_native(&self, attempt: AttemptId) -> BoxFuture<'_, Result<SnapshotId, String>> {
        Box::pin(async move {
            let what = self.attempt(attempt)?;
            let session = what.session.as_ref().ok_or("no native session")?;
            let out = self.states.join(attempt.to_string());
            std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
            let adapter = Arc::clone(&lock(&self.suspend));
            // Keep native writer locks and open-file checks in force even
            // when the process group has been suspended.
            adapter.suspend(&what, session, &out).await?;
            let native =
                fabric_harness::manifest::StateManifest::read(&out).map_err(|e| e.to_string())?;
            if native.session() != session
                || native.kind() != &what.harness
                || native.files().is_empty()
            {
                return Err("native session does not match the running attempt".into());
            }
            let id = self.snapshot(&what, Some(out.clone()), false).await?;
            with_store(&self.store, move |store| {
                let manifest = store.manifest(id)?;
                if manifest.harness_state.entries.is_empty() {
                    return Err(crate::error::NodeError::Task(
                        "checkpoint omitted native state".into(),
                    ));
                }
                for chunk in Store::data_chunks(&manifest) {
                    store
                        .objects()
                        .read(chunk)
                        .map_err(fabric_store::store::StoreError::from)?;
                }
                Ok(())
            })
            .await
            .map_err(|e| e.to_string())?;
            lock(&self.departing).insert(attempt, out);
            Ok(id)
        })
    }

    fn capture(&self, attempt: AttemptId) -> BoxFuture<'_, Result<SnapshotId, String>> {
        Box::pin(self.capture_cut(attempt, false))
    }

    fn capture_finished(&self, attempt: AttemptId) -> BoxFuture<'_, Result<SnapshotId, String>> {
        Box::pin(self.capture_cut(attempt, true))
    }

    fn confirm_departure(&self, attempt: AttemptId) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let Some(dir) = lock(&self.departing).remove(&attempt) else {
                return Ok(());
            };
            let what = self.attempt(attempt)?;
            let suspend = Arc::clone(&lock(&self.suspend));
            suspend.confirm(&what, &dir).await
        })
    }

    fn facts(&self) -> Vec<(String, String)> {
        lock(&self.measured).clone()
    }
}

#[cfg(test)]
mod tests {
    use fabric_core::snapshot::{CarryState, Remake};

    use super::*;

    struct FakeSuspend {
        asked: Mutex<Vec<SessionId>>,
        confirmed: Mutex<Vec<PathBuf>>,
    }

    impl Suspend for FakeSuspend {
        fn suspend<'a>(
            &'a self,
            attempt: &'a Attempt,
            session: &'a SessionId,
            out: &'a Path,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                lock(&self.asked).push(session.clone());
                std::fs::write(out.join("transcript.jsonl"), b"{\"turn\":1}\n")
                    .map_err(|e| e.to_string())?;
                // What `held_native` asks of a state before it counts.
                let state = serde_json::json!({
                    "format": 1,
                    "kind": attempt.harness,
                    "session": session,
                    "root": attempt.root,
                    "home": attempt.root,
                    "harness_version": null,
                    "captured_at_ms": 1,
                    "files": [{
                        "rel_path": "home/transcript.jsonl",
                        "content": "JsonLines",
                        "mutability": "AppendOnly",
                        "size": 11,
                        "blake3": "0".repeat(64),
                    }],
                    "redactions": [],
                });
                std::fs::write(out.join("manifest.json"), state.to_string())
                    .map_err(|e| e.to_string())
            })
        }

        fn confirm<'a>(
            &'a self,
            _attempt: &'a Attempt,
            dir: &'a Path,
        ) -> BoxFuture<'a, Result<(), String>> {
            Box::pin(async move {
                lock(&self.confirmed).push(dir.to_owned());
                Ok(())
            })
        }
    }

    struct FixedFacts;

    impl Facts for FixedFacts {
        fn measure(&self) -> BoxFuture<'_, Vec<(String, String)>> {
            Box::pin(async { vec![("os".to_owned(), "test".to_owned())] })
        }
    }

    struct Bench {
        _dir: tempfile::TempDir,
        root: PathBuf,
        store: Store,
        capturer: NodeCapturer,
        suspend: Arc<FakeSuspend>,
    }

    fn bench(export: Vec<RelPath>, session: Option<SessionId>) -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), b"fn main() {}\n").unwrap();
        std::fs::write(root.join(".env"), b"TOKEN=not-for-export\n").unwrap();
        let store = Store::create(
            &dir.path().join("store"),
            fabric_store::objects::ChunkParams::DEFAULT,
        )
        .unwrap();
        let suspend = Arc::new(FakeSuspend {
            asked: Mutex::new(Vec::new()),
            confirmed: Mutex::new(Vec::new()),
        });
        let capturer = NodeCapturer::new(
            store.handle(),
            NodeId::from_bytes([3; 32]),
            dir.path().join("states"),
            suspend.clone(),
            Arc::new(FixedFacts),
        );
        capturer.set(
            AttemptId::from_bytes([7; 16]),
            Some(Attempt {
                job: JobId::from_bytes([1; 16]),
                root: AbsPath::parse(root.to_str().unwrap()).unwrap(),
                harness: HarnessKind::Codex,
                export,
                session,
            }),
        );
        Bench {
            _dir: dir,
            root,
            store,
            capturer,
            suspend,
        }
    }

    fn paths(store: &Store, snapshot: SnapshotId) -> Vec<String> {
        store
            .manifest(snapshot)
            .unwrap()
            .files
            .iter()
            .map(|entry| entry.rel_path.as_str().to_owned())
            .collect()
    }

    #[tokio::test]
    async fn a_harness_checkpoint_goes_through_the_suspend_path() {
        let session = SessionId::parse("019f233e-bb33-7342-85fa-f2d33b14368a").unwrap();
        let b = bench(Vec::new(), Some(session.clone()));
        let attempt = AttemptId::from_bytes([7; 16]);
        let snapshot = b
            .capturer
            .checkpoint_harness(attempt, TaskId::from_bytes([9; 16]), HarnessRun::Stopped)
            .await
            .unwrap();
        assert_eq!(
            *lock(&b.suspend.asked),
            vec![session],
            "the adapter's capture ran"
        );
        let manifest = b.store.manifest(snapshot).unwrap();
        assert!(
            !manifest.harness_state.entries.is_empty(),
            "the snapshot holds the harness state the suspend path captured"
        );
        assert!(paths(&b.store, snapshot).contains(&"src/main.rs".to_owned()));
        assert_eq!(
            b.capturer.facts(),
            vec![("os".to_owned(), "test".to_owned())]
        );
        assert!(b.root.join("src/main.rs").exists(), "the root is untouched");

        // No session named yet: the workspace alone, and no suspend asked.
        let b = bench(Vec::new(), None);
        let snapshot = b
            .capturer
            .checkpoint_harness(attempt, TaskId::from_bytes([9; 16]), HarnessRun::Stopped)
            .await
            .unwrap();
        assert!(lock(&b.suspend.asked).is_empty());
        assert!(
            b.store
                .manifest(snapshot)
                .unwrap()
                .harness_state
                .entries
                .is_empty()
        );
        // An attempt this capturer was never told of has nothing to capture.
        assert!(
            b.capturer
                .capture(AttemptId::from_bytes([8; 16]))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_capture_honours_the_export_allowlist() {
        let attempt = AttemptId::from_bytes([7; 16]);
        let b = bench(Vec::new(), None);
        let snapshot = b.capturer.capture(attempt).await.unwrap();
        let held = paths(&b.store, snapshot);
        assert!(held.contains(&"src/main.rs".to_owned()), "{held:?}");
        assert!(
            !held.contains(&".env".to_owned()),
            "a secret stays here: {held:?}"
        );

        let b = bench(vec![RelPath::parse(".env").unwrap()], None);
        let snapshot = b.capturer.capture(attempt).await.unwrap();
        let held = paths(&b.store, snapshot);
        assert!(
            held.contains(&".env".to_owned()),
            "the job allowed it: {held:?}"
        );
    }

    /// Writes `files` of `(path, text)` under `root`, with their directories.
    fn write_all(root: &Path, files: &[(&str, &str)]) {
        for (path, text) in files {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
    }

    /// The rows of `snapshot` as `(path, travelled, what makes it again)`.
    fn rows(store: &Store, snapshot: SnapshotId) -> Vec<(String, bool, &'static str)> {
        let manifest = store.manifest(snapshot).unwrap();
        manifest
            .caches
            .iter()
            .map(|row| {
                (
                    row.path.as_str().to_owned(),
                    row.carry != CarryState::NotCarried,
                    match &row.remake {
                        Remake::Setup { .. } => "setup",
                        Remake::NextBuild => "next build",
                        Remake::Nothing => "nothing",
                    },
                )
            })
            .collect()
    }

    /// A workspace whose install and build can be run again, with output in
    /// `dist` that detection has no rule for.
    const REBUILDABLE: &[(&str, &str)] = &[
        ("package.json", "{\"name\":\"app\"}\n"),
        ("package-lock.json", "{}\n"),
        ("node_modules/pkg/index.js", "1;\n"),
        ("Cargo.toml", "[package]\nname = \"app\"\n"),
        (
            "target/CACHEDIR.TAG",
            "Signature: 8a477f597d28d172789f06886806bc55\n",
        ),
        ("target/debug/app", "app\n"),
        ("dist/app.js", "1;\n"),
    ];

    /// Only the capture of a finished job leaves out what can be made
    /// again. Every capture a job goes on from holds the folders: a
    /// checkpoint with the harness stopped, with none to stop and with it
    /// running, a native session captured under a hold, and any other cut.
    #[tokio::test]
    async fn only_a_finished_job_leaves_out_what_can_be_made_again() {
        let session = SessionId::parse("019f233e-bb33-7342-85fa-f2d33b14368a").unwrap();
        let attempt = AttemptId::from_bytes([7; 16]);
        let task = TaskId::from_bytes([9; 16]);
        let b = bench(Vec::new(), Some(session));
        write_all(&b.root, REBUILDABLE);
        let c = &b.capturer;
        let whole = [
            c.checkpoint_harness(attempt, task, HarnessRun::Stopped)
                .await,
            c.checkpoint_harness(attempt, task, HarnessRun::Running)
                .await,
            c.held_native(attempt).await,
            c.capture(attempt).await,
        ];
        for (at, snapshot) in whole.into_iter().enumerate() {
            let snapshot = snapshot.unwrap();
            assert_eq!(
                rows(&b.store, snapshot),
                [
                    ("dist".to_owned(), true, "nothing"),
                    ("node_modules".to_owned(), true, "nothing"),
                    ("target".to_owned(), true, "nothing"),
                ],
                "capture {at}"
            );
            let held = paths(&b.store, snapshot);
            for path in ["node_modules/pkg/index.js", "target/debug/app"] {
                assert!(held.contains(&path.to_owned()), "capture {at}: {held:?}");
            }
        }

        let snapshot = c.capture_finished(attempt).await.unwrap();
        assert_eq!(
            rows(&b.store, snapshot),
            [
                ("dist".to_owned(), true, "nothing"),
                ("node_modules".to_owned(), false, "setup"),
                ("target".to_owned(), false, "next build"),
            ]
        );
        assert_eq!(
            paths(&b.store, snapshot),
            [
                "Cargo.toml",
                "dist",
                "dist/app.js",
                "package-lock.json",
                "package.json",
                "src",
                "src/main.rs"
            ]
        );
    }

    /// A folder whose bytes nothing is known to make again, or that only
    /// has the name of one that can be, is stored by a finished job too.
    #[tokio::test]
    async fn a_finished_job_stores_every_folder_in_doubt() {
        /// Why the folder is in doubt, the files, and the one that must be kept.
        type Case = (
            &'static str,
            &'static [(&'static str, &'static str)],
            &'static str,
        );
        let attempt = AttemptId::from_bytes([7; 16]);
        let cases: &[Case] = &[
            (
                "no lockfile",
                &[("package.json", "{}\n"), ("node_modules/a.js", "1;\n")],
                "node_modules/a.js",
            ),
            (
                "two lockfiles, so detection fails",
                &[
                    ("package.json", "{}\n"),
                    ("package-lock.json", "{}\n"),
                    ("yarn.lock", "\n"),
                    ("node_modules/a.js", "1;\n"),
                ],
                "node_modules/a.js",
            ),
            (
                "a target cargo did not make",
                &[("Cargo.toml", ""), ("target/customers.csv", "a,b\n")],
                "target/customers.csv",
            ),
            (
                "build output detection has no rule for",
                &[
                    ("package.json", "{}\n"),
                    ("package-lock.json", "{}\n"),
                    ("dist/app.js", "1;\n"),
                ],
                "dist/app.js",
            ),
            (
                "a cache only the user declared",
                &[
                    (
                        ".fabric/env.toml",
                        "[[cache]]\npath = \".venv\"\nclass = \"deps\"\n[[setup]]\nprogram = \"make\"\nargs = [\"deps\"]\n",
                    ),
                    (".venv/pyvenv.cfg", "home = /opt/py\n"),
                ],
                ".venv/pyvenv.cfg",
            ),
            (
                "the lockfile stays on this node",
                &[
                    (".fabricignore", "package-lock.json\n"),
                    ("package.json", "{}\n"),
                    ("package-lock.json", "{}\n"),
                    ("node_modules/a.js", "1;\n"),
                ],
                "node_modules/a.js",
            ),
            (
                "the job's export list names a file in it",
                &[
                    ("package.json", "{}\n"),
                    ("package-lock.json", "{}\n"),
                    ("node_modules/.env", "MODE=test\n"),
                    ("node_modules/a.js", "1;\n"),
                ],
                "node_modules/a.js",
            ),
        ];
        for (why, files, kept) in cases {
            let export = files
                .iter()
                .filter(|(path, _)| *path == "node_modules/.env")
                .map(|(path, _)| RelPath::parse(path).unwrap())
                .collect();
            let b = bench(export, None);
            write_all(&b.root, files);
            let as_before = b.capturer.capture(attempt).await.unwrap();
            let snapshot = b.capturer.capture_finished(attempt).await.unwrap();
            assert!(
                paths(&b.store, snapshot).contains(&(*kept).to_owned()),
                "{why}"
            );
            let (finished, before) = (
                b.store.manifest(snapshot).unwrap(),
                b.store.manifest(as_before).unwrap(),
            );
            assert_eq!(finished.files, before.files, "{why}");
            assert_eq!(finished.caches, before.caches, "{why}");
        }
        // A link is the user's own; what it leads to is not the job's.
        let b = bench(Vec::new(), None);
        write_all(
            &b.root,
            &[("package.json", "{}\n"), ("package-lock.json", "{}\n")],
        );
        std::os::unix::fs::symlink("/opt/shared", b.root.join("node_modules")).unwrap();
        let snapshot = b.capturer.capture_finished(attempt).await.unwrap();
        assert!(paths(&b.store, snapshot).contains(&"node_modules".to_owned()));
    }

    /// The cut of a quiescence that checkpointed the harness holds the
    /// state that checkpoint captured, so a target with the same layout
    /// can restore the session from the cut alone; the next cut, with no
    /// checkpoint before it, holds none of that stale state.
    #[tokio::test]
    async fn a_cut_after_a_harness_checkpoint_holds_its_state() {
        let session = SessionId::parse("019f233e-bb33-7342-85fa-f2d33b14368a").unwrap();
        let b = bench(Vec::new(), Some(session));
        let attempt = AttemptId::from_bytes([7; 16]);
        b.capturer
            .checkpoint_harness(attempt, TaskId::from_bytes([9; 16]), HarnessRun::Stopped)
            .await
            .unwrap();
        let cut = b.capturer.capture(attempt).await.unwrap();
        let manifest = b.store.manifest(cut).unwrap();
        assert!(
            !manifest.harness_state.entries.is_empty(),
            "the cut holds the harness state"
        );
        assert!(paths(&b.store, cut).contains(&"src/main.rs".to_owned()));
        let next = b.capturer.capture(attempt).await.unwrap();
        assert!(
            b.store
                .manifest(next)
                .unwrap()
                .harness_state
                .entries
                .is_empty(),
            "a state is carried by the one cut it was taken for"
        );
    }

    /// A Claude session that leaves this node by a recorded cut, runs on
    /// a node with the same layout, rewrites its project memory there and
    /// comes back: the cut confirmed its departure record, so the restore
    /// here takes the rewrite instead of refusing it as divergence.
    #[tokio::test]
    async fn a_recorded_cut_confirms_its_departure_so_a_rewritten_session_comes_back() {
        use fabric_harness::Harness;

        const SID: &str = "7a1f2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d";
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap().join("home");
        let work = home.join("w");
        std::fs::create_dir_all(&work).unwrap();
        let key: String = work
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let project = home.join(".claude/projects").join(&key);
        std::fs::create_dir_all(project.join("memory")).unwrap();
        std::fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        std::fs::write(
            project.join(format!("{SID}.jsonl")),
            format!(
                "{{\"type\":\"user\",\"cwd\":\"{}\",\"sessionId\":\"{SID}\",\"message\":{{\"role\":\"user\",\"content\":\"hi\"}}}}\n",
                work.display()
            ),
        )
        .unwrap();
        let memory = project.join("memory/MEMORY.md");
        std::fs::write(&memory, "# memory\n").unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        crate::fake_tool::write(
            &bin.join("claude"),
            "#!/bin/sh\n[ \"$1\" = --version ] && echo \"2.1.294 (Claude Code)\"\nexit 0\n",
        );
        let home_abs = AbsPath::parse(home.to_str().unwrap()).unwrap();
        let adapter = {
            let home = home_abs.clone();
            let path = bin.clone().into_os_string();
            move || fabric_harness::claude::ClaudeCode::new(home.clone(), path.clone())
        };
        let store = Store::create(
            &dir.path().join("store"),
            fabric_store::objects::ChunkParams::DEFAULT,
        )
        .unwrap();
        let built = adapter.clone();
        let capturer = NodeCapturer::new(
            store.handle(),
            NodeId::from_bytes([3; 32]),
            dir.path().join("states"),
            Arc::new(crate::runner::AdapterSuspend::with(move |_| {
                Ok(Box::new(built()) as Box<dyn fabric_harness::Harness>)
            })),
            Arc::new(FixedFacts),
        );
        let attempt = AttemptId::from_bytes([7; 16]);
        capturer.set(
            attempt,
            Some(Attempt {
                job: JobId::from_bytes([1; 16]),
                root: AbsPath::parse(work.to_str().unwrap()).unwrap(),
                harness: HarnessKind::ClaudeCode,
                export: Vec::new(),
                session: Some(SessionId::parse(SID).unwrap()),
            }),
        );
        capturer
            .checkpoint_harness(attempt, TaskId::from_bytes([9; 16]), HarnessRun::Stopped)
            .await
            .unwrap();
        capturer.capture(attempt).await.unwrap();
        // The authority recorded the cut.
        capturer.confirm_departure(attempt).await.unwrap();
        let sent = dir.path().join("states").join(attempt.to_string());

        // On the other node: the same home and root, and none of this
        // node's Claude state or departure records.
        let aside = dir.path().join("here");
        std::fs::create_dir_all(&aside).unwrap();
        for kept in [".claude", ".fabric"] {
            std::fs::rename(home.join(kept), aside.join(kept)).unwrap();
        }
        std::fs::create_dir_all(home.join(".claude/sessions")).unwrap();
        let there = adapter();
        there.restore(&work, &sent).await.unwrap();
        std::fs::write(&memory, "# rewritten there\n").unwrap();
        let back = dir.path().join("back");
        std::fs::create_dir_all(&back).unwrap();
        let manifest = there
            .capture(&work, &SessionId::parse(SID).unwrap(), &back)
            .await
            .unwrap();
        there.confirm_departure(&manifest).await.unwrap();
        for kept in [".claude", ".fabric"] {
            std::fs::remove_dir_all(home.join(kept)).unwrap();
            std::fs::rename(aside.join(kept), home.join(kept)).unwrap();
        }

        adapter().restore(&work, &back).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&memory).unwrap(),
            "# rewritten there\n",
            "the rewrite made away comes back over the copy this node left"
        );
    }
}
