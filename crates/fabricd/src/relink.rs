//! A new connection to a machine that still runs jobs of this one.
//!
//! A machine that nobody can dial, such as one behind NAT, answers only
//! over the connection its authority opened. When that one ends, every job
//! there loses its snapshot fetch, its heartbeat and its result, and the
//! authority has no reason to call: it sent all its launches already.
//!
//! Invariant: while the journal holds an attempt that may still run on a
//! peer and no connection to that peer is open, one task here dials it.
//! With no such attempt nothing is dialed.

use std::sync::Arc;
use std::time::Duration;

use fabric_core::id::NodeId;
use fabric_net::rpc::Session;

use crate::node::{Node, lock};

/// The wait before the first dial, so a peer that takes connections and
/// drops them is not dialed without a pause.
const RELINK_MIN: Duration = Duration::from_millis(250);
/// The longest wait between two dials to a peer that does not answer.
const RELINK_MAX: Duration = Duration::from_secs(30);
/// How long a launch waits for its authority after their connection ended.
/// Its failure could not be reported any sooner without one.
pub(crate) const LINK_WAIT: Duration = Duration::from_secs(30);

impl Node {
    /// Dials `peer` until a connection is open, for as long as it runs jobs
    /// of this node. Called when a session with it ended.
    pub(crate) fn relink(self: &Arc<Self>, peer: NodeId) {
        if self.open_session(peer).is_some() || !lock(&self.relinking).insert(peer) {
            return;
        }
        let node = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut wait = RELINK_MIN;
            loop {
                tokio::time::sleep(wait).await;
                let Some(node) = node.upgrade() else { return };
                if node.open_session(peer).is_none() && node.runs_jobs_on(peer).await {
                    match node.session(peer).await {
                        Ok(_) => tracing::info!(%peer, "connected again to a peer that runs jobs"),
                        Err(error) => {
                            tracing::debug!(%peer, %error, "a peer that runs jobs does not answer");
                            wait = (wait * 2).min(RELINK_MAX);
                            continue;
                        }
                    }
                }
                lock(&node.relinking).remove(&peer);
                // A session that ended before the line above started no task.
                node.relink_if_lost(peer).await;
                return;
            }
        });
    }

    async fn relink_if_lost(self: &Arc<Self>, peer: NodeId) {
        if self.open_session(peer).is_none() && self.runs_jobs_on(peer).await {
            self.relink(peer);
        }
    }

    /// Whether this node can dial `peer` and granted it an attempt that may
    /// still run.
    async fn runs_jobs_on(&self, peer: NodeId) -> bool {
        let book = self.peers.snapshot();
        if book.get(peer).is_none_or(|entry| entry.addrs().is_empty()) {
            return false;
        }
        let blockers = self.authority.read_journal(move |journal| {
            Ok(journal.map_or(Ok(Vec::new()), |journal| journal.runner_blockers(peer))?)
        });
        blockers.await.is_ok_and(|running| !running.is_empty())
    }

    /// A session with `peer`, dialed or opened by it, within `patience`.
    pub(crate) async fn linked(
        self: &Arc<Self>,
        peer: NodeId,
        patience: Duration,
    ) -> Option<Arc<Session>> {
        let dialed = async {
            match self.session(peer).await {
                Ok(session) => session,
                Err(_) => std::future::pending().await,
            }
        };
        let opened = async {
            loop {
                let mut arrival = std::pin::pin!(self.arrivals.notified());
                arrival.as_mut().enable();
                if let Some(session) = self.open_session(peer) {
                    return session;
                }
                arrival.await;
            }
        };
        let either = async {
            tokio::select! {
                session = opened => session,
                session = dialed => session,
            }
        };
        tokio::time::timeout(patience, either).await.ok()
    }
}

#[cfg(test)]
mod tests {
    use fabric_core::harness::HarnessKind;
    use fabric_core::id::{JobId, SnapshotId};
    use fabric_core::managed::{
        AttemptId, AttemptStatus, Command, Envelope, ExitOutcome, Intent, JobPolicy, Observation,
        OperationKey, ResourceRef, RestartPolicy, SourceBinding,
    };
    use fabric_core::path::{AbsPath, RelPath};
    use fabric_core::snapshot::{Entry, EntryKind, HarnessState, Mode, Platform, SnapshotManifest};
    use tokio::time::{sleep, timeout};

    use super::*;
    use crate::ops::tests::node;
    use crate::runner::tests::request;
    use crate::transfer::is_complete;

    const LONG: Duration = Duration::from_mins(1);

    /// Serves both and pairs them so that only `first` can dial.
    fn paired_one_way(first: &Arc<Node>, second: &Arc<Node>) {
        tokio::spawn(Arc::clone(first).run());
        tokio::spawn(Arc::clone(second).run());
        let addr = second.local_addr().unwrap();
        let (one, two) = (first.id(), second.id());
        let known = first.peers.update(|book| book.pair(two, Some(addr.into())));
        known.unwrap();
        second.peers.update(|book| book.pair(one, None)).unwrap();
    }

    /// A job of `first` with an attempt granted to `on`.
    async fn granted(first: &Node, on: NodeId) -> AttemptId {
        let create = Envelope {
            key: OperationKey::parse("relink-create").unwrap(),
            job: None,
            expected: None,
            body: Command::CreateJob {
                intent: Intent {
                    goal: "relink".into(),
                    harness: HarnessKind::Codex,
                    acceptance: Vec::new(),
                },
                source: SourceBinding::Repository {
                    path: AbsPath::parse("/src/repo").unwrap(),
                },
                policy: JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly),
            },
        };
        first.authority.submit(create).await.unwrap();
        let state = first.authority.list().await.unwrap().remove(0);
        let start = Envelope {
            key: OperationKey::parse("relink-start").unwrap(),
            job: Some(state.job.id),
            expected: None,
            body: Command::StartAttempt {
                task: state.tasks[0].id,
                resource: ResourceRef::Node { node: on },
                initial_checkpoint: None,
            },
        };
        first.authority.submit(start).await.unwrap();
        let state = first.authority.list().await.unwrap().remove(0);
        assert_eq!(state.attempts[0].status, AttemptStatus::Granted);
        state.attempts[0].id
    }

    async fn lost(node: &Node, session: &Arc<Session>) {
        session.close();
        let gone = async {
            while node
                .open_session(session.peer())
                .is_some_and(|open| Arc::ptr_eq(&open, session))
            {
                sleep(Duration::from_millis(1)).await;
            }
        };
        timeout(LONG, gone).await.unwrap();
    }

    /// The second machine cannot dial, so only the first one can bring the
    /// connection back, each time it ends. Once the job there ended, the
    /// first machine lets it rest.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_lost_link_comes_back_only_while_the_peer_runs_a_job() {
        let (_a, first) = node();
        let (_b, second) = node();
        paired_one_way(&first, &second);
        let attempt = granted(&first, second.id()).await;
        for _ in 0..2 {
            let session = first.session(second.id()).await.unwrap();
            lost(&first, &session).await;
            timeout(LONG, first.linked_from_there(second.id()))
                .await
                .unwrap();
        }
        let state = first.authority.list().await.unwrap().remove(0);
        let (job, generation) = (state.job.id, state.attempts[0].generation);
        for observation in [
            Observation::Started {
                attempt,
                generation,
            },
            Observation::Exited {
                attempt,
                generation,
                outcome: ExitOutcome::Failed { code: Some(1) },
            },
        ] {
            let seen = first.authority.observe_authority(job, observation);
            seen.await.unwrap();
        }
        let session = first.open_session(second.id()).unwrap();
        lost(&first, &session).await;
        let back = timeout(RELINK_MIN * 8, first.linked_from_there(second.id()));
        assert!(back.await.is_err(), "it dialed a peer with no job");
        assert!(lock(&first.relinking).is_empty());
    }

    /// A peer that does not answer the first dial is dialed again.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_peer_that_does_not_answer_is_dialed_again() {
        let (_a, first) = node();
        let (_b, second) = node();
        paired_one_way(&first, &second);
        let peer = second.id();
        granted(&first, peer).await;
        let nobody = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let wrong = nobody.local_addr().unwrap();
        drop(nobody);
        let right = second.local_addr().unwrap();
        let known = first.peers.update(|book| {
            assert!(book.unpair(peer));
            book.pair(peer, Some(wrong.into()));
        });
        known.unwrap();
        assert!(first.session(peer).await.is_err());
        first.relink(peer);
        sleep(RELINK_MIN * 2).await;
        let known = first
            .peers
            .update(|book| book.pair(peer, Some(right.into())));
        known.unwrap();
        let back = first.linked_from_there(peer);
        timeout(LONG, back).await.unwrap();
    }

    /// Publishes a snapshot of `files` small files.
    fn publish(node: &Node, files: usize) -> SnapshotId {
        let files = (0..files)
            .map(|i| {
                let text = format!("file {i}\n");
                let chunk = node.store.objects().put(text.as_bytes()).unwrap();
                Entry {
                    rel_path: RelPath::parse(&format!("f{i:04}")).unwrap(),
                    kind: EntryKind::File {
                        size: text.len() as u64,
                        chunks: vec![chunk.id],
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
                git: None,
                files,
                harness_state: HarnessState::default(),
                env_spec: None,
                caches: Vec::new(),
                left_behind: Vec::new(),
            })
            .unwrap()
    }

    /// The connection ends in the middle of a launch's fetch, on a machine
    /// that cannot dial its authority. The authority dials again, and the
    /// launch goes on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_launch_goes_on_over_the_link_its_authority_opens_again() {
        let (_a, first) = node();
        let (_b, second) = node();
        paired_one_way(&first, &second);
        granted(&first, second.id()).await;
        let snapshot = publish(&first, 300);
        let manifest = first.store.manifest(snapshot).unwrap();
        let EntryKind::File { chunks, .. } = &manifest.files[0].kind else {
            panic!("not a file");
        };
        let session = first.session(second.id()).await.unwrap();
        session.ping(LONG).await.unwrap();
        let (from, launch) = (first.id(), request(1));
        let fetched = second.fetch_launch_base(Some(from), from, snapshot, &launch);
        let cut = async {
            while second.store.objects().stored_len(chunks[0]).is_err() {
                sleep(Duration::from_millis(1)).await;
            }
            assert!(!is_complete(&second.store, snapshot).await.unwrap());
            session.close();
        };
        let (fetched, ()) = timeout(LONG, async { tokio::join!(fetched, cut) })
            .await
            .unwrap();
        fetched.unwrap();
        assert!(is_complete(&second.store, snapshot).await.unwrap());
    }

    /// Only a lost link is waited for. What fails on one that works fails
    /// at once, and the link stays open for the calls of others.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_launch_that_fails_on_a_working_link_does_not_wait() {
        let (_a, first) = node();
        let (_b, second) = node();
        paired_one_way(&first, &second);
        let session = first.session(second.id()).await.unwrap();
        session.ping(LONG).await.unwrap();
        let (from, launch) = (first.id(), request(1));
        let absent = SnapshotId::of(b"no such snapshot");
        let fetched = second.fetch_launch_base(Some(from), from, absent, &launch);
        let failed = timeout(LINK_WAIT / 2, fetched).await.unwrap();
        assert!(failed.is_err());
        session.ping(LONG).await.unwrap();
    }

    impl Node {
        /// Waits for a session without dialing for one.
        async fn linked_from_there(&self, peer: NodeId) {
            while self.open_session(peer).is_none() {
                sleep(Duration::from_millis(1)).await;
            }
        }
    }
}
