//! Prepare two acknowledged results as separate workspaces for a local consumer.

use std::fs;
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};

use fabric_core::id::{JobId, SnapshotId};
use fabric_core::managed::AcceptedCheckpointPair;

use crate::diff::{CheckpointDiffError, verified_manifests};
use crate::durable::temp_path;
use crate::restore::{Durability, RestoreError, RestoreRequest, Verify, open_up, restore};
use crate::store::Store;

const MANIFEST_NAME: &str = "inputs.manifest";
const GIT_LAYOUT_NAME: &str = "git-layout.manifest";
const GIT_STATE_DIR: &str = "git-state";
const GIT_LAYOUT: &[u8] = b"fabric-checkpoint-git-sidecars-v1\na git-state/a\nb git-state/b\n";

/// The base and child jobs a trusted coordinator expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CheckpointInputPlan {
    /// The exact starting snapshot of both child jobs.
    pub base: SnapshotId,
    /// The two distinct expected jobs, in either order.
    pub jobs: [JobId; 2],
}

/// An owned scratch directory with two verified checkpoint copies.
#[derive(Debug)]
pub struct StagedCheckpointInputs {
    root: PathBuf,
    ordered: [AcceptedCheckpointPair; 2],
}

impl StagedCheckpointInputs {
    /// The root holding `a/`, `b/` and `inputs.manifest`.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The input provenance in the same order as `a/` and `b/`.
    #[must_use]
    pub fn ordered(&self) -> &[AcceptedCheckpointPair; 2] {
        &self.ordered
    }
}

impl Drop for StagedCheckpointInputs {
    fn drop(&mut self) {
        if let Err(error) = open_up(&self.root) {
            tracing::warn!(path = %self.root.display(), %error, "could not prepare the staged inputs for deletion");
        }
        if let Err(error) = fs::remove_dir_all(&self.root) {
            tracing::warn!(path = %self.root.display(), %error, "could not remove staged inputs");
        }
    }
}

/// Why the inputs could not be staged.
#[derive(Debug, thiserror::Error)]
pub enum StageInputsError {
    /// Both supplied inputs must match the two distinct expected jobs.
    #[error("the inputs do not match the two distinct expected jobs")]
    Jobs,
    /// Both supplied inputs must use the expected base.
    #[error("the inputs do not share the expected starting checkpoint")]
    Base,
    /// Each workspace must match the captured base's Git/plain type.
    #[error("the input workspaces do not match the starting checkpoint type")]
    WorkspaceType,
    /// A manifest could not be verified.
    #[error(transparent)]
    Checkpoint(#[from] CheckpointDiffError),
    /// A filesystem operation failed.
    #[error("{path}: {source}")]
    Io {
        /// The path used for the operation.
        path: PathBuf,
        /// The filesystem error.
        #[source]
        source: io::Error,
    },
    /// A workspace could not be restored and verified.
    #[error(transparent)]
    Restore(#[from] RestoreError),
}

fn io_error(path: &Path, source: io::Error) -> StageInputsError {
    StageInputsError::Io {
        path: path.to_owned(),
        source,
    }
}

fn manifest_entry(name: &str, pair: AcceptedCheckpointPair) -> String {
    let token = pair.token();
    format!(
        "{name} {} {} {} {}\n",
        token.job,
        token.attempt,
        token.generation.get(),
        pair.result()
    )
}

/// Restore both accepted checkpoint outputs below a caller-owned scratch
/// parent. Source snapshots remain authoritative. Copies support local
/// inspection and require a separate isolation policy for execution.
/// The scratch directory is removed when its returned guard is dropped.
pub fn stage_checkpoint_inputs(
    store: &Store,
    scratch_parent: &Path,
    mut plan: CheckpointInputPlan,
    mut inputs: [AcceptedCheckpointPair; 2],
) -> Result<StagedCheckpointInputs, StageInputsError> {
    plan.jobs.sort_unstable();
    inputs.sort_unstable_by_key(|pair| pair.token().job);
    let jobs = inputs.map(|pair| pair.token().job);
    if jobs[0] == jobs[1] || jobs != plan.jobs {
        return Err(StageInputsError::Jobs);
    }
    if inputs.iter().any(|pair| pair.base() != plan.base) {
        return Err(StageInputsError::Base);
    }
    for pair in &inputs {
        let (base, result) = verified_manifests(store, pair)?;
        let base_format = base.git.as_ref().map(|git| git.index_commit.is_sha256());
        let result_format = result.git.as_ref().map(|git| git.index_commit.is_sha256());
        if base_format != result_format {
            return Err(StageInputsError::WorkspaceType);
        }
    }

    let parent = fs::canonicalize(scratch_parent).map_err(|e| io_error(scratch_parent, e))?;
    let root = temp_path(&parent).with_extension("inputs");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&root)
        .map_err(|e| io_error(&root, e))?;
    let staged = StagedCheckpointInputs {
        root,
        ordered: inputs,
    };
    for (name, pair) in ["a", "b"].into_iter().zip(inputs) {
        restore(
            store,
            &RestoreRequest {
                snapshot: pair.result(),
                target: &staged.root.join(name),
                harness_state: None,
                verify: Verify::All,
                durability: Durability::ProcessCrash,
                carry: &|_| false,
                label: None,
            },
        )?;
    }

    let path = staged.root.join(MANIFEST_NAME);
    let manifest = format!(
        "fabric-checkpoint-inputs-v1\nbase {}\n{}{}",
        plan.base,
        manifest_entry("a", inputs[0]),
        manifest_entry("b", inputs[1])
    );
    fs::write(&path, manifest).map_err(|e| io_error(&path, e))?;
    Ok(staged)
}

/// A published consumer source and the exact pair used to build it.
#[derive(Debug)]
pub struct CheckpointConsumerSource {
    snapshot: SnapshotId,
    pairs: [AcceptedCheckpointPair; 2],
}

impl CheckpointConsumerSource {
    /// The source snapshot and its ordered, authority-validated inputs.
    #[must_use]
    pub const fn into_parts(self) -> (SnapshotId, [AcceptedCheckpointPair; 2]) {
        (self.snapshot, self.pairs)
    }
}

/// Failure to assemble a checkpoint consumer source.
#[derive(Debug, thiserror::Error)]
pub enum ConsumerSourceError {
    /// A restored Git directory was unsuitable for relocation.
    #[error("the restored Git metadata cannot be relocated safely: {path}")]
    GitMetadata {
        /// The refused relative metadata path.
        path: PathBuf,
    },
    /// The staging tree did not survive capture with all workspace content.
    #[error("checkpoint consumer source did not preserve the staged workspace")]
    Incomplete,
    /// The private staging directory could not be prepared.
    #[error(transparent)]
    Filesystem(#[from] io::Error),
    /// The staged inputs could not be restored.
    #[error(transparent)]
    Stage(#[from] StageInputsError),
    /// A manifest or source object could not be read or published.
    #[error(transparent)]
    Store(#[from] crate::store::StoreError),
    /// The private stage could not be captured.
    #[error(transparent)]
    Capture(#[from] crate::capture::CaptureError),
}

/// Assemble and publish a snapshot of two workspaces and their provenance.
/// In Git mode the restored metadata lives at `git-state/a` and
/// `git-state/b`, referenced by `git-layout.manifest`. Consumers can pass
/// those paths and the corresponding worktrees to Git explicitly. The
/// authority calls this before its journal write transaction.
pub fn assemble_checkpoint_consumer_source(
    store: &mut Store,
    plan: CheckpointInputPlan,
    pairs: [AcceptedCheckpointPair; 2],
    job: JobId,
    node: fabric_core::id::NodeId,
    at_ms: u64,
) -> Result<CheckpointConsumerSource, ConsumerSourceError> {
    use crate::capture::{CaptureRequest, UnmeasuredKeys, capture};
    use crate::policy::IgnorePolicy;

    let mut ordered = pairs;
    ordered.sort_unstable_by_key(|pair| pair.token().job);
    let [a, b] = ordered.map(|pair| store.manifest(pair.result()));
    let [a, b] = [a?, b?];
    let has_git = a.git.is_some();
    let staged = stage_checkpoint_inputs(store, &std::env::temp_dir(), plan, ordered)?;
    if has_git {
        relocate_git_sidecars(staged.root())?;
    }
    let captured = capture(
        store,
        &CaptureRequest {
            root: staged.root(),
            job_id: job,
            created_by: node,
            created_at: at_ms,
            parent: None,
            policy: &IgnorePolicy::default(),
            carry_keys: &UnmeasuredKeys,
            harness_state: None,
            env_spec: None,
            allow_large_untracked: false,
        },
    )?;
    if has_git {
        ensure_git_source_complete(&captured)?;
    } else {
        verify_plain_sources(&captured, &a, &b)?;
    }
    if !contains_entry(&captured, MANIFEST_NAME) {
        return Err(ConsumerSourceError::Incomplete);
    }
    let snapshot = store.publish(&captured.manifest)?;
    Ok(CheckpointConsumerSource {
        snapshot,
        pairs: ordered,
    })
}

fn contains_entry(captured: &crate::capture::Captured, path: &str) -> bool {
    captured
        .manifest
        .files
        .iter()
        .any(|entry| entry.rel_path.as_str() == path)
}

fn verify_plain_sources(
    captured: &crate::capture::Captured,
    a: &fabric_core::snapshot::SnapshotManifest,
    b: &fabric_core::snapshot::SnapshotManifest,
) -> Result<(), ConsumerSourceError> {
    // Staging carries no caches. Verify that capture kept every workspace
    // entry with its original bytes, type and mode under the correct label.
    for (label, result) in [("a", a), ("b", b)] {
        let mut actual = captured.manifest.files.iter().filter_map(|entry| {
            let path = entry
                .rel_path
                .as_str()
                .strip_prefix(label)?
                .strip_prefix('/')?;
            Some((path, &entry.kind, entry.mode))
        });
        let expected = crate::diff::workspace_entries(result)
            .map(|entry| (entry.rel_path.as_str(), &entry.kind, entry.mode));
        if !actual.by_ref().eq(expected) {
            return Err(ConsumerSourceError::Incomplete);
        }
    }
    Ok(())
}

fn relocate_git_sidecars(root: &Path) -> Result<(), ConsumerSourceError> {
    let sidecars = root.join(GIT_STATE_DIR);
    fs::create_dir(&sidecars)?;
    for label in ["a", "b"] {
        let worktree = root.join(label);
        let git = worktree.join(".git");
        if !fs::symlink_metadata(&git)?.is_dir() {
            return Err(ConsumerSourceError::GitMetadata {
                path: Path::new(label).join(".git"),
            });
        }

        // Restore initializes this Git directory and generates its index and
        // packs. It writes only the manifest's validated config projection.
        // Discard template hooks and the unused repository description.
        let hooks = git.join("hooks");
        if hooks.exists() {
            fs::remove_dir_all(hooks)?;
        }
        let description = git.join("description");
        if description.exists() {
            fs::remove_file(description)?;
        }
        for name in [
            "objects/info/alternates",
            "objects/info/http-alternates",
            "commondir",
        ] {
            let path = git.join(name);
            match path.symlink_metadata() {
                Ok(_) => {
                    return Err(ConsumerSourceError::GitMetadata {
                        path: Path::new(label).join(name),
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
        }

        let permissions = fs::metadata(&worktree)?.permissions();
        let mode = permissions.mode();
        if mode & 0o200 == 0 {
            fs::set_permissions(&worktree, PermissionsExt::from_mode(mode | 0o200))?;
        }
        let moved = fs::rename(git, sidecars.join(label));
        fs::set_permissions(&worktree, permissions)?;
        moved?;
    }
    fs::write(root.join(GIT_LAYOUT_NAME), GIT_LAYOUT)?;
    Ok(())
}

fn ensure_git_source_complete(
    captured: &crate::capture::Captured,
) -> Result<(), ConsumerSourceError> {
    let report = &captured.report;
    if captured.manifest.git.is_some()
        || !report.denied.is_empty()
        || !report.excluded.is_empty()
        || !report.special_files.is_empty()
        || !report.unreadable.is_empty()
        || !report.nested_repositories.is_empty()
        || !contains_entry(captured, GIT_LAYOUT_NAME)
        || [
            "git-state/a/HEAD",
            "git-state/a/index",
            "git-state/b/HEAD",
            "git-state/b/index",
        ]
        .iter()
        .any(|path| !contains_entry(captured, path))
    {
        return Err(ConsumerSourceError::Incomplete);
    }
    Ok(())
}
