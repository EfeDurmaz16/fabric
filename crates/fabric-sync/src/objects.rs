//! One side of a copy: the objects and snapshots of a store, here or behind
//! the SSH link, and what a copy counted.

use fabric_core::id::{ChunkId, SnapshotId};
use fabric_core::snapshot::SnapshotManifest;
use fabric_store::objects::{MAX_OBJECT_LEN, ObjectError, ObjectStore};
use fabric_store::store::{Store, StoreError};

use crate::SyncError;

/// The most bytes one stored object can take: zstd's worst case for the largest object.
pub(crate) fn max_stored_len() -> usize {
    zstd::zstd_safe::compress_bound(MAX_OBJECT_LEN as usize)
}

/// The longest manifest either side decodes, the store's own bound.
pub(crate) const MAX_MANIFEST_LEN: usize = 64 << 20;

/// The objects and snapshots of one store.
pub(crate) trait Objects {
    /// True when the store holds the snapshot whole.
    fn has_snapshot(&mut self, id: SnapshotId) -> Result<bool, SyncError>;
    /// The byte length of a snapshot's manifest and the objects that hold it, in order.
    fn manifest_chunks(&mut self, id: SnapshotId) -> Result<(u64, Vec<ChunkId>), SyncError>;
    /// The ids among `ids` the store does not hold, in order.
    fn missing(&mut self, ids: &[ChunkId]) -> Result<Vec<ChunkId>, SyncError>;
    /// The stored bytes of a prefix of `ids`, at least one, in order; the
    /// caller asks again for the rest.
    fn get(&mut self, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, SyncError>;
    /// Stores objects given as stored, each checked against its id.
    fn put(&mut self, chunks: &[(ChunkId, Vec<u8>)]) -> Result<(), SyncError>;
    /// Publishes the manifest whose bytes are `manifest`; every object it names is already in the store.
    fn publish(&mut self, manifest: &[u8]) -> Result<SnapshotId, SyncError>;
}

/// The most stored bytes one `get` answers with.
pub(crate) const MAX_BATCH_BYTES: usize = 32 << 20;

/// A store on this machine.
pub(crate) struct StoreObjects<'a>(pub(crate) &'a mut Store);

impl Objects for StoreObjects<'_> {
    fn has_snapshot(&mut self, id: SnapshotId) -> Result<bool, SyncError> {
        has_snapshot(self.0, id)
    }

    fn manifest_chunks(&mut self, id: SnapshotId) -> Result<(u64, Vec<ChunkId>), SyncError> {
        Ok(self.0.manifest_chunks(id)?)
    }

    fn missing(&mut self, ids: &[ChunkId]) -> Result<Vec<ChunkId>, SyncError> {
        missing(self.0, ids)
    }

    fn get(&mut self, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, SyncError> {
        get(self.0, ids)
    }

    fn put(&mut self, chunks: &[(ChunkId, Vec<u8>)]) -> Result<(), SyncError> {
        put(self.0, chunks)
    }

    fn publish(&mut self, manifest: &[u8]) -> Result<SnapshotId, SyncError> {
        publish(self.0, manifest)
    }
}

pub(crate) fn has_snapshot(store: &Store, id: SnapshotId) -> Result<bool, SyncError> {
    match store.snapshot(id) {
        Ok(_) => Ok(true),
        Err(StoreError::UnknownSnapshot(_)) => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Check the bytes before counting a cache hit. A stale catalog row or a
/// present but damaged file must never let a push advance the head.
pub(crate) fn missing(store: &Store, ids: &[ChunkId]) -> Result<Vec<ChunkId>, SyncError> {
    let objects = store.objects();
    // Limit the working set to two concurrent decodes, even on big hosts.
    // Keep small batches inline and preserve request order across halves.
    if ids.len() < 128 || !std::thread::available_parallelism().is_ok_and(|n| n.get() > 1) {
        return check_objects(objects, ids);
    }
    let (left, right) = ids.split_at(ids.len() / 2);
    std::thread::scope(|scope| {
        let Ok(task) =
            std::thread::Builder::new().spawn_scoped(scope, || check_objects(objects, right))
        else {
            return check_objects(objects, ids);
        };
        let first = check_objects(objects, left);
        let second = task.join().map_err(|_| SyncError::Refused {
            reason: "object verification thread failed".to_owned(),
        })?;
        let mut out = first?;
        out.extend(second?);
        Ok(out)
    })
}

fn check_objects(objects: &ObjectStore, ids: &[ChunkId]) -> Result<Vec<ChunkId>, SyncError> {
    let mut out = Vec::new();
    for &id in ids {
        match objects.read(id) {
            Ok(_) => {}
            Err(ObjectError::Missing { .. }) => out.push(id),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(out)
}

pub(crate) fn get(store: &Store, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, SyncError> {
    let mut out = Vec::new();
    let mut held = 0usize;
    for &id in ids {
        let bytes = store.objects().read_stored(id)?;
        if !out.is_empty() && held + bytes.len() > MAX_BATCH_BYTES {
            break;
        }
        held += bytes.len();
        out.push(bytes);
    }
    Ok(out)
}

/// Decompresses each object under the largest object's bound and stores it;
/// bytes that do not hash to the id they came under are refused.
pub(crate) fn put(store: &Store, chunks: &[(ChunkId, Vec<u8>)]) -> Result<(), SyncError> {
    let ahead = store.objects().put_stored_ahead(chunks);
    for ((id, stored), done) in chunks.iter().zip(ahead) {
        if done.is_some() {
            continue;
        }
        match store.objects().put_stored(*id, stored) {
            Ok(_) => {}
            Err(ObjectError::Corrupt { .. }) => {
                return Err(SyncError::Protocol {
                    reason: format!("object {id} is invalid or does not hash to its id"),
                });
            }
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

pub(crate) fn publish(store: &mut Store, manifest: &[u8]) -> Result<SnapshotId, SyncError> {
    if manifest.len() > MAX_MANIFEST_LEN {
        return Err(SyncError::Protocol {
            reason: format!("a manifest of {} bytes", manifest.len()),
        });
    }
    let id = SnapshotId::of(manifest);
    let decoded = SnapshotManifest::decode(manifest).map_err(|e| SyncError::Protocol {
        reason: format!("manifest {id} does not decode: {e}"),
    })?;
    let published = store.publish(&decoded)?;
    if published != id {
        return Err(SyncError::Protocol {
            reason: format!("manifest {id} published as {published}"),
        });
    }
    Ok(id)
}

/// Application frames, including both length prefixes, from hello through bye.
/// Excludes SSH transport overhead and process diagnostics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WireStats {
    /// The peer accepted incremental push metadata.
    pub incremental: bool,
    /// Bytes written by the client.
    pub sent_bytes: u64,
    /// Bytes returned by the server.
    pub received_bytes: u64,
    /// Compressed requests, including standalone retries.
    pub compressed_frames: u64,
    /// Requests using a previous snapshot as a dictionary.
    pub dictionary_frames: u64,
    /// Explicit dictionary misses retried without a base.
    pub retries: u64,
}

/// What one sync moved, for the report and the benchmark.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counters {
    /// Snapshots the receiving store did not hold and now does: the one synced and the bundle bases it needed.
    pub snapshots: u64,
    /// Distinct objects those snapshots name.
    pub objects_needed: u64,
    /// The objects among them that were sent; the rest the receiver already held.
    pub objects_sent: u64,
    /// Stored bytes sent: the objects and the manifests.
    pub bytes_sent: u64,
    /// Present for SSH targets only.
    pub wire: Option<WireStats>,
}

impl Counters {
    /// The share of needed objects the receiver already held, from 0 to 1;
    /// 1 when nothing was needed.
    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "a ratio for a report; object counts stay far below 2^52"
    )]
    pub fn hit_ratio(&self) -> f64 {
        if self.objects_needed == 0 {
            1.0
        } else {
            1.0 - self.objects_sent as f64 / self.objects_needed as f64
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabric_store::objects::ChunkParams;

    #[test]
    fn large_inventory_preserves_missing_order_and_detects_corruption_in_either_half() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::create(tmp.path(), ChunkParams::DEFAULT).unwrap();
        let first = store.objects().put(b"first").unwrap().id;
        let last = store.objects().put(b"last").unwrap().id;
        let mut ids: Vec<_> = (0u32..257).map(|i| ChunkId::of(&i.to_le_bytes())).collect();
        let expected = ids[1..256].to_vec();
        ids[0] = first;
        ids[256] = last;
        assert_eq!(missing(&store, &ids).unwrap(), expected);
        for id in [last, first] {
            let key = id.to_string();
            let path = tmp.path().join("objects").join(&key[..2]).join(&key);
            let original = std::fs::read(&path).unwrap();
            std::fs::write(&path, b"damaged").unwrap();
            assert!(matches!(
                missing(&store, &ids),
                Err(SyncError::Object(ObjectError::Corrupt { id: bad })) if bad == id
            ));
            std::fs::write(path, original).unwrap();
        }
    }

    #[test]
    fn a_batch_is_stored_whole_and_the_first_bad_object_is_named() {
        let tmp = tempfile::tempdir().unwrap();
        let from = Store::create(&tmp.path().join("from"), ChunkParams::DEFAULT).unwrap();
        // Small ones, and one that no thread of the head start takes.
        let mut ids: Vec<_> = (0u32..200)
            .map(|i| from.objects().put(&i.to_le_bytes()).unwrap().id)
            .collect();
        ids.push(from.objects().put(&vec![7; 1 << 20]).unwrap().id);
        let mut batch: Vec<_> = (ids.iter().copied())
            .zip(
                ids.iter()
                    .map(|id| from.objects().read_stored(*id).unwrap()),
            )
            .collect();
        let to = Store::create(&tmp.path().join("to"), ChunkParams::DEFAULT).unwrap();
        let ahead = to.objects().put_stored_ahead(&batch);
        assert_eq!(ahead[0].is_some(), cfg!(target_os = "linux"));
        assert!(ahead[200].is_none());
        put(&to, &batch).unwrap();
        assert_eq!(missing(&to, &ids).unwrap(), []);

        let other = Store::create(&tmp.path().join("other"), ChunkParams::DEFAULT).unwrap();
        for bad in [150, 40, 90] {
            batch[bad].1 = batch[0].1.clone();
        }
        let refused = put(&other, &batch).unwrap_err().to_string();
        assert!(refused.contains(&ids[40].to_string()), "{refused}");
        assert_eq!(missing(&other, &ids[..40]).unwrap(), []);
    }

    #[test]
    #[ignore = "manual timing of verified local cache hits"]
    fn time_warm_inventory() {
        let tmp = tempfile::tempdir().unwrap();
        let store = Store::create(tmp.path(), ChunkParams::DEFAULT).unwrap();
        let ids: Vec<_> = (0u32..1024)
            .map(|i| {
                store
                    .objects()
                    .put(&i.to_le_bytes().repeat(1024))
                    .unwrap()
                    .id
            })
            .collect();
        for n in [128, 1024] {
            let mut times = [Vec::new(), Vec::new()];
            let batch = &ids[..n];
            for i in 0..42 {
                for method in [i % 2, 1 - i % 2] {
                    let start = std::time::Instant::now();
                    let absent = if method == 0 {
                        check_objects(store.objects(), batch)
                    } else {
                        missing(&store, batch)
                    }
                    .unwrap();
                    let elapsed = start.elapsed();
                    assert!(absent.is_empty());
                    if i >= 2 {
                        times[method].push(elapsed);
                    }
                }
            }
            for (name, mut series) in ["serial", "adaptive"].into_iter().zip(times) {
                series.sort_unstable();
                println!(
                    "{name} n={n} p50={:?} p95={:?}",
                    (series[19] + series[20]) / 2,
                    series[37]
                );
            }
        }
    }
}
