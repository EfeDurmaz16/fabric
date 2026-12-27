//! Who manages each list of jobs that changed hands, as this node knows it
//! (ADR 0037).
//!
//! Invariant: what is kept for a list only rises in standing, and it is on
//! disk before anything here acts on it. A node that restarts therefore
//! still refuses the machine it refused before.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use fabric_core::id::NodeId;
use fabric_core::managed::{Lineage, Succession, SuccessionError};

use crate::local::{self, LocalError};
use crate::node::lock;

/// The most lists kept. Each took a person's command on a paired machine;
/// the bound keeps a broken peer from filling the disk.
const MAX_LISTS: usize = 1024;

/// What a succession told this node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Heard {
    /// Its machine manages the list from now on.
    New,
    /// What this node knew already, or a list that never changed hands.
    Known,
    /// A later one is known here.
    Below(Box<Succession>),
}

/// Why a succession was not taken in.
#[derive(Debug, thiserror::Error)]
pub(crate) enum HearError {
    #[error(transparent)]
    NotBelieved(#[from] SuccessionError),
    #[error("this node keeps the managers of {MAX_LISTS} lists of jobs and takes no more")]
    Full,
    #[error(transparent)]
    Local(#[from] LocalError),
}

/// What is kept in `dir`, by list.
pub(crate) fn read(dir: &Path) -> Result<BTreeMap<Lineage, Succession>, LocalError> {
    let failed = |source| LocalError::Io {
        path: dir.to_owned(),
        source,
    };
    let files = match std::fs::read_dir(dir) {
        Ok(files) => files,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(failed(e)),
    };
    let mut known = BTreeMap::new();
    for file in files {
        let path = file.map_err(failed)?.path();
        if path.extension().is_some_and(|e| e == "json")
            && let Some(kept) = local::read::<Succession>(&path)?
        {
            known.insert(kept.lineage(), kept);
        }
    }
    Ok(known)
}

/// Where the node with the state directory `root` keeps them.
pub(crate) fn dir(root: &Path) -> PathBuf {
    root.join("managers")
}

/// The lists that changed hands and their managers, one file each.
#[derive(Debug)]
pub(crate) struct Managers {
    own: NodeId,
    dir: PathBuf,
    known: Mutex<BTreeMap<Lineage, Succession>>,
}

impl Managers {
    /// Reads what an earlier run of the node `own` kept in `dir`. A file
    /// that does not read stops the start: without it this node could obey
    /// a machine it had refused.
    pub(crate) fn open(own: NodeId, dir: PathBuf) -> Result<Managers, LocalError> {
        let known = read(&dir)?;
        Ok(Managers {
            own,
            dir,
            known: Mutex::new(known),
        })
    }

    /// The node this record is of.
    pub(crate) fn own(&self) -> NodeId {
        self.own
    }

    /// Every succession kept, to tell a peer.
    pub(crate) fn known(&self) -> Vec<Succession> {
        lock(&self.known).values().cloned().collect()
    }

    /// The succession that stands above `told` here, if one does.
    pub(crate) fn above(&self, told: &Succession) -> Option<Box<Succession>> {
        lock(&self.known)
            .get(&told.lineage())
            .filter(|kept| kept.standing() > told.standing())
            .map(|kept| Box::new(kept.clone()))
    }

    /// Whether another machine than `from` manages `list` now.
    pub(crate) fn left(&self, list: Lineage, from: NodeId) -> bool {
        lock(&self.known)
            .get(&list)
            .is_some_and(|kept| kept.manager() != from)
    }

    /// Takes in what a peer, a launch or this node's own journal says, and
    /// keeps it when it stands above what is known. A list that never
    /// changed hands is not kept: nothing can stand below it.
    pub(crate) fn hear(&self, told: &Succession) -> Result<Heard, HearError> {
        let list = told.lineage();
        let mut known = lock(&self.known);
        match known.get(&list) {
            Some(kept) if kept.standing() > told.standing() => {
                return Ok(Heard::Below(Box::new(kept.clone())));
            }
            Some(kept) if kept.standing() == told.standing() => return Ok(Heard::Known),
            None if !told.handed_over() => return Ok(Heard::Known),
            None if known.len() >= MAX_LISTS => return Err(HearError::Full),
            _ => {}
        }
        told.check(fabric_net::identity::signed)?;
        std::fs::create_dir_all(&self.dir).map_err(|source| LocalError::Io {
            path: self.dir.clone(),
            source,
        })?;
        local::write(&self.dir.join(format!("{list}.json")), told)?;
        known.insert(list, told.clone());
        Ok(Heard::New)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use fabric_core::managed::{Appointment, Term};
    use fabric_net::identity::NodeIdentity;

    use super::*;

    /// `list` after its manager `from` handed it to `to`.
    pub(crate) fn handed(list: &Succession, from: &NodeIdentity, to: NodeId) -> Succession {
        let term = list.term().next().unwrap();
        let message = Succession::message(list.lineage(), term, from.node_id(), to);
        list.then(Appointment {
            term,
            from: from.node_id(),
            to,
            signature: from.sign(&message).unwrap(),
        })
    }

    pub(crate) fn identity(dir: &std::path::Path, name: &str) -> NodeIdentity {
        NodeIdentity::load_or_generate(&dir.join(name)).unwrap()
    }

    #[test]
    fn a_node_keeps_the_latest_manager_across_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (laptop, desk) = (identity(dir.path(), "a"), identity(dir.path(), "b"));
        let kept = dir.path().join("managers");
        let own = NodeId::from_bytes([9; 32]);
        let first = Succession::founded(laptop.node_id(), [1; 16]);
        let second = handed(&first, &laptop, desk.node_id());
        let third = handed(&second, &desk, laptop.node_id());

        let managers = Managers::open(own, kept.clone()).unwrap();
        assert_eq!(managers.hear(&first).unwrap(), Heard::Known);
        assert!(managers.known().is_empty(), "nothing changed hands");
        assert_eq!(managers.hear(&third).unwrap(), Heard::New);
        assert_eq!(managers.hear(&third).unwrap(), Heard::Known);

        let managers = Managers::open(own, kept).unwrap();
        for old in [&first, &second] {
            assert_eq!(
                managers.hear(old).unwrap(),
                Heard::Below(Box::new(third.clone()))
            );
            assert_eq!(managers.above(old), Some(Box::new(third.clone())));
        }
        assert_eq!(managers.above(&third), None);
        assert!(managers.left(first.lineage(), desk.node_id()));
        assert!(!managers.left(first.lineage(), laptop.node_id()));
    }

    #[test]
    fn a_forged_hand_over_is_not_kept() {
        let dir = tempfile::tempdir().unwrap();
        let (laptop, thief) = (identity(dir.path(), "a"), identity(dir.path(), "b"));
        let managers =
            Managers::open(NodeId::from_bytes([9; 32]), dir.path().join("managers")).unwrap();
        let first = Succession::founded(laptop.node_id(), [1; 16]);
        let term = Term::FIRST.next().unwrap();
        let message = Succession::message(first.lineage(), term, laptop.node_id(), thief.node_id());
        let forged = first.then(Appointment {
            term,
            from: laptop.node_id(),
            to: thief.node_id(),
            signature: thief.sign(&message).unwrap(),
        });
        assert!(matches!(
            managers.hear(&forged),
            Err(HearError::NotBelieved(_))
        ));
        assert!(managers.known().is_empty());
    }
}
