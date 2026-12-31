//! A cold store and a changed snapshot on the same paired TCP/TLS session.
//! Count source payload separately from transport and encryption overhead.

use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::Instant;

use fabric_core::id::{JobId, SnapshotId};
use fabric_net::rpc::Session;
use fabric_store::capture::{CaptureRequest, UnmeasuredKeys, capture};
use fabric_store::objects::ChunkParams;
use fabric_store::policy::IgnorePolicy;
use fabric_store::restore::{Durability, RestoreRequest, Verify, restore};
use fabric_store::store::Store;

use super::{Turns, fetch_snapshot};
use crate::node::Node;
use crate::ops::tests::{node, paired};

fn checkpoint(source: &Node, root: &Path, parent: Option<SnapshotId>) -> SnapshotId {
    let captured = capture(
        &source.store,
        &CaptureRequest {
            root,
            job_id: JobId::from_bytes([1; 16]),
            created_by: source.id,
            created_at: 1_760_000_000_000 + u64::from(parent.is_some()),
            parent,
            policy: &IgnorePolicy::default(),
            carry_keys: &UnmeasuredKeys,
            harness_state: None,
            env_spec: None,
            allow_large_untracked: false,
        },
    )
    .unwrap();
    source.store.handle().publish(&captured.manifest).unwrap()
}

struct Sample {
    fetch_us: u128,
    restore_us: u128,
    total_us: u128,
    payload: u64,
}

async fn measure(
    source: &Node,
    session: &Session,
    store: &Store,
    snapshot: SnapshotId,
    target: &Path,
    expected: &[u8],
) -> Sample {
    let start_bytes = source.served_bytes.load(Ordering::Relaxed);
    let start = Instant::now();
    fetch_snapshot(&Turns::default(), store, session, snapshot)
        .await
        .unwrap();
    let fetched = Instant::now();
    restore(
        store,
        &RestoreRequest {
            snapshot,
            target,
            harness_state: None,
            verify: Verify::All,
            durability: Durability::ProcessCrash,
            carry: &|_| true,
            label: None,
        },
    )
    .unwrap();
    let end = Instant::now();
    let payload = source.served_bytes.load(Ordering::Relaxed) - start_bytes;
    assert_eq!(fs::read(target.join("edit.bin")).unwrap(), expected);
    Sample {
        fetch_us: (fetched - start).as_micros(),
        restore_us: (end - fetched).as_micros(),
        total_us: (end - start).as_micros(),
        payload,
    }
}

fn summary(label: &str, samples: &[Sample]) {
    let quantiles = |mut times: Vec<u128>| {
        times.sort_unstable();
        [50, 95].map(|q| times[(times.len() * q).div_ceil(100) - 1])
    };
    let bytes = samples[0].payload;
    assert!(samples.iter().all(|s| s.payload == bytes));
    println!(
        "{label} n={} compressed_bytes={bytes} [p50,p95] fetch_us={:?} restore_us={:?} total_us={:?}",
        samples.len(),
        quantiles(samples.iter().map(|s| s.fetch_us).collect()),
        quantiles(samples.iter().map(|s| s.restore_us).collect()),
        quantiles(samples.iter().map(|s| s.total_us).collect())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "opt-in loopback transfer measurements"]
async fn paired_snapshot_transfer() {
    let (dir, source) = node();
    let (_dest, receiver) = node();
    paired(&source, &receiver).await;
    let dial = Instant::now();
    let session = receiver.session(source.id).await.unwrap();
    println!("session_acquisition_us={}", dial.elapsed().as_micros());

    let root = dir.path().canonicalize().unwrap().join("workspace");
    fs::create_dir(&root).unwrap();
    let data = |seed: &[u8], len| {
        let mut bytes = vec![0_u8; len];
        blake3::Hasher::new()
            .update(seed)
            .finalize_xof()
            .fill(&mut bytes);
        bytes
    };
    let base = data(b"base", 4 << 20);
    let before = data(b"before", 1 << 20);
    let after = data(b"after", 1 << 20);
    fs::write(root.join("base.bin"), &base).unwrap();
    fs::write(root.join("edit.bin"), &before).unwrap();
    let first = checkpoint(&source, &root, None);
    fs::write(root.join("edit.bin"), &after).unwrap();
    let second = checkpoint(&source, &root, Some(first));
    let mut cold = Vec::new();
    let mut warm = Vec::new();
    for _ in 0..20 {
        let run = tempfile::tempdir().unwrap();
        let path = run.path().canonicalize().unwrap();
        let store = Store::create(&path.join("store"), ChunkParams::DEFAULT).unwrap();
        let a = measure(
            &source,
            &session,
            &store,
            first,
            &path.join("cold"),
            &before,
        )
        .await;
        let b = measure(
            &source,
            &session,
            &store,
            second,
            &path.join("warm"),
            &after,
        )
        .await;
        assert_eq!(fs::read(path.join("warm/base.bin")).unwrap(), base);
        assert!(a.payload > 5 << 20 && b.payload > 1 << 20 && b.payload < 2 << 20);
        cold.push(a);
        warm.push(b);
    }
    summary("cold", &cold);
    summary("warm", &warm);
}
