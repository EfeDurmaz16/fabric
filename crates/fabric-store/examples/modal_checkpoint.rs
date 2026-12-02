//! Capture and verify a native Fabric workspace checkpoint for the Modal example.

use std::error::Error;
use std::io::{self, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use fabric_core::id::{JobId, NodeId};
use fabric_store::capture::{CaptureRequest, UnmeasuredKeys, capture};
use fabric_store::objects::ChunkParams;
use fabric_store::policy::IgnorePolicy;
use fabric_store::restore::{Durability, RestoreRequest, Verify, restore};
use fabric_store::store::Store;

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [source, target, store] = args.as_slice() else {
        return Err("usage: modal_checkpoint SOURCE TARGET STORE".into());
    };

    let mut store = Store::create(
        Path::new(store),
        ChunkParams::new(64 << 10, 4 << 10, 16 << 10, 64 << 10, 3)?,
    )?;
    let root = std::fs::canonicalize(source)?;
    let mut policy = IgnorePolicy::default();
    policy.load_fabricignore(&root)?;
    let captured = capture(
        &store,
        &CaptureRequest {
            root: &root,
            job_id: JobId::from_bytes([1; 16]),
            created_by: NodeId::from_bytes([0; 32]),
            created_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)?
                .as_millis()
                .try_into()?,
            parent: None,
            policy: &policy,
            carry_keys: &UnmeasuredKeys,
            harness_state: None,
            env_spec: None,
            allow_large_untracked: false,
        },
    )?;
    let snapshot = store.publish(&captured.manifest)?;
    restore(
        &store,
        &RestoreRequest {
            snapshot,
            target: Path::new(target),
            harness_state: None,
            verify: Verify::All,
            durability: Durability::ProcessCrash,
            carry: &|_| false,
            label: None,
        },
    )?;
    writeln!(io::stdout(), "{snapshot}")?;
    Ok(())
}
