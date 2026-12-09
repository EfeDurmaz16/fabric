//! A process standby for one local managed authority. Only kernel lock
//! ownership allows a takeover. No timer, socket probe or heartbeat can.

use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fabric_core::id::NodeId;
use fabric_net::identity::NodeIdentity;
use rustix::fs::{Mode, OFlags};

use super::{LOCK_POLL, Node, NodeConfig, NodeError, prepare_state_dir};
use crate::authority::managed_dir;

/// Holds open the actual objects, so even an unlink followed by inode
/// reuse cannot turn a standby into a writer for another state directory.
struct Pin {
    path: PathBuf,
    file: File,
}

fn refuse(path: &Path, reason: impl Into<String>) -> NodeError {
    NodeError::UnsafeStateDir {
        path: path.to_owned(),
        reason: reason.into(),
    }
}

impl Pin {
    fn open(path: PathBuf, directory: bool) -> Result<Self, NodeError> {
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let file = File::from(
            rustix::fs::open(&path, flags, Mode::empty())
                .map_err(|e| NodeError::io(&path, e.into()))?,
        );
        let meta = file.metadata().map_err(|e| NodeError::io(&path, e))?;
        let valid_type = if directory {
            meta.is_dir()
        } else {
            meta.is_file()
        };
        if meta.uid() != rustix::process::geteuid().as_raw()
            || !valid_type
            || meta.mode() & 0o022 != 0
        {
            return Err(refuse(&path, "invalid local standby state"));
        }
        Ok(Self { path, file })
    }

    fn check(&self) -> Result<(), NodeError> {
        let held = self
            .file
            .metadata()
            .map_err(|e| NodeError::io(&self.path, e))?;
        let current = fs::symlink_metadata(&self.path).map_err(|e| NodeError::io(&self.path, e))?;
        if (held.dev(), held.ino()) != (current.dev(), current.ino()) {
            return Err(refuse(
                &self.path,
                "state changed while waiting for authority",
            ));
        }
        Ok(())
    }
}

/// A standby is tied to an already running authority on this host.
/// It does not bind listeners or open `SQLite` connections while waiting.
pub struct Standby {
    cfg: NodeConfig,
    expected: NodeId,
    lock: Pin,
    state: Vec<Pin>,
}

impl Standby {
    /// Arm against the live writer's existing files. An unlocked copy of
    /// a state directory or a new home must never bootstrap an authority.
    pub fn arm(cfg: NodeConfig, expected: NodeId) -> Result<Self, NodeError> {
        let root = &cfg.state;
        let state = vec![
            Pin::open(root.root().components().collect(), true)?,
            Pin::open(root.node_key(), false)?,
            Pin::open(managed_dir(root), true)?,
            Pin::open(managed_dir(root).join(fabric_journal::FILE_NAME), false)?,
            Pin::open(root.store(), true)?,
            Pin::open(root.store().join("catalog.sqlite"), false)?,
        ];
        let lock = Pin::open(root.lock(), false)?;
        if NodeIdentity::load(&root.node_key())?.node_id() != expected {
            return Err(refuse(root.root(), "unexpected standby authority identity"));
        }
        match lock.file.try_lock() {
            Err(fs::TryLockError::WouldBlock) => Ok(Self {
                cfg,
                expected,
                lock,
                state,
            }),
            Err(fs::TryLockError::Error(e)) => Err(NodeError::io(&lock.path, e)),
            Ok(()) => Err(refuse(
                &lock.path,
                "standby requires an active local authority",
            )),
        }
    }

    /// Wait until the incumbent releases the same lock. Keep the acquired
    /// descriptor in the new node without an unlock/reopen window.
    pub async fn wait(self) -> Result<Arc<Node>, NodeError> {
        loop {
            match self.lock.file.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => tokio::time::sleep(LOCK_POLL).await,
                Err(fs::TryLockError::Error(e)) => return Err(NodeError::io(&self.lock.path, e)),
            }
        }
        self.lock.check()?;
        for pin in &self.state {
            pin.check()?;
        }
        // Close our read handles before SQLite opens the same files.
        drop(self.state);
        prepare_state_dir(self.cfg.state.root())?;
        let identity = NodeIdentity::load(&self.cfg.state.node_key())?;
        if identity.node_id() != self.expected {
            return Err(refuse(
                self.cfg.state.root(),
                "unexpected standby authority identity",
            ));
        }
        // Reject a journal from another authority before normal restart
        // recovery can mark any in-flight operations unknown.
        let path = managed_dir(&self.cfg.state).join(fabric_journal::FILE_NAME);
        let owner = fabric_journal::Journal::open(&path)
            .map_err(|e| refuse(&path, e.to_string()))?
            .authority()
            .map_err(|e| refuse(&path, e.to_string()))?;
        if owner != self.expected {
            return Err(refuse(&path, "journal belongs to another authority"));
        }
        let node = Node::start_locked(self.cfg, self.lock.file, Some(identity))?;
        // The serialized writer only dequeues this call after verification
        // and recovery. An absent or stopped journal refuses it.
        node.authority
            .with_journal(false, |_| Ok(()))
            .await
            .map_err(|e| {
                refuse(
                    node.cfg.state.root(),
                    format!("standby recovery failed: {e}"),
                )
            })?;
        Ok(node)
    }
}
