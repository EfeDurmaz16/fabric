//! Fork one local snapshot into two private working copies.

use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::{fs, io};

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

pub(crate) fn run(args: &Args, default_store: &Path, run: &contract::Run) -> Result<ExitCode> {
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
    ensure!(
        !run.modes.json || parent.to_str().is_some(),
        "JSON output requires a UTF-8 parent path"
    );
    let store = Store::open(&store_path)?;
    let directory = tempfile::Builder::new()
        .prefix("fabric-fork-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(parent)?;
    for name in ["a", "b"] {
        let target = directory.path().join(name);
        let report = restore(
            &store,
            &RestoreRequest {
                snapshot: args.snapshot,
                target: &target,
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
        check_workspace_links(&target)?;
    }
    let root = directory.path();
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
    let _retained = directory.keep();
    Ok(ExitCode::SUCCESS)
}

// Validate the materialized trees without following links in the directory walk.
// Resolve links one component at a time: a parent component applies *after*
// expanding the preceding symlink. A missing in-tree target may remain dangling.
pub(crate) fn check_workspace_links(root: &Path) -> Result<()> {
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                directories.push(entry.path());
            } else if kind.is_symlink() {
                let mut resolved = directory.strip_prefix(root)?.to_path_buf();
                let mut remaining = 40;
                resolve_link(
                    root,
                    &mut resolved,
                    &fs::read_link(entry.path())?,
                    &mut remaining,
                )
                .with_context(|| format!("check fork symlink {}", entry.path().display()))?;
            }
        }
    }
    Ok(())
}

fn resolve_link(
    root: &Path,
    resolved: &mut PathBuf,
    target: &Path,
    remaining: &mut u8,
) -> Result<()> {
    for component in target.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => ensure!(resolved.pop(), "symlink escapes the workspace"),
            Component::Normal(name) => {
                resolved.push(name);
                let path = root.join(&*resolved);
                match fs::symlink_metadata(&path) {
                    Ok(meta) if meta.is_symlink() => {
                        ensure!(*remaining > 0, "too many nested symlinks");
                        *remaining -= 1;
                        resolved.pop();
                        resolve_link(root, resolved, &fs::read_link(path)?, remaining)?;
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err.into()),
                }
            }
            _ => anyhow::bail!("absolute symlink target"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parent_components_apply_to_expanded_targets() -> Result<()> {
        let root = tempfile::tempdir()?;
        fs::create_dir_all(root.path().join("data/nested"))?;
        std::os::unix::fs::symlink("data/nested", root.path().join("current"))?;
        let mut resolved = PathBuf::new();
        resolve_link(
            root.path(),
            &mut resolved,
            Path::new("current/../next"),
            &mut 40,
        )?;
        assert_eq!(resolved, Path::new("data/next"));
        let mut resolved = PathBuf::new();
        assert!(resolve_link(root.path(), &mut resolved, Path::new(".."), &mut 40).is_err());
        Ok(())
    }
}
