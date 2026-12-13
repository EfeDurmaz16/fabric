//! Local batch index. The authority owns all decisions. The index holds no goals.
use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use fabric_client::{
    Client,
    api::{ManagedPolicy, ManagedSource, RecoveryName, Request},
};
use fabric_core::{
    id::{ChunkId, JobId, NodeId, SnapshotId},
    managed::{
        OperationKey,
        launch::{DIRECT_CAPSULE_AUTO, DIRECT_CODEX_MODEL},
    },
};
use fabric_harness::ModelName;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{AdmissionFailure, PolicyArgs, Submitted, source, submit_one};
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
    /// Codex model for planning and all jobs except a fixed --capsule-last goal.
    #[arg(long, requires = "goal_source", value_name = "NAME", value_parser = ModelName::parse)]
    pub(super) model: Option<ModelName>,
    /// Assign the last of at least two planned goals to a paid Capsule primary.
    #[arg(long, group = "capacity", requires_all = ["agents", "capsule_model", "replay_safe"], value_name = "NODE")]
    capsule_last: Option<NodeId>,
    /// Codex model on the Capsule worker for the final goal.
    #[arg(long, requires = "capsule_last", value_name = "NAME", value_parser = ModelName::parse)]
    capsule_model: Option<ModelName>,
    /// Select goals in a saved preview without calling the planner again.
    #[arg(long, group = "plan_source", requires = "capsule_auto", conflicts_with_all = ["manifest", "goals", "approve", "plan", "follow"], value_name = "DIGEST")]
    from_plan: Option<String>,
    /// Prefer existing runners. Allow one paid Capsule start for selected goals.
    #[arg(long, group = "capacity", requires_all = ["plan_source", "eligible_goal", "replay_safe"], value_name = "NODE")]
    capsule_auto: Option<NodeId>,
    /// Goal number eligible for Capsule, starting at 1. Repeat to select more.
    #[arg(long, requires = "capsule_auto", value_name = "N", value_parser = clap::value_parser!(u8).range(1..=10))]
    eligible_goal: Vec<u8>,
    /// Confirm selected goals can restart from an acknowledged checkpoint.
    #[arg(long, requires = "capacity")]
    replay_safe: bool,
    /// Set an explicit replay key. Change it for a fresh batch.
    #[arg(long, requires = "goals", conflicts_with_all = ["approve", "agents"])]
    operation_key: Option<String>,
}

// Kept in the digest alongside the model and ordered goals. The planner
// can propose text only. The operator supplies all placement decisions.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Capsule {
    pub(super) primary: String,
    pub(super) model: String,
    pub(super) goal_index: usize,
    replay_safe: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Automatic {
    pub(super) primary: String,
    pub(super) model: String,
    pub(super) goal_indices: Vec<usize>,
    pub(super) max_starts: u16,
    replay_safe: bool,
}

impl Automatic {
    pub(super) fn bind(&self, base: &str) -> Result<String> {
        let routed = serde_json::to_vec(&("direct-automatic-v1", base, self))?;
        Ok(ChunkId::of(&routed).to_string())
    }

    fn validate(&self, count: usize, model: Option<&ModelName>) -> Result<()> {
        let primary = self.primary.parse::<NodeId>()?;
        ensure!(
            primary.to_string() == self.primary
                && self.max_starts == 1
                && self.replay_safe
                && model.is_some_and(|name| name.as_str() == self.model),
            "automatic placement requires a single primary, the same Codex model and replay consent"
        );
        ensure!(
            self.goal_indices.last().is_some_and(|i| *i < count)
                && self.goal_indices.windows(2).all(|pair| pair[0] < pair[1]),
            "choose distinct --eligible-goal numbers from 1 to {count}"
        );
        Ok(())
    }
}

impl Direct {
    pub(super) fn automatic(
        &self,
        count: usize,
        model: Option<&ModelName>,
    ) -> Result<Option<Automatic>> {
        let Some(primary) = self.capsule_auto else {
            return Ok(None);
        };
        let mut goal_indices: Vec<_> = self
            .eligible_goal
            .iter()
            .map(|n| usize::from(n - 1))
            .collect();
        goal_indices.sort_unstable();
        let route = Automatic {
            primary: primary.to_string(),
            model: model
                .context("preview with --model NAME before using --capsule-auto")?
                .as_str()
                .to_owned(),
            goal_indices,
            max_starts: 1,
            replay_safe: self.replay_safe,
        };
        route.validate(count, model)?;
        Ok(Some(route))
    }

    pub(super) fn capsule(&self, count: u8) -> Result<Option<Capsule>> {
        let Some(primary) = self.capsule_last else {
            return Ok(None);
        };
        ensure!(count >= 2, "--capsule-last requires at least two agents");
        ensure!(self.replay_safe, "Capsule requires --replay-safe");
        let model = self
            .capsule_model
            .as_ref()
            .context("missing --capsule-model")?;
        Ok(Some(Capsule {
            primary: primary.to_string(),
            model: model.as_str().to_owned(),
            goal_index: usize::from(count - 1),
            replay_safe: true,
        }))
    }
}

#[derive(Serialize, Deserialize)]
struct Index {
    fingerprint: String,
    base: String,
    // An earlier goal can still be pending while a later, restricted goal runs.
    jobs: Vec<Option<String>>,
}

impl Index {
    fn acknowledged(self) -> Vec<String> {
        self.jobs.into_iter().flatten().collect()
    }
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
    for job in index.jobs.iter().flatten() {
        job.parse::<JobId>()?;
    }
    Ok(index)
}

pub(crate) fn batch_jobs(batch: &str) -> Result<Vec<String>> {
    // Watch and review use positions as goal numbers. Compressing a gap
    // would mislabel siblings and could report success after a lost reply.
    let jobs: Vec<String> = read(batch)?.jobs.into_iter().collect::<Option<_>>()
        .context("batch admission incomplete, use fabric ps to inspect known jobs and retry the original submission")?;
    ensure!(
        !jobs.is_empty(),
        "no acknowledged jobs yet, retry the original submission"
    );
    Ok(jobs)
}

pub(crate) fn batch_base(batch: &str) -> Result<SnapshotId> {
    let index = read(batch)?;
    ensure!(
        index.jobs.iter().all(Option::is_some),
        "batch admission incomplete, retry the original submission before review"
    );
    Ok(index.base.parse()?)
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
    capsule: Option<&Capsule>,
    automatic: Option<&Automatic>,
) -> Result<String> {
    ensure!(
        capsule.is_none() || automatic.is_none(),
        "conflicting Capsule routes"
    );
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
    let base = ChunkId::of(&bytes).to_string();
    if let Some(route) = automatic {
        route.validate(goals.len(), model)?;
        return route.bind(&base);
    }
    if let Some(route) = capsule {
        let routed = serde_json::to_vec(&("direct-capsule-v1", base, route))?;
        return Ok(ChunkId::of(&routed).to_string());
    }
    Ok(base)
}

pub(crate) async fn direct(
    client: &Client,
    args: Direct,
    plan: bool,
    follow: bool,
    run: &contract::Run,
) -> Result<ExitCode> {
    if let Some(digest) = &args.from_plan {
        return super::planner::select(digest, &args, run);
    }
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
    let fingerprint = fingerprint(
        &staged,
        harness,
        &args.goals,
        args.model.as_ref(),
        None,
        None,
    )?;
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
            capsule: None,
            automatic: None,
        },
        run,
        follow,
    )
    .await
}

pub(super) async fn approved(
    client: &Client,
    staged: source::Staged,
    plan: super::planner::Plan,
    model: Option<ModelName>,
    follow: bool,
    run: &contract::Run,
) -> Result<ExitCode> {
    // Pass precisely the staged tree we checked, even if HEAD changes during admission.
    let super::planner::Plan {
        batch,
        goals,
        capsule,
        automatic,
        ..
    } = plan;
    // Validate the saved route before admitting even the first ordinary job.
    let capsule = if let Some(route) = capsule {
        ensure!(
            goals.len() >= 2 && route.goal_index == goals.len() - 1 && route.replay_safe,
            "invalid Capsule route in approved plan"
        );
        Some((
            route.primary.parse::<NodeId>()?,
            ModelName::parse(&route.model)?,
        ))
    } else {
        None
    };
    submit_staged(
        client,
        staged,
        goals,
        fabric_core::harness::HarnessKind::Codex,
        BatchIdentity {
            fingerprint: batch.clone(),
            batch,
            model,
            capsule,
            automatic,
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
    capsule: Option<(NodeId, ModelName)>,
    automatic: Option<Automatic>,
}

impl BatchIdentity {
    fn eligible(&self, index: usize) -> Option<&Automatic> {
        self.automatic
            .as_ref()
            .filter(|route| route.goal_indices.contains(&index))
    }

    fn request(
        &self,
        index: usize,
        count: usize,
        goal: String,
        harness: fabric_core::harness::HarnessKind,
        snapshot: SnapshotId,
    ) -> Result<Request> {
        let fixed = self.capsule.as_ref().filter(|_| index + 1 == count);
        let selected = fixed.map(|(_, remote)| remote).or(self.model.as_ref());
        let mut acceptance: Vec<_> = selected
            .into_iter()
            .map(|name| format!("{DIRECT_CODEX_MODEL}{}", name.as_str()))
            .collect();
        let policy = if let Some(auto) = self.eligible(index) {
            acceptance.push(format!(
                "{DIRECT_CAPSULE_AUTO}{}:{}",
                auto.primary, auto.max_starts
            ));
            capsule_policy(None)
        } else {
            fixed.and_then(|(primary, _)| capsule_policy(Some(*primary)))
        };
        Ok(Request::ManagedSubmit {
            operation_key: OperationKey::parse(&format!("direct-fleet-v1:{}:{index}", self.batch))?,
            goal,
            harness,
            acceptance,
            source: ManagedSource::Snapshot { snapshot },
            policy,
        })
    }
}

fn capsule_policy(pin: Option<NodeId>) -> Option<ManagedPolicy> {
    PolicyArgs {
        pin,
        recovery: Some(RecoveryName::RestartFromAcknowledged),
        ..Default::default()
    }
    .policy()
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
    let batch = &identity.batch;
    let dir = directory()?;
    if !dir.is_dir() {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&dir)?;
    }
    let path = dir.join(batch);
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(format!("{batch}.lock")))?;
    lock.try_lock()
        .context("batch submission in progress, retry the same command")?;
    let mut index = if path.try_exists()? {
        let index = read(batch)?;
        ensure!(
            index.fingerprint == identity.fingerprint,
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
            fingerprint: identity.fingerprint.clone(),
            base: snapshot.to_string(),
            jobs: Vec::new(),
        };
        persist(&path, &index)?;
        index
    };
    drop(staged);
    let snapshot = index.base.parse::<SnapshotId>()?;
    run.notes().print(&[format!("Batch {batch}")])?;
    let count = goals.len();
    let mut ordered: Vec<_> = goals.into_iter().enumerate().collect();
    if identity.automatic.is_some() {
        // Let restricted work claim existing slots first, retaining each goal's
        // original position in operation keys, partial retries and review.
        ordered.sort_by_key(|(i, _)| identity.eligible(*i).is_some());
        ensure!(index.jobs.len() <= count, "invalid batch size");
        index.jobs.resize(count, None);
    }
    for (i, goal) in ordered {
        let request = identity.request(i, count, goal, kind.clone(), snapshot)?;
        let id = match submit_one(client, &request, run).await {
            Ok(id) => id.to_string(),
            Err(error) => {
                return Err(AdmissionFailure {
                    key: identity.batch,
                    submitted: Submitted::Direct(index.acknowledged()),
                    error,
                }
                .into());
            }
        };
        if let Some(Some(previous)) = index.jobs.get(i) {
            ensure!(previous == &id, "authority changed a job ID");
        } else {
            if i == index.jobs.len() {
                index.jobs.push(Some(id));
            } else {
                index.jobs[i] = Some(id);
            }
            persist(&path, &index)?;
        }
    }
    drop(lock);
    let base = index.base.clone();
    let jobs = index.acknowledged();
    if follow {
        return super::follow::follow_batch(client, &jobs, run, batch).await;
    }
    if run.modes.json {
        contract::print_document(run.modes, &json!({"batch":batch,"base":base,"jobs":jobs}))?;
    } else {
        Notes::Stdout.print(&jobs)?;
    }
    Ok(ExitCode::SUCCESS)
}
