//! Fork one local snapshot into two private working copies.

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use fabric_core::id::SnapshotId;
use fabric_store::restore::{Durability, RestoreRequest, Verify, restore};
use fabric_store::store::Store;
use serde_json::json;

use crate::{Notes, contract};

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// The exact snapshot digest to restore twice.
    snapshot: SnapshotId,
    /// Existing directory in which to create a private fork directory.
    #[arg(long)]
    parent: PathBuf,
    /// Existing store, offline. Defaults to this node's store.
    #[arg(long)]
    store: Option<PathBuf>,
}

pub(crate) fn run(args: Args, default_store: &Path, run: &contract::Run) -> Result<ExitCode> {
    let store_path = args
        .store
        .as_deref()
        .unwrap_or(default_store)
        .canonicalize()?;
    let parent = args.parent.canonicalize()?;
    ensure!(
        !parent.starts_with(&store_path),
        "fork parent is inside the store"
    );
    let store = Store::open(&store_path)?;
    let directory = tempfile::Builder::new()
        .prefix("fabric-fork-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    for name in ["a", "b"] {
        let report = restore(
            &store,
            &RestoreRequest {
                snapshot: args.snapshot,
                target: &directory.path().join(name),
                harness_state: None,
                verify: Verify::All,
                durability: Durability::ProcessCrash,
                carry: &|_| true,
                label: None,
            },
        )
        .with_context(|| format!("restore fork workspace {name}"))?;
        ensure!(
            report.escaping_symlinks.is_empty(),
            "workspace contains a symlink that escapes its root"
        );
    }
    let root = directory.keep();
    if run.modes.json {
        contract::print_document(
            run.modes,
            &json!({
                "snapshot": args.snapshot.to_string(), "a": root.join("a"), "b": root.join("b")
            }),
        )?;
    } else {
        Notes::Stdout.print(&[root.display().to_string()])?;
    }
    Ok(ExitCode::SUCCESS)
}
