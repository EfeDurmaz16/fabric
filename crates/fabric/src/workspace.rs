//! Local versioned workspaces. Store's exclusive lock covers the whole
//! read, verify and publish operation, including the two heads of an accept.

use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, ensure};
use fabric_core::id::{JobId, RecordHash, SnapshotId};
use fabric_net::identity::NodeIdentity;
use fabric_store::capture::{CaptureRequest, UnmeasuredKeys, capture};
use fabric_store::objects::ChunkParams;
use fabric_store::policy::IgnorePolicy;
use fabric_store::restore::{Durability, RestoreRequest, Verify, restore};
use fabric_store::store::{Store, StoreError};
use fabricd::paths::StateDir;
use rustix::fs::{CWD, RenameFlags, renameat_with};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{Notes, checkpoint_fork::check_workspace_links, contract};

#[derive(Debug, clap::Subcommand)]
#[command(defer = true)]
pub(crate) enum Command {
    /// Save a directory as the first version of a local workspace.
    Create {
        /// Local workspace name.
        name: String,
        /// Directory to capture.
        #[arg(long)]
        path: PathBuf,
    },
    /// Save a directory only if the workspace still has this head.
    Save {
        /// Local workspace name.
        name: String,
        /// Current workspace version digest.
        #[arg(long)]
        base: RecordHash,
        /// Directory to capture.
        #[arg(long)]
        path: PathBuf,
    },
    /// List immutable versions, oldest first.
    History {
        /// Local workspace name.
        name: String,
    },
    /// Verify and restore a version into a new directory.
    Restore {
        /// Local workspace name.
        name: String,
        /// Workspace version digest from history.
        #[arg(long = "revision", alias = "snapshot", value_name = "VERSION")]
        snapshot: RecordHash,
        /// New directory in an existing parent.
        #[arg(long)]
        path: PathBuf,
    },
    /// Create an independent workspace sharing the selected snapshot.
    Fork {
        /// Local workspace name.
        name: String,
        /// Workspace version digest from history.
        #[arg(long = "revision", alias = "snapshot", value_name = "VERSION")]
        snapshot: RecordHash,
        /// Name of the new workspace.
        #[arg(long)]
        branch: String,
    },
    /// Advance the target to the exact reviewed result of a direct fork.
    Accept {
        /// Local workspace name.
        name: String,
        /// Expected target version digest.
        #[arg(long)]
        base: RecordHash,
        /// Name of the fork.
        #[arg(long)]
        branch: String,
        /// Reviewed version digest of the fork.
        #[arg(long)]
        candidate: RecordHash,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    workspace: String,
    version: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Revision {
    workspace: String,
    version: String,
    snapshot: String,
    parent: Option<String>,
    // Source of a fork when parent is absent, accepted version otherwise.
    source: Option<Source>,
}

impl Revision {
    fn digest(&self) -> Result<String> {
        let bytes = serde_json::to_vec(&(
            "fabric-workspace-v1",
            &self.workspace,
            &self.snapshot,
            &self.parent,
            &self.source,
        ))?;
        Ok(RecordHash::of(&bytes).to_string())
    }

    fn reference(&self) -> Source {
        Source {
            workspace: self.workspace.clone(),
            version: self.version.clone(),
        }
    }
}

fn head(history: &[Revision]) -> Result<&Revision> {
    history.last().context("workspace has no versions")
}

fn revision(history: &[Revision], id: RecordHash) -> Result<&Revision> {
    let digest = id.to_string();
    history
        .iter()
        .find(|item| item.version == digest)
        .context("unknown workspace version")
}

fn private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let meta = fs::symlink_metadata(path)?;
    let group_or_other = meta.mode() & 0o077;
    ensure!(
        meta.is_dir() && meta.uid() == rustix::process::geteuid().as_raw() && group_or_other == 0,
        "workspace state requires a private directory owned by this user: {}",
        path.display()
    );
    Ok(())
}

struct Registry {
    state: PathBuf,
    root: PathBuf,
    store: Store,
}

impl Registry {
    fn open(state: &StateDir) -> Result<Self> {
        let state: PathBuf = state.root().components().collect();
        private_dir(&state)?;
        let state = state.canonicalize()?;
        let root = state.join("workspaces");
        private_dir(&root)?;
        let path = root.join("store");
        private_dir(&path)?;
        let store = match Store::open(&path) {
            Err(StoreError::NotAStore { .. }) => match Store::create(&path, ChunkParams::DEFAULT) {
                // Another first caller may have initialized it while we waited.
                Err(StoreError::AlreadyAStore { .. }) => Store::open(&path)?,
                result => result?,
            },
            result => result?,
        };
        Ok(Self { state, root, store })
    }

    fn file(&self, name: &str) -> Result<PathBuf> {
        ensure!(
            (1..=64).contains(&name.len())
                && name.bytes().all(|b| b.is_ascii_lowercase()
                    || b.is_ascii_digit()
                    || matches!(b, b'_' | b'-')),
            "workspace name requires 1 to 64 lowercase letters, digits, underscores or hyphens"
        );
        Ok(self.root.join(format!("{name}.json")))
    }

    fn history(&self, name: &str) -> Result<Vec<Revision>> {
        let file = self.file(name)?;
        ensure!(
            fs::symlink_metadata(&file)
                .context("unknown workspace")?
                .is_file(),
            "invalid workspace history"
        );
        let rows: Vec<Revision> = serde_json::from_slice(&fs::read(file)?)?;
        head(&rows)?;
        let mut parent = None;
        for item in &rows {
            ensure!(
                item.workspace == name
                    && item.parent.as_ref() == parent
                    && item.digest()? == item.version,
                "workspace history failed verification"
            );
            parent = Some(&item.version);
        }
        Ok(rows)
    }

    fn append(
        &self,
        name: &str,
        mut history: Vec<Revision>,
        snapshot: SnapshotId,
        source: Option<Source>,
    ) -> Result<Vec<Revision>> {
        let path = self.file(name)?;
        let mut item = Revision {
            workspace: name.to_owned(),
            version: String::new(),
            snapshot: snapshot.to_string(),
            parent: history.last().map(|v| v.version.clone()),
            source,
        };
        item.version = item.digest()?;
        history.push(item);
        fabric_store::write_atomic(&path, &serde_json::to_vec(&history)?)?;
        Ok(history)
    }

    fn save(&mut self, name: &str, path: &Path, base: Option<RecordHash>) -> Result<Vec<Revision>> {
        let history = if let Some(base) = base {
            let rows = self.history(name)?;
            ensure!(
                head(&rows)?.version == base.to_string(),
                "stale workspace base"
            );
            rows
        } else {
            ensure!(!self.file(name)?.try_exists()?, "workspace already exists");
            vec![]
        };
        let root = path.canonicalize()?;
        ensure!(
            !root.starts_with(&self.state) && !self.state.starts_with(&root),
            "source overlaps Fabric state"
        );
        check_workspace_links(&root)?;
        let mut policy = IgnorePolicy::default();
        policy.load_fabricignore(&root)?;
        let created_by = NodeIdentity::load_or_generate(&self.root.join("writer.key"))?.node_id();
        // The capture format needs a private Git ref namespace. This does
        // not register a job or borrow the authority's identity.
        let namespace =
            RecordHash::of(format!("workspace:{created_by}:{name}").as_bytes()).to_bytes();
        let captured = capture(
            &self.store,
            &CaptureRequest {
                root: &root,
                job_id: JobId::from_bytes(namespace[..16].try_into()?),
                created_by,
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
        let report = captured.report;
        ensure!(
            report.tracked_secrets.is_empty() && report.stashed_secrets.is_empty(),
            "tracked or stashed paths match secret policy"
        );
        ensure!(
            report.unreadable.is_empty() && report.escaping_symlinks.is_empty(),
            "unreadable paths or escaping links in capture"
        );
        if let Some(path) = report.nested_repositories.first() {
            anyhow::bail!("nested repository at {path} would be omitted or incomplete");
        }
        if let Some(path) = report.filtered.first() {
            anyhow::bail!("filtered file at {path} would restore with different bytes");
        }
        let snapshot = self.store.publish(&captured.manifest)?;
        self.verify(snapshot, None)?;
        self.append(name, history, snapshot, None)
    }

    // Every captured snapshot has a full Git bundle. Read all objects
    // even on a warm bundle cache, then prove materialization in isolation.
    fn verify(&self, snapshot: SnapshotId, destination: Option<&Path>) -> Result<()> {
        let manifest = self.store.manifest(snapshot)?;
        for id in Store::data_chunks(&manifest) {
            self.store.objects().read(id)?;
        }
        let parent = if let Some(path) = destination {
            let dir = path.parent().context("invalid restore path")?;
            let dir = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            };
            let parent = dir.canonicalize()?;
            ensure!(
                !parent.starts_with(&self.state),
                "cannot restore inside Fabric state"
            );
            parent
        } else {
            self.root.clone()
        };
        let scratch = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&parent)?;
        let target = scratch.path().join("tree");
        let report = restore(
            &self.store,
            &RestoreRequest {
                snapshot,
                target: &target,
                harness_state: None,
                verify: Verify::All,
                durability: Durability::ProcessCrash,
                carry: &|_| true,
                label: None,
            },
        )?;
        ensure!(
            report.escaping_symlinks.is_empty(),
            "escaping symlink in workspace"
        );
        check_workspace_links(&target)?;
        if let Some(path) = destination {
            let path = parent.join(path.file_name().context("invalid restore path")?);
            renameat_with(CWD, &target, CWD, path, RenameFlags::NOREPLACE)
                .context("restore needs a new path")?;
        }
        Ok(())
    }

    fn accept(
        &self,
        name: &str,
        base: RecordHash,
        branch: &str,
        candidate: RecordHash,
    ) -> Result<Vec<Revision>> {
        let history = self.history(name)?;
        let target = head(&history)?;
        let fork = self.history(branch)?;
        let result = revision(&fork, candidate)?;
        let original = revision(&history, base)?;
        ensure!(
            fork.len() > 1
                && fork[0].source == Some(original.reference())
                && fork[0].snapshot == original.snapshot,
            "candidate is not from a direct fork of this base"
        );
        self.verify(original.snapshot.parse()?, None)?;
        self.verify(result.snapshot.parse()?, None)?;
        let source = Some(result.reference());
        if target.parent.as_ref() == Some(&original.version)
            && target.source == source
            && target.snapshot == result.snapshot
        {
            // The writer may have lost its reply after the atomic rename.
            return Ok(history);
        }
        ensure!(
            target.version == original.version,
            "stale target workspace version"
        );
        ensure!(result.version == head(&fork)?.version, "stale fork version");
        self.append(name, history, result.snapshot.parse()?, source)
    }

    fn execute(&mut self, command: &Command) -> Result<Vec<Revision>> {
        match command {
            Command::Create { name, path } => self.save(name, path, None),
            Command::Save { name, path, base } => self.save(name, path, Some(*base)),
            Command::History { name } => self.history(name),
            Command::Restore {
                name,
                snapshot,
                path,
            } => {
                let mut history = self.history(name)?;
                let item = revision(&history, *snapshot)?;
                self.verify(item.snapshot.parse()?, Some(path))?;
                history.retain(|v| v.version == snapshot.to_string());
                Ok(history)
            }
            Command::Fork {
                name,
                snapshot,
                branch,
            } => {
                ensure!(
                    !self.file(branch)?.try_exists()?,
                    "workspace already exists"
                );
                let history = self.history(name)?;
                let origin = revision(&history, *snapshot)?;
                let snapshot = origin.snapshot.parse()?;
                self.verify(snapshot, None)?;
                self.append(branch, vec![], snapshot, Some(origin.reference()))
            }
            Command::Accept {
                name,
                base,
                branch,
                candidate,
            } => self.accept(name, *base, branch, *candidate),
        }
    }
}

pub(crate) fn run(state: &StateDir, command: &Command, run: &contract::Run) -> Result<ExitCode> {
    let history = Registry::open(state)?.execute(command)?;
    let current = head(&history)?;
    let all = matches!(command, Command::History { .. });
    if run.modes.json {
        let mut document = serde_json::to_value(current)?;
        if all {
            document["versions"] = json!(history);
        }
        contract::print_document(run.modes, &document)?;
    } else {
        let entries = if all {
            history.as_slice()
        } else {
            std::slice::from_ref(current)
        };
        for item in entries {
            Notes::Stdout.print(&[format!(
                "{} {} snapshot {}",
                item.workspace, item.version, item.snapshot
            )])?;
        }
    }
    Ok(ExitCode::SUCCESS)
}
