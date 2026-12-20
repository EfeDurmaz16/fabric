//! Push metadata only. A session borrows one verified head from its own
//! store. It never persists dictionaries or assumes an object is present.

use std::collections::HashSet;

use fabric_store::store::Store;

use super::{ChunkId, Head, Objects, PipeRemote, SyncError, Value, bad, codec, json};
use crate::copy::{MISSING_BATCH, fetch_manifest};

const HASH_BYTES: usize = 32;
pub(super) const INVENTORY_LIMIT: usize = HASH_BYTES * MISSING_BATCH;
const MAX_BATCHES: usize = 32;

pub(super) fn enabled() -> bool {
    std::env::var_os(crate::env_var("INCREMENTAL")).is_none_or(|v| v != "0")
}

#[derive(Default)]
pub(super) struct Base {
    pub(super) manifest: Option<Vec<u8>>,
    inventory: Vec<u8>,
}

impl Base {
    pub(super) fn load(store: &mut dyn Objects, head: Head) -> Self {
        // An unavailable or oversized hint only loses compression. The new
        // snapshot still goes through the ordinary store checks.
        let Ok((bytes, manifest)) = fetch_manifest(store, head.snapshot, codec::MAX_RAW) else {
            return Self::default();
        };
        if manifest.job_id != head.job {
            return Self::default();
        }
        let mut seen = HashSet::new();
        let inventory = Store::data_chunks(&manifest)
            .into_iter()
            .filter(|id| seen.insert(*id))
            .take(MAX_BATCHES * MISSING_BATCH)
            .flat_map(ChunkId::to_bytes)
            .collect();
        Self {
            manifest: Some(bytes),
            inventory,
        }
    }

    pub(super) fn batch(&self, index: usize) -> Option<&[u8]> {
        self.inventory.chunks(INVENTORY_LIMIT).nth(index)
    }
}

pub(super) fn unpack(bytes: &[u8]) -> Result<Vec<ChunkId>, SyncError> {
    let (ids, tail) = bytes.as_chunks::<HASH_BYTES>();
    if ids.is_empty() || !tail.is_empty() || bytes.len() > INVENTORY_LIMIT {
        return Err(bad("invalid inventory length"));
    }
    Ok(ids.iter().copied().map(ChunkId::from_bytes).collect())
}

impl PipeRemote {
    /// Fall back to the ordinary operation when the encoding grows. Retry
    /// once only on an explicit dictionary miss, before any store operation.
    fn compressed(
        &mut self,
        header: &Value,
        raw: &[u8],
        mut packet: Vec<u8>,
        budget: usize,
    ) -> Result<Option<serde_json::Map<String, Value>>, SyncError> {
        while packet.len() < budget {
            let dictionary = codec::uses_base(&packet);
            self.stats.compressed_frames += 1;
            self.stats.dictionary_frames += u64::from(dictionary);
            let (reply, _) = self.call(header, &packet)?;
            if reply.get("retry") != Some(&Value::Bool(true)) {
                return Ok(Some(reply));
            }
            if !dictionary {
                return Err(bad("unexpected retry for a standalone message"));
            }
            // A missing head affects every subsequent batch. Avoid paying
            // another round trip per batch on the same connection.
            self.base = Base::default();
            self.stats.retries += 1;
            packet = codec::encode(raw, None)?;
        }
        Ok(None)
    }

    pub(super) fn inventory(
        &mut self,
        asked: &[ChunkId],
    ) -> Result<serde_json::Map<String, Value>, SyncError> {
        let index = self.batch;
        self.batch += 1;
        if self.stats.incremental && (4..=MISSING_BATCH).contains(&asked.len()) {
            let raw: Vec<_> = asked.iter().copied().flat_map(ChunkId::to_bytes).collect();
            let packet = codec::encode(&raw, self.base.batch(index))?;
            if let Some(reply) = self.compressed(
                &json!({"op":"missing_z","n":index}),
                &raw,
                packet,
                // Each legacy hex ID takes 64 digits, quotes and a separator.
                67 * asked.len(),
            )? {
                return Ok(reply);
            }
        }
        self.call(&json!({"op":"missing","ids":super::id_list(asked)}), &[])
            .map(|(reply, _)| reply)
    }

    pub(super) fn publish_metadata(
        &mut self,
        bytes: &[u8],
    ) -> Result<serde_json::Map<String, Value>, SyncError> {
        if self.stats.incremental && bytes.len() <= codec::MAX_RAW {
            let packet = codec::encode(bytes, self.base.manifest.as_deref())?;
            if let Some(reply) = self.compressed(
                &json!({"op":"publish_z"}),
                bytes,
                packet,
                bytes.len().saturating_sub(2),
            )? {
                return Ok(reply);
            }
        }
        self.call(&json!({"op":"publish"}), bytes)
            .map(|(reply, _)| reply)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inserted_objects_shift_batch_boundaries_without_skipping_any_id() {
        let mut ids: Vec<_> = (0..2 * MISSING_BATCH)
            .map(|n| ChunkId::of(&n.to_le_bytes()))
            .collect();
        let base = Base {
            inventory: ids.iter().copied().flat_map(ChunkId::to_bytes).collect(),
            ..Base::default()
        };
        ids.insert(0, ChunkId::of(b"inserted"));
        ids.swap(1, MISSING_BATCH);
        for (n, batch) in ids.chunks(MISSING_BATCH).enumerate() {
            let raw: Vec<_> = batch.iter().copied().flat_map(ChunkId::to_bytes).collect();
            let packet = codec::encode(&raw, base.batch(n)).unwrap();
            if n < 2 {
                assert!(
                    codec::decode(&packet, base.batch(1 - n), INVENTORY_LIMIT)
                        .unwrap()
                        .is_none()
                );
            }
            let raw = codec::decode(&packet, base.batch(n), INVENTORY_LIMIT)
                .unwrap()
                .unwrap();
            assert_eq!(unpack(&raw).unwrap(), batch);
        }
        assert!(base.batch(usize::MAX).is_none());
        assert!(unpack(&[1; HASH_BYTES + 1]).is_err());
        assert!(unpack(&[]).is_err());
        assert!(unpack(&vec![0; INVENTORY_LIMIT + HASH_BYTES]).is_err());
    }
}
