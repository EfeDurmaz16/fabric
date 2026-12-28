//! Lengths for plain reviews. Every call reopens the object and hashes the
//! bounded stored frame. A proof binds that exact frame to the content ID
//! checked by decode. No path, timestamp or file size can prove a cache hit.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::thread;

use super::{ChunkId, Held, ObjectError, ObjectStore};

const MAX_PROOFS: usize = 16_384;
const MAX_READERS: usize = 4;
const WINDOW: usize = 4096;
const BLOCK: usize = 32;

// Only review verification takes this gate. Limit the number of concurrent
// readers across all callers and stores, including separate daemon handles.
// Release between windows so a large diff need not monopolize the gate.
static READ_GROUP: Mutex<()> = Mutex::new(());

#[derive(Clone, Copy, Debug)]
struct Proof {
    frame: ChunkId,
    len: u64,
}

#[derive(Debug, Default)]
pub(super) struct Lengths(HashMap<ChunkId, Proof>);

impl Lengths {
    fn remember(&mut self, id: ChunkId, proof: Proof) {
        if self.0.len() == MAX_PROOFS && !self.0.contains_key(&id) {
            self.0.clear();
        }
        self.0.insert(id, proof);
    }
}

impl ObjectStore {
    /// Read changed content under the same concurrency bound as unchanged objects.
    pub(crate) fn review_bytes(&self, id: ChunkId) -> Result<Vec<u8>, ObjectError> {
        let _group = READ_GROUP.lock().unwrap_or_else(PoisonError::into_inner);
        self.read(id)
    }

    /// Verify distinct objects and return decoded lengths in request order.
    /// Keep only small proofs between calls. The caller deduplicates IDs.
    pub(crate) fn verified_lengths(&self, ids: &[ChunkId]) -> Result<Vec<u64>, ObjectError> {
        let mut lengths = Vec::with_capacity(ids.len());
        for window in ids.chunks(WINDOW) {
            let _group = READ_GROUP.lock().unwrap_or_else(PoisonError::into_inner);
            let mut cache = self.lengths.lock().unwrap_or_else(PoisonError::into_inner);
            let proofs = self.verify_window(window, &cache)?;
            for (&id, proof) in window.iter().zip(proofs) {
                cache.remember(id, proof);
                lengths.push(proof.len);
            }
        }
        Ok(lengths)
    }

    /// The two lengths of each object, in request order. No body is read, so
    /// this finds what publish finds in an object and not what a read does.
    pub(crate) fn held_lengths(&self, ids: &[ChunkId]) -> Result<Vec<Held>, ObjectError> {
        let mut held = Vec::with_capacity(ids.len());
        for part in map_blocks(ids, BLOCK, |part| {
            part.iter().map(|&id| self.held(id)).collect::<Vec<_>>()
        }) {
            for lengths in part {
                held.push(lengths?);
            }
        }
        Ok(held)
    }

    fn verify_window(&self, ids: &[ChunkId], cache: &Lengths) -> Result<Vec<Proof>, ObjectError> {
        let verify = |part: &[ChunkId]| -> Result<Vec<Proof>, ObjectError> {
            part.iter()
                .map(|&id| {
                    let stored = self.read_stored(id)?;
                    let frame = ChunkId::of(&stored);
                    if let Some(proof) = cache.0.get(&id)
                        && proof.frame == frame
                    {
                        return Ok(*proof);
                    }
                    let len = Self::decode(id, &stored)?.len() as u64;
                    Ok(Proof { frame, len })
                })
                .collect()
        };
        if ids.len() < 128 {
            return verify(ids);
        }
        let mut proofs = Vec::with_capacity(ids.len());
        for result in map_blocks(ids, BLOCK, verify) {
            proofs.extend(result?);
        }
        Ok(proofs)
    }
}

/// Bound concurrent manifest loads together with data verification. The
/// caller must release this window before requesting any object lengths.
pub(crate) fn read_siblings<T: Sync, R: Send>(
    items: &[T],
    read: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let _group = READ_GROUP.lock().unwrap_or_else(PoisonError::into_inner);
    map_blocks(items, 1, |part| read(&part[0]))
}

fn map_blocks<T: Sync, R: Send>(
    items: &[T],
    width: usize,
    verify: impl Fn(&[T]) -> R + Sync,
) -> Vec<R> {
    // File sizes vary. Let idle readers take another small block instead
    // of waiting on the largest quarter of the input. Only handing out
    // disjoint slots takes a lock. The caller participates even if no
    // helper thread can start, and errors stay in input order.
    let blocks = items.len().div_ceil(width);
    let mut slots = Vec::with_capacity(blocks);
    slots.resize_with(blocks, || None);
    let work = Mutex::new(items.chunks(width).zip(slots.iter_mut()));
    let drain = || loop {
        let next = work.lock().unwrap_or_else(PoisonError::into_inner).next();
        let Some((part, slot)) = next else { break };
        *slot = Some(verify(part));
    };
    thread::scope(|scope| {
        for _ in 1..MAX_READERS.min(blocks) {
            let _ = thread::Builder::new().spawn_scoped(scope, drain);
        }
        drain();
    });
    items
        .chunks(width)
        .zip(slots)
        .map(|(part, slot)| slot.unwrap_or_else(|| verify(part)))
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::symlink;

    use super::*;
    use crate::objects::ChunkParams;

    type Fallible = Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn warmed_proof_requires_the_same_frame_at_a_regular_file() -> Fallible {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path(), ChunkParams::DEFAULT);
        store.create_dirs()?;
        let id = store.put(b"left")?.id;
        let path = store.object_path(id);
        let original = fs::read(&path)?;
        let mtime = fs::metadata(&path)?.modified()?;
        assert_eq!(store.verified_lengths(&[id])?, [4]);
        assert!(store.lengths.lock().unwrap().0.contains_key(&id));

        // Even a valid frame with the same size and mtime must match this ID.
        let other = store.read_stored(store.put(b"west")?.id)?;
        assert_eq!(original.len(), other.len());
        fs::write(&path, other)?;
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_times(fs::FileTimes::new().set_modified(mtime))?;
        assert_eq!(fs::metadata(&path)?.modified()?, mtime);
        assert!(matches!(
            store.verified_lengths(&[id]),
            Err(ObjectError::Corrupt { id: bad }) if bad == id
        ));
        fs::write(&path, &original)?;
        assert_eq!(store.verified_lengths(&[id])?, [4]);
        store.remove(id)?;
        assert!(matches!(
            store.verified_lengths(&[id]),
            Err(ObjectError::Missing { id: missing }) if missing == id
        ));
        let alias = dir.path().join("alias");
        fs::write(&alias, original)?;
        symlink(alias, path)?;
        assert!(matches!(
            store.verified_lengths(&[id]),
            Err(ObjectError::Corrupt { id: bad }) if bad == id
        ));
        Ok(())
    }

    #[test]
    fn parallel_reads_preserve_lengths_and_first_failure_in_request_order() -> Fallible {
        let dir = tempfile::tempdir()?;
        let store = ObjectStore::new(dir.path(), ChunkParams::DEFAULT);
        store.create_dirs()?;
        let mut ids = Vec::new();
        for n in 1..=131 {
            ids.push(store.put(&vec![1; n])?.id);
        }
        let expected: Vec<u64> = (1..=131).collect();
        assert_eq!(store.verified_lengths(&ids)?, expected);
        assert_eq!(store.verified_lengths(&ids)?, expected);
        store.remove(ids[130])?;
        store.remove(ids[32])?;
        assert!(matches!(
            store.verified_lengths(&ids),
            Err(ObjectError::Missing { id }) if id == ids[32]
        ));
        Ok(())
    }

    #[test]
    fn proof_table_is_bounded() {
        let mut cache = Lengths::default();
        for n in 0..=MAX_PROOFS {
            let id = ChunkId::of(&n.to_le_bytes());
            cache.remember(id, Proof { frame: id, len: 5 });
            assert!(cache.0.len() <= MAX_PROOFS);
            assert!(cache.0.contains_key(&id));
        }
    }
}
