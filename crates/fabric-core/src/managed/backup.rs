//! What the machine that manages the jobs and its backup say to each other
//! (ADR 0037).
//!
//! Invariant: a copy is named by the digest of what it holds, and the
//! backup keeps one only when every block hashes to what the description
//! says. So a copy made of blocks from two moments cannot exist.

use serde::{Deserialize, Serialize};

use super::{Lineage, Succession};
use crate::id::{NodeId, SnapshotId};

/// How the list of jobs is cut for the transfer: only the blocks that
/// changed since the last copy travel.
pub const BLOCK_LEN: usize = 64 * 1024;
/// The largest list of jobs that is copied. Its description stays within
/// one control frame.
pub const MAX_COPY_LEN: u64 = 512 * 1024 * 1024;
/// The most blocks one request asks for: their bytes fit one control frame.
pub const MAX_BLOCKS_ASKED: usize = 12;
/// The most snapshots one copy names.
pub const MAX_COPY_FILES: usize = 4096;
/// The most machines one request asks about.
pub const MAX_MACHINES: usize = 256;

/// The hash of a block, or of a whole copy.
pub type BlockHash = [u8; 32];

/// One copy of a list of jobs, as it was at one moment. Its bytes are the
/// journal and, from the next block on, the batches those jobs were started
/// in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CopyOf {
    /// When it was taken, on the clock of the machine that manages the jobs.
    pub taken_at_ms: u64,
    /// Its length in bytes.
    pub len: u64,
    /// How many of them are the journal.
    pub journal_len: u64,
    /// The hash of each block, in order.
    pub blocks: Vec<BlockHash>,
    /// The snapshots its jobs start from or ended with, which a machine
    /// needs before it can go on with them or show their results.
    pub files: Vec<SnapshotId>,
}

impl CopyOf {
    /// The bytes of a copy: `journal` and what goes with it.
    #[must_use]
    pub fn join(mut journal: Vec<u8>, batches: &[u8]) -> Vec<u8> {
        if !batches.is_empty() {
            // The batches start a block, so that they stay the same blocks
            // while the journal grows.
            journal.resize(journal.len().next_multiple_of(BLOCK_LEN), 0);
            journal.extend_from_slice(batches);
        }
        journal
    }

    /// The two parts of the bytes of this copy.
    #[must_use]
    pub fn split<'a>(&self, bytes: &'a [u8]) -> (&'a [u8], &'a [u8]) {
        let at = usize::try_from(self.journal_len).unwrap_or(usize::MAX);
        let journal = bytes.get(..at).unwrap_or(bytes);
        let batches = bytes.get(at.next_multiple_of(BLOCK_LEN)..);
        (journal, batches.unwrap_or_default())
    }

    /// Describes `bytes`, of which `journal_len` are the journal.
    #[must_use]
    pub fn of(
        bytes: &[u8],
        journal_len: u64,
        taken_at_ms: u64,
        mut files: Vec<SnapshotId>,
    ) -> CopyOf {
        files.truncate(MAX_COPY_FILES);
        CopyOf {
            taken_at_ms,
            len: bytes.len() as u64,
            journal_len,
            blocks: bytes.chunks(BLOCK_LEN).map(hash).collect(),
            files,
        }
    }

    /// What names it: the same for two copies that hold the same bytes.
    #[must_use]
    pub fn digest(&self) -> BlockHash {
        let mut hasher = blake3::Hasher::new_derive_key("fabric.managed.copy.v1");
        hasher.update(&self.len.to_le_bytes());
        hasher.update(&self.journal_len.to_le_bytes());
        for block in &self.blocks {
            hasher.update(block);
        }
        *hasher.finalize().as_bytes()
    }

    /// Whether the counts agree and are within the bounds.
    #[must_use]
    pub fn holds(&self) -> bool {
        self.len <= MAX_COPY_LEN
            && self.journal_len <= self.len
            && self.len.div_ceil(BLOCK_LEN as u64) == self.blocks.len() as u64
            && self.files.len() <= MAX_COPY_FILES
    }

    /// The length of the block `at`.
    #[must_use]
    pub fn block_len(&self, at: usize) -> usize {
        let start = (at as u64).saturating_mul(BLOCK_LEN as u64);
        usize::try_from(self.len.saturating_sub(start))
            .unwrap_or(BLOCK_LEN)
            .min(BLOCK_LEN)
    }
}

/// The hash of one block.
#[must_use]
pub fn hash(block: &[u8]) -> BlockHash {
    *blake3::hash(block).as_bytes()
}

/// What one of the two asks the other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackupAsk {
    /// From the machine that manages the jobs: be its backup. The
    /// succession is what makes the backup the manager if it takes over.
    Keep(Succession),
    /// From the backup: the newest copy, once it differs from `have`.
    Newest {
        /// The list.
        list: Lineage,
        /// The copy the backup holds.
        have: Option<BlockHash>,
        /// How many snapshots of that copy it does not hold yet.
        files_missing: u32,
        /// How many unfinished jobs of its own the backup has.
        own_unfinished: u64,
        /// How long to wait for one.
        wait_ms: u32,
    },
    /// From the backup: blocks of the copy last described to it.
    Blocks {
        /// The copy.
        copy: BlockHash,
        /// Which blocks, at most `MAX_BLOCKS_ASKED`.
        at: Vec<u32>,
    },
    /// From the backup: stop managing the jobs, by the succession `Keep`
    /// gave. Asked again after a lost answer, it says the same.
    HandOver(Succession),
    /// From the machine that manages the jobs when it starts: who manages
    /// this list, as the backup knows it?
    Manager(Lineage),
    /// From the machine that manages the jobs: which of these machines do
    /// not answer the backup? At most `MAX_MACHINES`.
    Reach(Vec<NodeId>),
}

/// The answer to a [`BackupAsk`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BackupAnswer {
    /// It is the backup from now on.
    Keeps,
    /// It cannot be the backup.
    CannotKeep(CannotKeep),
    /// Nothing changed since the copy the backup holds.
    Same,
    /// A newer copy; to `HandOver`, the last one.
    Copy(CopyOf),
    /// The blocks asked for, in the order they were asked for.
    Blocks(Vec<Vec<u8>>),
    /// Who manages the list; `None` when the list never changed hands.
    Manager(Option<Succession>),
    /// Which machines do not answer.
    CannotReach(Vec<NodeId>),
    /// That copy is no longer served; the backup asks for the newest.
    Gone,
    /// The asker is not the backup of this list.
    NotTheBackup,
    /// The list is longer than `MAX_COPY_LEN`.
    TooLarge {
        /// Its length.
        len: u64,
    },
}

/// Why a machine cannot be the backup.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CannotKeep {
    /// It manages jobs of its own that are not finished.
    OwnJobs {
        /// How many.
        unfinished: u64,
    },
    /// It is the backup of another machine.
    KeepsFor(NodeId),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_is_named_by_its_bytes_and_its_blocks_cover_it() {
        let bytes = vec![7; BLOCK_LEN * 2 + 5];
        let len = bytes.len() as u64;
        let copy = CopyOf::of(&bytes, len, 1, Vec::new());
        assert!(copy.holds());
        assert_eq!(copy.blocks.len(), 3);
        assert_eq!(
            (0..4).map(|at| copy.block_len(at)).collect::<Vec<_>>(),
            [BLOCK_LEN, BLOCK_LEN, 5, 0]
        );
        assert_eq!(
            copy.digest(),
            CopyOf::of(&bytes, len, 2, Vec::new()).digest()
        );
        let mut changed = bytes;
        changed[BLOCK_LEN * 2] = 8;
        assert_ne!(
            copy.digest(),
            CopyOf::of(&changed, len, 1, Vec::new()).digest()
        );

        let short = CopyOf {
            len: copy.len + BLOCK_LEN as u64,
            ..copy
        };
        assert!(!short.holds());
    }

    #[test]
    fn the_batches_start_a_block_after_the_journal() {
        for journal in [vec![7; BLOCK_LEN + 5], vec![7; BLOCK_LEN]] {
            for batches in [&b"batches"[..], b""] {
                let bytes = CopyOf::join(journal.clone(), batches);
                let copy = CopyOf::of(&bytes, journal.len() as u64, 1, Vec::new());
                assert!(copy.holds());
                assert_eq!(copy.split(&bytes), (&journal[..], batches));
            }
        }
    }
}
