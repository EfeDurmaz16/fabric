//! Produce or restore a native Fabric checkpoint for the Workflow example.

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
    match args.as_slice() {
        [command, store, job, workspace] if command == "capture" => {
            let mut store = Store::create(
                Path::new(store),
                ChunkParams::new(64 << 10, 4 << 10, 16 << 10, 64 << 10, 3)?,
            )?;
            let root = std::fs::canonicalize(workspace)?;
            let mut policy = IgnorePolicy::default();
            policy.load_fabricignore(&root)?;
            let captured = capture(
                &store,
                &CaptureRequest {
                    root: &root,
                    job_id: job.parse()?,
                    created_by: NodeId::from_bytes([0; 32]),
                    created_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis().try_into()?,
                    parent: None,
                    policy: &policy,
                    carry_keys: &UnmeasuredKeys,
                    harness_state: None,
                    env_spec: None,
                    allow_large_untracked: false,
                },
            )?;
            let snapshot = store.publish(&captured.manifest)?;
            writeln!(io::stdout(), "{snapshot}")?;
        }
        [command, store, job, snapshot, target] if command == "restore" => {
            let store = Store::open(Path::new(store))?;
            let snapshot = snapshot.parse()?;
            if store.manifest(snapshot)?.job_id != job.parse::<JobId>()? {
                return Err("checkpoint belongs to a different Fabric job".into());
            }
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
        }
        _ => return Err("usage: workflow_checkpoint capture STORE JOB WORKSPACE | restore STORE JOB SNAPSHOT TARGET".into()),
    }
    Ok(())
}
