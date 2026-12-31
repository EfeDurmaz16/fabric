//! Optional, exact routing for a runner's first fetch of an approved base.
//! Pairing is still the trust boundary. A seed never chooses the digest.
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fabric_core::id::{NodeId, SnapshotId};
use fabric_core::managed::launch::LaunchRequest;
use fabric_core::managed::{Generation, GrantToken, SourceBinding};
use fabric_net::rpc::Session;
use rustix::fs::{Mode, OFlags};
use serde::Deserialize;

use crate::error::NodeError;
use crate::node::Node;
use crate::ops::SHORT_DEADLINE;
use crate::relink::LINK_WAIT;
use crate::transfer::{fetch_recovery_snapshot, fetch_snapshot, log_transfer_phase};

const MAX_BYTES: u64 = 64 * 1024;
const SEED_BUDGET: Duration = Duration::from_secs(2);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    authority: String,
    seed: String,
    snapshots: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct Route {
    authority: NodeId,
    seed: NodeId,
    snapshots: BTreeSet<SnapshotId>,
}

impl Route {
    pub(crate) fn load(path: &Path) -> Result<Option<Self>, NodeError> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd = match rustix::fs::open(path, flags, Mode::empty()) {
            Ok(fd) => fd,
            Err(rustix::io::Errno::NOENT) => return Ok(None),
            Err(e) => return Err(NodeError::io(path, e.into())),
        };
        let file = File::from(fd);
        let meta = file.metadata().map_err(|e| NodeError::io(path, e))?;
        let invalid = |msg| NodeError::io(path, io::Error::new(io::ErrorKind::InvalidData, msg));
        if !meta.is_file()
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o077 != 0
        {
            return Err(invalid("expected an owner-only regular file"));
        }
        let mut text = String::new();
        file.take(MAX_BYTES + 1)
            .read_to_string(&mut text)
            .map_err(|e| NodeError::io(path, e))?;
        if text.len() as u64 > MAX_BYTES {
            return Err(invalid("seed config exceeds 64 KiB"));
        }
        let config: Config = toml::from_str(&text).map_err(|_| invalid("invalid seed config"))?;
        let parse = |s: &str| {
            s.parse::<NodeId>()
                .ok()
                .filter(|n| n.to_string() == s)
                .ok_or_else(|| invalid("expected a canonical node id"))
        };
        let authority = parse(&config.authority)?;
        let seed = parse(&config.seed)?;
        if authority == seed || config.snapshots.is_empty() {
            return Err(invalid(
                "expected distinct authority and seed and at least one snapshot",
            ));
        }
        let mut snapshots = BTreeSet::new();
        for name in config.snapshots {
            let id = name
                .parse::<SnapshotId>()
                .map_err(|_| invalid("invalid snapshot id"))?;
            if id.to_string() != name || !snapshots.insert(id) {
                return Err(invalid("expected distinct canonical snapshot ids"));
            }
        }
        Ok(Some(Self {
            authority,
            seed,
            snapshots,
        }))
    }

    pub(crate) fn permits(
        &self,
        from: Option<NodeId>,
        origin: NodeId,
        snapshot: SnapshotId,
        request: &LaunchRequest,
    ) -> bool {
        from == Some(self.authority)
            && origin == self.authority
            && request.token.generation == Generation::FIRST
            && request.continuation.is_none()
            && request.source == (SourceBinding::Snapshot { snapshot })
            && self.snapshots.contains(&snapshot)
    }
}

impl Node {
    /// Only send an explicitly approved hash to the seed. The authority
    /// remains the only source of launch instructions and the fallback.
    pub(crate) async fn fetch_launch_base(
        self: &Arc<Self>,
        from: Option<NodeId>,
        origin: NodeId,
        snapshot: SnapshotId,
        request: &LaunchRequest,
    ) -> Result<(), NodeError> {
        if let Some(route) = &self.seed_route
            && route.permits(from, origin, snapshot, request)
            && route.seed != self.id
            && self.peers.snapshot().is_paired(route.seed)
        {
            let start = Instant::now();
            let result = tokio::time::timeout(SEED_BUDGET, async {
                let session = self.session(route.seed).await?;
                fetch_snapshot(&self.turns, &self.store, &session, snapshot).await
            })
            .await;
            let (outcome, complete) = match result {
                Ok(Ok(())) => ("hit", true),
                Ok(Err(_)) => ("fallback", false),
                Err(_) => ("timeout", false),
            };
            tracing::info!(outcome, elapsed_ms = %start.elapsed().as_millis(), "managed seed fetch");
            if complete {
                return Ok(());
            }
        }
        let token = (request.initial_checkpoint == Some(snapshot)).then_some(request.token);
        let start = Instant::now();
        let first = match self.session(origin).await {
            Ok(session) => {
                log_transfer_phase(token, "checkpoint_session", start);
                let Err(error) = self.fetch_base(&session, snapshot, token).await else {
                    return Ok(());
                };
                // A connection that answers is not at fault, and other
                // calls may use it.
                if session.ping(SHORT_DEADLINE).await.is_ok() {
                    return Err(error);
                }
                self.forget(origin, &session);
                error
            }
            Err(error) => error,
        };
        // The authority sent this launch over a connection that ended since.
        // Where this node cannot dial it, it dials here again (`relink`).
        if from != Some(origin) {
            return Err(first);
        }
        let Some(session) = self.linked(origin, LINK_WAIT).await else {
            return Err(first);
        };
        self.fetch_base(&session, snapshot, token).await
    }

    async fn fetch_base(
        &self,
        session: &Session,
        snapshot: SnapshotId,
        token: Option<GrantToken>,
    ) -> Result<(), NodeError> {
        let (turns, store) = (&self.turns, &self.store);
        match token {
            Some(token) => fetch_recovery_snapshot(turns, store, session, snapshot, token).await,
            None => fetch_snapshot(turns, store, session, snapshot).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, Permissions};
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn only_explicit_private_seed_routes() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("seed.toml");
        assert!(Route::load(&path).unwrap().is_none());
        let authority = NodeId::from_bytes([1; 32]);
        let seed = NodeId::from_bytes([2; 32]);
        let snapshot = SnapshotId::of(b"public");
        let valid = format!("authority='{authority}'\nseed='{seed}'\nsnapshots=['{snapshot}']");
        fs::write(&path, &valid).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o640)).unwrap();
        assert!(Route::load(&path).is_err());
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        let route = Route::load(&path).unwrap().unwrap();
        assert_eq!(route.seed, seed);
        assert!(route.snapshots.contains(&snapshot));
        let link = tmp.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(Route::load(&link).is_err());
        for invalid in [
            valid.replace(&seed.to_string(), &authority.to_string()),
            valid.replace(&format!("'{snapshot}'"), ""),
            format!("{valid}\nextra=1"),
            "x".repeat(65537),
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(Route::load(&path).is_err());
        }
    }
}
