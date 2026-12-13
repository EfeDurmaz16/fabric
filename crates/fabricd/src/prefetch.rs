//! Optional CAS prefetch between the authority and a designated Capsule spare.

use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, Instant};

use fabric_core::id::{NodeId, SnapshotId};
use fabric_core::managed::Attempt;
use fabric_net::wire::{Fault, FaultText};
use rustix::fs::{Mode, OFlags};
use tokio::sync::{Mutex, Semaphore};

use crate::error::NodeError;
use crate::node::Node;

const PREFETCH_DEADLINE: Duration = Duration::from_secs(5);
const PREFETCH_SEND_DEADLINE: Duration = Duration::from_secs(6);
const PREFETCH_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CONFIG_BYTES: u64 = 128;
const MAX_OUTGOING: usize = 4;

pub(crate) struct Receiver {
    authority: Option<NodeId>,
    fetching: Mutex<()>,
    offering: Semaphore,
}

impl Receiver {
    pub(crate) fn load(path: &Path) -> Result<Self, NodeError> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let authority = match rustix::fs::open(path, flags, Mode::empty()) {
            Ok(fd) => {
                let file = File::from(fd);
                let meta = file
                    .metadata()
                    .map_err(|error| NodeError::io(path, error))?;
                let invalid =
                    |msg| NodeError::io(path, io::Error::new(io::ErrorKind::InvalidData, msg));
                if !meta.is_file()
                    || meta.uid() != rustix::process::geteuid().as_raw()
                    || meta.mode() & 0o077 != 0
                {
                    return Err(invalid("expected an owner-only regular file"));
                }
                let mut text = String::new();
                file.take(MAX_CONFIG_BYTES + 1)
                    .read_to_string(&mut text)
                    .map_err(|error| NodeError::io(path, error))?;
                if text.len() as u64 > MAX_CONFIG_BYTES {
                    return Err(invalid(
                        "checkpoint prefetch configuration exceeds 128 bytes",
                    ));
                }
                let id = text.trim();
                Some(
                    id.parse::<NodeId>()
                        .ok()
                        .filter(|node| node.to_string() == id)
                        .ok_or_else(|| invalid("expected a canonical authority node id"))?,
                )
            }
            Err(rustix::io::Errno::NOENT) => None,
            Err(error) => return Err(NodeError::io(path, error.into())),
        };
        Ok(Self {
            authority,
            fetching: Mutex::new(()),
            offering: Semaphore::new(MAX_OUTGOING),
        })
    }

    pub(crate) async fn fetch(
        &self,
        node: &Node,
        peer: NodeId,
        snapshot: SnapshotId,
    ) -> Result<(), Fault> {
        let refused = |message| Fault::BadRequest(FaultText::truncated(message));
        if self.authority != Some(peer) || !node.peers.snapshot().is_paired(peer) {
            return Err(refused("checkpoint prefetch is not approved for this peer"));
        }
        let _slot = self
            .fetching
            .try_lock()
            .map_err(|_| refused("checkpoint prefetch already in progress"))?;
        let session = node
            .open_session(peer)
            .ok_or_else(|| refused("checkpoint prefetch needs an open authority session"))?;
        tokio::time::timeout(
            PREFETCH_DEADLINE,
            crate::transfer::fetch_bounded_snapshot(
                &node.store,
                &session,
                snapshot,
                PREFETCH_BYTES,
            ),
        )
        .await
        .map_err(|_| Fault::Deadline)?
        .map_err(|error| Fault::Internal(FaultText::truncated(&error.to_string())))
    }
}

/// Called only after an acknowledged cut is durable. A failure or late
/// cache fill has no bearing on the recovering generation's placement.
pub(crate) async fn offer(node: &Node, source: &Attempt, snapshot: SnapshotId) {
    let Some(pool) = node
        .capsule_pool
        .as_ref()
        .filter(|pool| pool.prefetch_checkpoints())
    else {
        return;
    };
    let Ok(_slot) = node.prefetch.offering.try_acquire() else {
        return;
    };
    let job = source.job;
    let attempt = source.id;
    let Ok(Some(state)) = node.authority.job(job).await else {
        return;
    };
    if !state
        .attempt(attempt)
        .is_some_and(|current| current.status.may_run())
        || state.job.generation != source.generation
        || !state
            .checkpoint(snapshot)
            .is_some_and(|checkpoint| checkpoint.attempt == attempt && checkpoint.ack.is_some())
    {
        return;
    }
    let Some(target) = crate::dispatch::prefetch_replacement(&state, source, pool) else {
        return;
    };
    if node.authority.empty_exclusion(target, &state.job).is_some()
        || !matches!(
            node.authority.runner_available_for(target, job).await,
            Ok(true)
        )
    {
        return;
    }
    let Some(session) = node.open_session(target) else {
        return;
    };
    let started = Instant::now();
    match session
        .warm_checkpoint(snapshot, PREFETCH_SEND_DEADLINE)
        .await
    {
        Ok(()) => {
            tracing::info!(%job, %attempt, %snapshot, %target, elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX), "recovery checkpoint prefetched");
        }
        Err(error) => {
            tracing::debug!(%job, %attempt, %snapshot, %target, %error, "recovery checkpoint prefetch skipped");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::Ordering;

    use fabric_core::id::JobId;
    use fabric_core::path::{AbsPath, RelPath};
    use fabric_core::snapshot::{Entry, EntryKind, HarnessState, Mode, Platform, SnapshotManifest};

    use crate::ops::tests::{node, node_at, paired};
    use crate::tool_env::ToolEnv;
    use crate::transfer::{fetch_bounded_snapshot, is_complete};

    use super::*;

    fn snapshot(authority: &Node, contents: &[u8]) -> SnapshotId {
        let chunk = authority.store.objects().put(contents).unwrap();
        authority
            .store
            .handle()
            .publish(&SnapshotManifest {
                job_id: JobId::from_bytes([1; 16]),
                root: AbsPath::parse("/workspace").unwrap(),
                root_meta: None,
                parent: None,
                created_at: 0,
                created_by: authority.id(),
                platform: Platform {
                    os: "linux".into(),
                    arch: "x86_64".into(),
                },
                git: None,
                files: vec![Entry {
                    rel_path: RelPath::parse("actual.txt").unwrap(),
                    kind: EntryKind::File {
                        size: contents.len() as u64,
                        chunks: vec![chunk.id],
                    },
                    mode: Mode::new(0o644).unwrap(),
                    mtime_ns: 0,
                }],
                harness_state: HarnessState::default(),
                env_spec: None,
                caches: Vec::new(),
                left_behind: Vec::new(),
            })
            .unwrap()
    }

    #[test]
    fn receive_policy_requires_an_owner_only_file_with_one_authority() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("checkpoint-prefetch-from");
        let id = NodeId::from_bytes([7; 32]);
        assert!(Receiver::load(&path).unwrap().authority.is_none());
        fs::write(&path, format!("{id}\n")).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o644)).unwrap();
        assert!(Receiver::load(&path).is_err());
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(Receiver::load(&path).unwrap().authority, Some(id));
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(Receiver::load(&link).is_err());
        fs::write(&path, format!("{id}\n{id}\n")).unwrap();
        assert!(Receiver::load(&path).is_err());
        fs::write(&path, format!("{id}{}", " ".repeat(128))).unwrap();
        assert!(Receiver::load(&path).is_err());
    }

    #[tokio::test]
    async fn a_paired_spare_prefetches_only_the_exact_checkpoint_with_a_budget() {
        let (_authority_dir, authority) = node();
        let (_closed_dir, closed) = node();
        let old = snapshot(&authority, b"first checkpoint");
        assert!(
            closed
                .prefetch
                .fetch(&closed, authority.id(), old)
                .await
                .is_err()
        );
        assert!(!is_complete(&closed.store, old).await.unwrap());

        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let state = root.join("state");
        fs::create_dir(&state).unwrap();
        fs::set_permissions(&state, Permissions::from_mode(0o700)).unwrap();
        let config = state.join("checkpoint-prefetch-from");
        fs::write(&config, format!("{}\n", authority.id())).unwrap();
        fs::set_permissions(&config, Permissions::from_mode(0o600)).unwrap();
        let spare = node_at(&root.join("home"), &state, ToolEnv::current());
        paired(&authority, &spare).await;
        let offer_session = authority.session(spare.id()).await.unwrap();
        assert!(
            spare
                .prefetch
                .fetch(&spare, closed.id(), old)
                .await
                .is_err()
        );
        offer_session
            .warm_checkpoint(old, PREFETCH_SEND_DEADLINE)
            .await
            .unwrap();
        assert!(is_complete(&spare.store, old).await.unwrap());

        let served = authority.served_bytes.load(Ordering::Relaxed);
        offer_session
            .warm_checkpoint(old, PREFETCH_SEND_DEADLINE)
            .await
            .unwrap();
        assert_eq!(authority.served_bytes.load(Ordering::Relaxed), served);

        let next_bytes = b"the second checkpoint contains a different file";
        let next = snapshot(&authority, next_bytes);
        let pull_session = spare.open_session(authority.id()).unwrap();
        let manifest_len = authority.store.handle().manifest_chunks(next).unwrap().0;
        assert!(
            fetch_bounded_snapshot(&spare.store, &pull_session, next, manifest_len + 1)
                .await
                .is_err()
        );
        assert!(!is_complete(&spare.store, next).await.unwrap());
        offer_session
            .warm_checkpoint(next, PREFETCH_SEND_DEADLINE)
            .await
            .unwrap();
        assert!(is_complete(&spare.store, next).await.unwrap());
        let data = spare
            .store
            .objects()
            .read(fabric_core::id::ChunkId::of(next_bytes))
            .unwrap();
        assert_eq!(data, next_bytes);
    }
}
