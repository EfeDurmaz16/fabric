//! Local batch index. The authority owns all decisions. The index holds no goals.
use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use fabric_client::{
    Client,
    api::{ManagedSource, Request},
};
use fabric_core::{
    id::{ChunkId, JobId, SnapshotId},
    managed::{OperationKey, launch::DIRECT_CODEX_MODEL},
};
use fabric_harness::ModelName;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{AdmissionFailure, Submitted, source, submit_one};
use crate::{Notes, contract, harness_arg};

#[derive(Debug, clap::Args)]
pub(crate) struct Direct {
    /// Submit an unchanged preview from this project without replanning.
    #[arg(long, conflicts_with_all = ["manifest", "goals", "model", "plan"], value_name = "DIGEST")]
    approve: Option<String>,
    /// An independent task. Repeat for parallel jobs on the same snapshot.
    #[arg(
        long = "goal",
        group = "goal_source",
        value_name = "TEXT",
        conflicts_with = "manifest"
    )]
    goals: Vec<String>,
    /// Project root. Defaults to the current directory.
    #[arg(long, requires = "goals", conflicts_with_all = ["approve", "agents"])]
    repo: Option<PathBuf>,
    /// Select only these regular files from disk instead of Git HEAD.
    #[arg(long, requires = "goals", conflicts_with_all = ["approve", "agents"], value_name = "FILE")]
    include: Vec<PathBuf>,
    /// Harness to launch for every goal. Defaults to codex.
    #[arg(long, requires = "goals", conflicts_with_all = ["approve", "agents"])]
    harness: Option<String>,
    /// Codex model for each goal. Defaults to the runner's Codex configuration.
    #[arg(long, requires = "goal_source", value_name = "NAME", value_parser = ModelName::parse)]
    pub(crate) model: Option<ModelName>,
    /// Set an explicit replay key. Change it for a fresh batch.
    #[arg(long, requires = "goals", conflicts_with_all = ["approve", "agents"])]
    operation_key: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Index {
    fingerprint: String,
    base: String,
    jobs: Vec<String>,
}

fn directory() -> Result<PathBuf> {
    Ok(crate::state_dir(&crate::home()?)?.root().join("batches"))
}

fn read(batch: &str) -> Result<Index> {
    ensure!(
        batch.parse::<ChunkId>()?.to_string() == batch,
        "invalid batch ID"
    );
    let path = directory()?.join(batch);
    let index: Index = serde_json::from_slice(
        &fs::read(path).context("read local batch on the submitting authority")?,
    )?;
    ensure!(index.jobs.len() <= 1000, "invalid batch size");
    for job in &index.jobs {
        job.parse::<JobId>()?;
    }
    Ok(index)
}

pub(crate) fn batch_jobs(batch: &str) -> Result<Vec<String>> {
    let jobs = read(batch)?.jobs;
    ensure!(
        !jobs.is_empty(),
        "no acknowledged jobs yet, retry the original submission"
    );
    Ok(jobs)
}

pub(crate) fn batch_base(batch: &str) -> Result<SnapshotId> {
    Ok(read(batch)?.base.parse()?)
}

fn persist(path: &Path, index: &Index) -> Result<()> {
    let parent = path.parent().context("batch directory")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut tmp, index)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)?;
    File::open(parent)?.sync_all()?;
    Ok(())
}

pub(super) fn fingerprint(
    staged: &source::Staged,
    harness: &str,
    goals: &[String],
    model: Option<&ModelName>,
) -> Result<String> {
    let mut entries = Vec::new();
    for name in &staged.files {
        let path = staged.path().join(name);
        let executable = fs::metadata(&path)?.permissions().mode() & 0o111 != 0;
        entries.push((name, executable, ChunkId::of(&fs::read(path)?).to_string()));
    }
    // Existing submissions must keep their key when no override was requested.
    let input = ("direct-v1", harness, goals, entries);
    let bytes = match model {
        None => serde_json::to_vec(&input)?,
        Some(name) => serde_json::to_vec(&("codex-model-v1", name.as_str(), input))?,
    };
    Ok(ChunkId::of(&bytes).to_string())
}

pub(crate) async fn direct(
    client: &Client,
    args: Direct,
    plan: bool,
    follow: bool,
    run: &contract::Run,
) -> Result<ExitCode> {
    if let Some(digest) = args.approve {
        return super::planner::approve(client, &digest, follow, run).await;
    }
    ensure!(
        (1..=1000).contains(&args.goals.len()) && args.goals.iter().all(|g| !g.trim().is_empty()),
        "expected 1 to 1000 nonempty goals"
    );
    let harness = args.harness.as_deref().unwrap_or("codex");
    let kind = harness_arg(harness).map_err(anyhow::Error::msg)?;
    ensure!(
        args.model.is_none() || kind == fabric_core::harness::HarnessKind::Codex,
        "--model requires the codex harness"
    );
    let key = args
        .operation_key
        .as_deref()
        .map(OperationKey::parse)
        .transpose()?;
    if !plan {
        client
            .node_id(|_| {})
            .await
            .map_err(crate::Refused::from_client)?;
    }
    let root = args
        .repo
        .as_deref()
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let staged = source::stage(&root, &args.include)?;
    let fingerprint = fingerprint(&staged, harness, &args.goals, args.model.as_ref())?;
    let batch = key.map_or_else(
        || fingerprint.clone(),
        |k| ChunkId::of(format!("key:{}", k.as_str()).as_bytes()).to_string(),
    );
    if plan {
        let mut doc = json!({"batch":batch,"files":staged.files,"goals":args.goals.len(),"mode":"automatic","submitted":false});
        if let Some(model) = &args.model {
            doc["model"] = json!(model.as_str());
        }
        if run.modes.json {
            contract::print_document(run.modes, &doc)?;
        } else {
            Notes::Stdout.print(&[format!(
                "Offline plan for {} jobs, {} files. Nothing submitted.",
                args.goals.len(),
                staged.files.len()
            )])?;
            if let Some(model) = &args.model {
                Notes::Stdout.print(&[format!("Codex model: {}", model.as_str())])?;
            }
            for name in &staged.files {
                Notes::Stdout.print(&[format!("  {name:?}")])?;
            }
        }
        return Ok(ExitCode::SUCCESS);
    }
    submit_staged(
        client,
        staged,
        args.goals,
        kind,
        BatchIdentity {
            batch,
            fingerprint,
            model: args.model,
        },
        run,
        follow,
    )
    .await
}

pub(super) async fn approved(
    client: &Client,
    staged: source::Staged,
    expected: String,
    goals: Vec<String>,
    model: Option<ModelName>,
    follow: bool,
    run: &contract::Run,
) -> Result<ExitCode> {
    // Pass precisely the staged tree we checked, even if HEAD changes during admission.
    let fingerprint = fingerprint(&staged, "codex", &goals, model.as_ref())?;
    ensure!(
        fingerprint == expected,
        "project inputs changed, preview the objective again"
    );
    submit_staged(
        client,
        staged,
        goals,
        fabric_core::harness::HarnessKind::Codex,
        BatchIdentity {
            batch: expected,
            fingerprint,
            model,
        },
        run,
        follow,
    )
    .await
}

struct BatchIdentity {
    batch: String,
    fingerprint: String,
    model: Option<ModelName>,
}

async fn submit_staged(
    client: &Client,
    staged: source::Staged,
    goals: Vec<String>,
    kind: fabric_core::harness::HarnessKind,
    identity: BatchIdentity,
    run: &contract::Run,
    follow: bool,
) -> Result<ExitCode> {
    let BatchIdentity {
        batch,
        fingerprint,
        model,
    } = identity;
    let acceptance: Vec<_> = model
        .into_iter()
        .map(|name| format!("{DIRECT_CODEX_MODEL}{}", name.as_str()))
        .collect();
    let dir = directory()?;
    if !dir.is_dir() {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir)?;
    }
    let path = dir.join(&batch);
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{batch}.lock")))?;
    lock.try_lock()
        .context("batch submission in progress, retry the same command")?;
    let mut index = if path.try_exists()? {
        let index = read(&batch)?;
        ensure!(
            index.fingerprint == fingerprint,
            "operation key already used with different inputs"
        );
        index
    } else {
        let snapshot = client
            .managed_import(
                crate::system_path(&staged.path().canonicalize()?)?,
                Vec::new(),
                |_| {},
            )
            .await
            .map_err(crate::Refused::from_client)?
            .snapshot;
        let index = Index {
            fingerprint,
            base: snapshot.to_string(),
            jobs: Vec::new(),
        };
        persist(&path, &index)?;
        index
    };
    drop(staged);
    let snapshot = index.base.parse::<SnapshotId>()?;
    run.notes().print(&[format!("Batch {batch}")])?;
    for (i, goal) in goals.into_iter().enumerate() {
        let request = Request::ManagedSubmit {
            operation_key: OperationKey::parse(&format!("direct-fleet-v1:{batch}:{i}"))?,
            goal,
            harness: kind.clone(),
            acceptance: acceptance.clone(),
            source: ManagedSource::Snapshot { snapshot },
            policy: None,
        };
        let id = match submit_one(client, &request, run).await {
            Ok(id) => id.to_string(),
            Err(error) => {
                return Err(AdmissionFailure {
                    key: batch,
                    submitted: Submitted::Direct(index.jobs),
                    error,
                }
                .into());
            }
        };
        if let Some(previous) = index.jobs.get(i) {
            ensure!(previous == &id, "authority changed a job ID");
        } else {
            index.jobs.push(id);
            persist(&path, &index)?;
        }
    }
    drop(lock);
    if follow {
        return super::follow::follow_batch(client, &index.jobs, run, &batch).await;
    }
    if run.modes.json {
        contract::print_document(
            run.modes,
            &json!({"batch":batch,"base":index.base,"jobs":index.jobs}),
        )?;
    } else {
        Notes::Stdout.print(&index.jobs)?;
    }
    Ok(ExitCode::SUCCESS)
}
