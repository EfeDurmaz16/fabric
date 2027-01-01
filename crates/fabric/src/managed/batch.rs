//! Local batch index. The authority owns all decisions. The index holds no goals.
use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use fabric_client::{
    Client,
    api::{DrainAction, DrainReport, ManagedPolicy, ManagedSource, RecoveryName, Request},
};
use fabric_core::{
    id::{ChunkId, JobId, NodeId, SnapshotId},
    managed::{
        OperationKey,
        launch::{AutoPolicy, DIRECT_CAPSULE_AUTO, DIRECT_CODEX_MODEL},
    },
};
use fabric_harness::ModelName;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    AdmissionFailure, PolicyArgs, Submitted, issues,
    scope::{self, Scope},
    sent, source, submit_ready,
};
use crate::{Notes, contract, harness_arg, next};

#[derive(Debug, clap::Args)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each is one flag of the command line"
)]
pub(crate) struct Direct {
    /// Submit an unchanged preview from this project without replanning.
    #[arg(long, conflicts_with_all = ["manifest", "work", "model", "plan"], value_name = "DIGEST")]
    approve: Option<String>,
    /// An independent task. Repeat for parallel jobs on the same snapshot.
    #[arg(
        long = "goal",
        groups = ["goal_source", "work"],
        value_name = "TEXT",
        conflicts_with = "manifest"
    )]
    pub(crate) goals: Vec<String>,
    /// Take the open GitHub issues with this label as the goals, one job each. Asks before it starts them.
    #[arg(long, groups = ["goal_source", "work"], value_name = "LABEL", conflicts_with = "manifest")]
    issues: Option<String>,
    /// Also take issues whose author has no role in the repository. Their text becomes an agent's prompt.
    #[arg(long, requires = "issues")]
    any_author: bool,
    /// Also take issues that an earlier batch already has a job for.
    #[arg(long, requires = "issues")]
    again: bool,
    /// Start the jobs for the issues without asking.
    #[arg(long, requires = "issues", conflicts_with = "plan")]
    yes: bool,
    /// Project root. Defaults to the current directory.
    #[arg(long, requires = "work", conflicts_with_all = ["approve", "agents"])]
    repo: Option<PathBuf>,
    /// Select only these regular files from disk instead of Git HEAD.
    #[arg(long, requires = "work", conflicts_with_all = ["approve", "agents"], value_name = "FILE")]
    include: Vec<PathBuf>,
    /// Agent for the goals. Name two, as in claude,codex, to give them the goals in turn. Defaults to the agent fabric init chose, or codex.
    #[arg(long, requires = "work", conflicts_with_all = ["approve", "agents"], value_delimiter = ',')]
    harness: Vec<String>,
    /// Leave a job alone when its machine is lost or out of quota. By default it starts again on another one.
    #[arg(long, requires = "work", conflicts_with_all = ["approve", "agents"])]
    no_restart: bool,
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
    #[arg(long, group = "plan_source", requires = "capsule_auto", conflicts_with_all = ["manifest", "work", "approve", "plan", "follow"], value_name = "DIGEST")]
    from_plan: Option<String>,
    /// Allow one paid start. Omit NODE to use the sole configured overflow primary.
    #[arg(long, group = "capacity", requires_all = ["plan_source", "eligible_goal", "replay_safe"], num_args = 0..=1, default_missing_value = "pool", value_name = "NODE")]
    capsule_auto: Option<Primary>,
    /// Choose auto-cost, auto-balance or auto-performance for approved overflow.
    #[arg(long, requires = "capsule_auto", value_name = "POLICY")]
    policy: Option<AutoPolicy>,
    /// Goal number eligible for Capsule, starting at 1. Repeat to select more.
    #[arg(long, requires = "capsule_auto", value_name = "N", value_parser = clap::value_parser!(u8).range(1..=10))]
    eligible_goal: Vec<u8>,
    /// Confirm selected goals can restart from an acknowledged checkpoint.
    #[arg(long, requires = "capacity")]
    replay_safe: bool,
    /// Set an explicit replay key. Change it for a fresh batch.
    #[arg(long, requires = "goals", conflicts_with_all = ["approve", "agents"])]
    operation_key: Option<String>,
    /// Submit only if the staged inputs match this direct goal preview.
    #[arg(long, requires = "goals", conflicts_with_all = ["plan", "operation_key", "agents"], value_name = "ID")]
    expect_batch: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) policy: Option<AutoPolicy>,
    replay_safe: bool,
}

impl Automatic {
    pub(super) fn bind(&self, base: &str) -> Result<String> {
        let routed = serde_json::to_vec(&("direct-automatic-v1", base, self))?;
        Ok(ChunkId::of(&routed).to_string())
    }

    fn marker(&self) -> String {
        let mut marker = format!("{DIRECT_CAPSULE_AUTO}{}:{}", self.primary, self.max_starts);
        if let Some(policy) = self.policy {
            marker.push(':');
            marker.push_str(policy.as_str());
        }
        marker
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

#[derive(Clone, Copy, Debug)]
enum Primary {
    Pool,
    Pinned(NodeId),
}

impl std::str::FromStr for Primary {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "pool" => Ok(Self::Pool),
            _ => crate::names::node_arg(value).map(Self::Pinned),
        }
    }
}

// Resolve at preview only. Approval reuses the pinned identity, never a new
// primary from a changed pool. A pool with multiple routes is ambiguous.
fn pool_primary(path: &Path) -> Result<NodeId> {
    #[derive(Deserialize)]
    struct Pool {
        overflow: Overflow,
    }
    #[derive(Deserialize)]
    struct Overflow {
        primaries: Vec<String>,
    }
    let bytes = super::accept::read_owned(path)?
        .context("configure a Capsule pool or specify --capsule-auto NODE")?;
    // The parse error may quote local command arguments. Keep it private.
    let pool: Pool = toml::from_str(std::str::from_utf8(&bytes)?)
        .ok()
        .context("expected [overflow] primaries in capsule-pool.toml")?;
    let [id] = pool.overflow.primaries.as_slice() else {
        anyhow::bail!("expected exactly one overflow primary, specify --capsule-auto NODE");
    };
    Ok(id.parse()?)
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
        let primary = match primary {
            Primary::Pinned(node) => node,
            Primary::Pool => pool_primary(
                &crate::state_dir(&crate::home()?)?
                    .root()
                    .join("capsule-pool.toml"),
            )?,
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
            policy: self.policy,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    scoped: Option<ScopedIndex>,
    // Absent in a batch made before restarts, which must replay as it was sent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    restart: bool,
    // A later merge of these jobs uses the same model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    model: Option<String>,
    // An earlier goal can still be pending while a later, restricted goal runs.
    jobs: Vec<Option<String>>,
    // The GitHub issue each goal came from, in the order of the jobs.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    issues: Vec<IssueRef>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct IssueRef {
    pub(super) number: u64,
    pub(super) url: String,
}

/// A batch that took issues, for the run after it.
pub(super) struct Started {
    pub(super) id: String,
    issues: Vec<IssueRef>,
    /// Whether every one of its jobs was admitted.
    pub(super) complete: bool,
}

impl Started {
    pub(super) fn has(&self, url: &str) -> bool {
        self.issues.iter().any(|issue| issue.url == url)
    }
}

/// Every batch on this machine that took issues.
pub(super) fn started_issues() -> Result<Vec<Started>> {
    let entries = match fs::read_dir(directory()?) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        other => other?,
    };
    let mut started = Vec::new();
    for entry in entries {
        let name = entry?.file_name();
        let Some(id) = name.to_str().filter(|name| name.parse::<ChunkId>().is_ok()) else {
            continue;
        };
        let index = read(id).with_context(|| format!("read batch {id}"))?;
        if !index.issues.is_empty() {
            started.push(Started {
                id: id.to_owned(),
                complete: index.complete(),
                issues: index.issues,
            });
        }
    }
    started.sort_unstable_by(|a, b| a.id.cmp(&b.id));
    Ok(started)
}

/// The issues the goals of a batch came from, in the order of its jobs.
pub(super) fn batch_issues(batch: &str) -> Result<Vec<IssueRef>> {
    Ok(read(batch)?.issues)
}

#[derive(Serialize, Deserialize)]
struct ScopedIndex {
    scope: Scope,
    source: ChunkId,
    bases: Vec<SnapshotId>,
}

pub(super) type JobScopes = Vec<(SnapshotId, Vec<String>)>;

pub(super) fn batch_scopes(batch: &str) -> Result<Option<JobScopes>> {
    let index = read(batch)?;
    let Some(scoped) = index.scoped else {
        return Ok(None);
    };
    ensure!(
        scoped.bases.len() == index.jobs.len()
            && Scope::load(&std::env::current_dir()?, index.jobs.len())?.as_ref()
                == Some(&scoped.scope),
        "scope changed since admission"
    );
    Ok(Some(
        scoped.bases.into_iter().zip(scoped.scope.goals).collect(),
    ))
}

pub(super) fn check_scoped_base(batch: &str, staged: &source::Staged) -> Result<()> {
    let scoped = read(batch)?.scoped.context("missing scoped batch")?;
    ensure!(
        scoped.source == source_digest(staged)?,
        "checkout differs from scoped batch source"
    );
    Ok(())
}

impl Index {
    fn acknowledge(&mut self, position: usize, id: String) -> Result<bool> {
        if let Some(Some(previous)) = self.jobs.get(position) {
            ensure!(previous == &id, "authority changed a job ID");
            return Ok(false);
        }
        if position == self.jobs.len() {
            self.jobs.push(Some(id));
        } else {
            self.jobs[position] = Some(id);
        }
        Ok(true)
    }

    // The index is written before the first submission, with no job in it.
    fn complete(&self) -> bool {
        !self.jobs.is_empty()
            && self.jobs.len() >= self.issues.len()
            && self.jobs.iter().all(Option::is_some)
    }

    fn acknowledged(self) -> Vec<String> {
        self.jobs.into_iter().flatten().collect()
    }
}

pub(super) fn directory() -> Result<PathBuf> {
    Ok(crate::state_dir(&crate::home()?)?.root().join("batches"))
}

pub(super) fn make_directory(dir: &Path) -> Result<()> {
    if !dir.is_dir() {
        fs::DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(dir)?;
    }
    Ok(())
}

const SHORT_ID: usize = 12;

// Only resolve batch filenames. Lock files and temporary journals are not IDs.
fn resolve_prefix(dir: &Path, prefix: &str) -> Result<String> {
    ensure!(
        (SHORT_ID..64).contains(&prefix.len())
            && prefix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid batch ID"
    );
    let mut found = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(prefix)
            && name.len() == 64
            && name
                .parse::<ChunkId>()
                .is_ok_and(|id| id.to_string() == name)
            && entry.file_type()?.is_file()
        {
            ensure!(
                found.is_none(),
                "ambiguous batch prefix, use the full batch ID"
            );
            found = Some(name.to_owned());
        }
    }
    found.context("no matching local batch, check the ID on the submitting authority")
}

fn display_id<'a>(dir: &Path, batch: &'a str, modes: contract::Modes) -> &'a str {
    if modes.rich
        && modes.stdout_tty
        && !modes.json
        && !modes.debug
        && let Some(prefix) = batch.get(..SHORT_ID)
        && resolve_prefix(dir, prefix).is_ok_and(|id| id == batch)
    {
        prefix
    } else {
        batch
    }
}

/// The batch ID as a person needs to type it here: the short one where it is enough.
pub(super) fn shown(batch: &str, modes: contract::Modes) -> String {
    directory().map_or_else(
        |_| batch.to_owned(),
        |dir| display_id(&dir, batch, modes).to_owned(),
    )
}

pub(super) fn resolve_id(batch: &str) -> Result<String> {
    if batch.len() == 64 {
        // The existing index reader validates canonical full IDs.
        return Ok(batch.to_owned());
    }
    resolve_prefix(&directory()?, batch)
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

pub(super) fn exists(batch: &str) -> Result<bool> {
    Ok(directory()?.join(batch).try_exists()?)
}

/// Whether every job of the batch was admitted.
pub(super) fn complete(batch: &str) -> Result<bool> {
    if !exists(batch)? {
        return Ok(false);
    }
    Ok(read(batch)?.complete())
}

/// The model the batch was run with, when one was named.
pub(super) fn batch_model(batch: &str) -> Result<Option<ModelName>> {
    let model = read(batch)?.model;
    model
        .map(|name| ModelName::parse(&name).map_err(anyhow::Error::msg))
        .transpose()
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

pub(super) fn entries(staged: &source::Staged) -> Result<Vec<(&String, bool, String)>> {
    if let Some(sent) = &staged.sent {
        let entries = sent.entries.iter();
        return Ok(entries.map(|(n, x, d)| (n, *x, d.clone())).collect());
    }
    let mut entries = Vec::new();
    for name in &staged.files {
        let path = staged.path().join(name);
        let executable = fs::metadata(&path)?.permissions().mode() & 0o111 != 0;
        entries.push((name, executable, ChunkId::of(&fs::read(path)?).to_string()));
    }
    Ok(entries)
}

fn source_digest(staged: &source::Staged) -> Result<ChunkId> {
    Ok(ChunkId::of(&serde_json::to_vec(&entries(staged)?)?))
}

pub(super) fn scoped_key(base: &str, scope: &Scope) -> Result<String> {
    Ok(ChunkId::of(&serde_json::to_vec(&("direct-scope-v1", base, scope))?).to_string())
}

pub(super) fn fingerprint(
    staged: &source::Staged,
    harness: &str,
    goals: &[String],
    model: Option<&ModelName>,
    capsule: Option<&Capsule>,
    automatic: Option<&Automatic>,
    scope: Option<&Scope>,
) -> Result<String> {
    ensure!(
        capsule.is_none() || automatic.is_none(),
        "conflicting Capsule routes"
    );
    let entries = entries(staged)?;
    // Existing submissions must keep their key when no override was requested.
    let input = ("direct-v1", harness, goals, entries);
    let bytes = match model {
        None => serde_json::to_vec(&input)?,
        Some(name) => serde_json::to_vec(&("codex-model-v1", name.as_str(), input))?,
    };
    let mut base = ChunkId::of(&bytes).to_string();
    if let Some(scope) = scope {
        base = scoped_key(&base, scope)?;
    }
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

// A snapshot of local pressure for a fresh batch, never a reservation or a
// forecast of peer placement. Keep it out of the batch fingerprint.
#[derive(Serialize)]
struct Capacity {
    requested: usize,
    local_slot_ceiling: Option<usize>,
    estimated_available_local_slots: Option<usize>,
    local_queue_lower_bound: Option<usize>,
}

impl Capacity {
    fn estimate(requested: usize, report: Option<&DrainReport>) -> Self {
        let free = report.and_then(DrainReport::estimated_available_slots);
        Self {
            requested,
            local_slot_ceiling: report
                .and_then(|r| r.configured_slots)
                .map(|n| usize::from(n.get())),
            estimated_available_local_slots: free,
            local_queue_lower_bound: free.map(|n| requested.saturating_sub(n)),
        }
    }

    fn summary(&self) -> String {
        let Some(free) = self.estimated_available_local_slots else {
            return "Local slots and queue estimate unknown.".into();
        };
        let ceiling = self
            .local_slot_ceiling
            .map_or_else(|| "unknown".into(), |v| v.to_string());
        let queue = match self.local_queue_lower_bound {
            Some(n) if n > 0 => format!("At least {n} would wait if all run locally."),
            _ => "All fit by slot count.".into(),
        };
        format!("Local slots: {free} free (estimate), ceiling {ceiling}. {queue}")
    }
}

async fn manual_plan(
    client: &Client,
    run: &contract::Run,
    args: &Direct,
    staged: &source::Staged,
    batch: &str,
    scope: Option<&Scope>,
    picked: Option<&issues::Pick>,
) -> Result<ExitCode> {
    // Only read the local control socket. A missing or unresponsive daemon
    // must not prevent file preview or trigger any harness or login probes.
    let report = tokio::time::timeout(Duration::from_secs(1), async {
        let node = client.hello().await.ok()?.node;
        let report = client
            .managed_drain(node, DrainAction::Status, |_| {})
            .await
            .ok()?;
        (report.node == node).then_some(report)
    })
    .await
    .ok()
    .flatten();
    let capacity = Capacity::estimate(args.goals.len(), report.as_ref());
    let mut doc = json!({
        "batch":batch, "files":staged.files, "goals":args.goals.len(),
        "mode":"automatic", "submitted":false, "capacity":capacity,
    });
    if let Some(scope) = scope {
        doc["scope"] = json!(scope);
    }
    if let Some(model) = &args.model {
        doc["model"] = json!(model.as_str());
    }
    if run.modes.json {
        if let Some(picked) = picked {
            doc["github"] = picked.document();
        }
        next::print_document(run, doc, Some(&next::submit(run)))?;
    } else {
        if let Some(picked) = picked {
            Notes::Stdout.print(&picked.lines(|batch| shown(batch, run.modes)))?;
        }
        Notes::Stdout.print(&[
            format!(
                "Plan for {} jobs, {} files. Nothing submitted.",
                args.goals.len(),
                staged.files.len()
            ),
            capacity.summary(),
        ])?;
        if let Some(model) = &args.model {
            Notes::Stdout.print(&[format!("Codex model: {}", model.as_str())])?;
        }
        if let Some(scope) = scope {
            for (i, names) in scope.goals.iter().enumerate() {
                Notes::Stdout.print(&[format!("  Goal {}: {names:?}", i + 1)])?;
            }
        } else {
            for name in &staged.files {
                Notes::Stdout.print(&[format!("  {name:?}")])?;
            }
        }
        next::note(run, &next::submit(run))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Shows the issues and asks. False when the user says no.
fn agreed(picked: &issues::Pick, yes: bool, run: &contract::Run) -> Result<bool> {
    run.notes()
        .print(&picked.lines(|batch| shown(batch, run.modes)))?;
    if yes {
        return Ok(true);
    }
    contract::consent(
        run,
        "Start one agent run for each of these issues? [y/N]",
        "Nothing was started. fabric run --issues needs a yes to these issues.",
        || picked.document(),
    )
}

fn nothing_to_start(picked: &issues::Pick, run: &contract::Run) -> Result<ExitCode> {
    if run.modes.json {
        let doc = json!({"batch":null, "jobs":[], "submitted":false, "github":picked.document()});
        contract::print_document(run.modes, &doc)?;
    } else {
        run.notes()
            .print(&picked.lines(|batch| shown(batch, run.modes)))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// The agents for the goals, by the names given and by kind.
fn agents(args: &Direct) -> Result<(String, Vec<fabric_core::harness::HarnessKind>)> {
    let chosen = match (args.harness.as_slice(), &args.model) {
        // Only Codex takes a model here.
        ([], Some(_)) => "codex".to_owned(),
        ([], None) => crate::setup::agent(crate::state_dir(&crate::home()?)?.root()),
        (named, _) => named.join(","),
    };
    let kinds = chosen
        .split(',')
        .map(|name| harness_arg(name).map_err(anyhow::Error::msg))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        args.model.is_none()
            || kinds
                .iter()
                .all(|kind| *kind == fabric_core::harness::HarnessKind::Codex),
        "--model requires the codex harness"
    );
    Ok((chosen, kinds))
}

fn direct_id(
    fingerprint: &str,
    expected: Option<&str>,
    key: Option<OperationKey>,
) -> Result<String> {
    ensure!(
        expected.is_none_or(|id| id == fingerprint),
        "batch changed since preview. Run --plan again before submitting"
    );
    Ok(key.map_or_else(
        || fingerprint.to_owned(),
        |k| ChunkId::of(format!("key:{}", k.as_str()).as_bytes()).to_string(),
    ))
}

pub(crate) async fn direct(
    client: &Client,
    mut args: Direct,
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
        args.issues.is_some()
            || (1..=1000).contains(&args.goals.len())
                && args.goals.iter().all(|g| !g.trim().is_empty()),
        "expected 1 to 1000 nonempty goals"
    );
    let (harness, kinds) = agents(&args)?;
    let key = args
        .operation_key
        .as_deref()
        .map(OperationKey::parse)
        .transpose()?;
    let mut known = true;
    if !plan {
        let node = client.hello().await.map_err(crate::Refused::from_client)?;
        // Another version may not check that it still has the snapshot.
        known = node.node_version == env!("CARGO_PKG_VERSION");
    }
    let root = args
        .repo
        .as_deref()
        .unwrap_or(Path::new("."))
        .canonicalize()?;
    let picked = args
        .issues
        .as_deref()
        .map(|label| issues::Pick::new(&root, label, args.any_author, args.again, plan))
        .transpose()?;
    if let Some(picked) = &picked {
        if picked.is_empty() {
            return nothing_to_start(picked, run);
        }
        args.goals = picked.goals();
    }
    let staged = sent::stage(&root, &args.include, known)?;
    let scope = scope::policy(&root, args.goals.len(), false, &staged)?;
    let staged = sent::for_scope(staged, scope.as_ref())?;
    ensure!(
        scope.is_none() || args.include.is_empty(),
        "use Git HEAD with a scope policy"
    );
    let fingerprint = fingerprint(
        &staged,
        &harness,
        &args.goals,
        args.model.as_ref(),
        None,
        None,
        scope.as_ref(),
    )?;
    let fingerprint = if args.no_restart {
        ChunkId::of(&serde_json::to_vec(&("direct-no-restart-v1", fingerprint))?).to_string()
    } else {
        fingerprint
    };
    let fingerprint = match &picked {
        Some(picked) => picked.batch(&fingerprint)?,
        None => fingerprint,
    };
    let batch = direct_id(&fingerprint, args.expect_batch.as_deref(), key)?;
    if plan {
        let scope = scope.as_ref();
        return manual_plan(client, run, &args, &staged, &batch, scope, picked.as_ref()).await;
    }
    if let Some(picked) = &picked
        && !agreed(picked, args.yes, run)?
    {
        Notes::Stderr.print(&["Nothing was started."])?;
        return Ok(ExitCode::from(1));
    }
    submit_staged(
        client,
        staged,
        args.goals,
        &kinds,
        BatchIdentity {
            batch,
            fingerprint,
            model: args.model,
            capsule: None,
            automatic: None,
            scope,
            restart: !args.no_restart,
            picked,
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
        scope,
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
        &[fabric_core::harness::HarnessKind::Codex],
        BatchIdentity {
            // A plan with a paid route says itself what may restart.
            restart: capsule.is_none() && automatic.is_none(),
            fingerprint: batch.clone(),
            batch,
            model,
            capsule,
            automatic,
            scope,
            picked: None,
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
    scope: Option<Scope>,
    /// Whether a job starts again elsewhere when its machine is lost.
    restart: bool,
    /// The issues the goals came from. Held until the index names them.
    picked: Option<issues::Pick>,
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
            acceptance.push(auto.marker());
            capsule_policy(None)
        } else {
            fixed
                .and_then(|(primary, _)| capsule_policy(Some(*primary)))
                .or_else(|| self.restart.then(restart_policy).flatten())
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

// A goal edits files in its own copy, so running it twice changes nothing
// outside Fabric that the first run did not. `--no-restart` is for the rest.
fn restart_policy() -> Option<ManagedPolicy> {
    PolicyArgs {
        recovery: Some(RecoveryName::RestartFromSource),
        ..Default::default()
    }
    .policy()
}

async fn import(client: &Client, staged: &source::Staged) -> Result<SnapshotId> {
    let sent = staged.sent.as_ref();
    if let Some(snapshot) = sent.and_then(|sent| sent.snapshot) {
        return Ok(snapshot);
    }
    let snapshot = match sent {
        Some(sent) if sent.base.is_some() => sent.import(client, staged).await?,
        _ => import_copied(client, staged).await?,
    };
    if let Some(Err(reason)) = sent.map(|sent| sent.save(snapshot)) {
        tracing::debug!(%reason, "this commit is not remembered");
    }
    Ok(snapshot)
}

pub(super) async fn import_copied(client: &Client, staged: &source::Staged) -> Result<SnapshotId> {
    Ok(client
        .managed_import(
            crate::system_path(&staged.path().canonicalize()?)?,
            Vec::new(),
            |_| {},
        )
        .await
        .map_err(crate::Refused::from_client)?
        .snapshot)
}

/// Goes on as if nothing were remembered. No job was admitted yet.
async fn import_again(
    client: &Client,
    staged: &source::Staged,
    requests: &mut [Request],
    index: &mut Index,
    path: &Path,
) -> Result<()> {
    let snapshot = import(client, staged).await?;
    for request in requests {
        if let Request::ManagedSubmit { source, .. } = request {
            *source = ManagedSource::Snapshot { snapshot };
        }
    }
    index.base = snapshot.to_string();
    persist(path, index)
}

async fn new_index(
    client: &Client,
    staged: &source::Staged,
    fingerprint: &str,
    scope: Option<Scope>,
    (restart, model, issues): (bool, Option<String>, Vec<IssueRef>),
) -> Result<Index> {
    // Keep the common base on the authority. Import all projections before
    // admitting the first job so a failed copy cannot start a partial batch.
    let base = import(client, staged).await?;
    let scoped = if let Some(scope) = scope {
        let mut bases = Vec::with_capacity(scope.goals.len());
        for paths in &scope.goals {
            let subset = Scope::project(staged, paths)?;
            bases.push(import(client, &subset).await?);
        }
        Some(ScopedIndex {
            scope,
            source: source_digest(staged)?,
            bases,
        })
    } else {
        None
    };
    Ok(Index {
        fingerprint: fingerprint.to_owned(),
        base: base.to_string(),
        scoped,
        restart,
        model,
        jobs: Vec::new(),
        issues,
    })
}

/// Submits the one job that merges the outputs of another batch. `batch` is
/// derived from those outputs, so asking twice finds the same job.
pub(super) async fn submit_merge(
    client: &Client,
    staged: source::Staged,
    goal: String,
    (kind, model): (fabric_core::harness::HarnessKind, Option<ModelName>),
    batch: String,
    run: &contract::Run,
) -> Result<()> {
    let identity = BatchIdentity {
        fingerprint: batch.clone(),
        batch,
        model,
        capsule: None,
        automatic: None,
        scope: None,
        restart: true,
        picked: None,
    };
    admit(client, staged, vec![goal], &[kind], identity, run).await?;
    Ok(())
}

async fn submit_staged(
    client: &Client,
    staged: source::Staged,
    goals: Vec<String>,
    kinds: &[fabric_core::harness::HarnessKind],
    identity: BatchIdentity,
    run: &contract::Run,
    follow: bool,
) -> Result<ExitCode> {
    let batch = &identity.batch.clone();
    let github = identity.picked.as_ref().map(issues::Pick::document);
    let index = admit(client, staged, goals, kinds, identity, run).await?;
    let base = index.base.clone();
    let jobs = index.acknowledged();
    if follow {
        return super::follow::follow_batch(client, &jobs, run, batch).await;
    }
    if run.modes.json {
        let mut doc = json!({"batch":batch,"base":base,"jobs":jobs});
        if let Some(github) = github {
            doc["github"] = github;
        }
        next::print_document(run, doc, Some(&next::watch(batch)))?;
    } else {
        Notes::Stdout.print(&jobs)?;
        next::note(run, &next::watch(&shown(batch, run.modes)))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// Imports the source, then submits every goal the index does not hold yet.
async fn admit(
    client: &Client,
    staged: source::Staged,
    goals: Vec<String>,
    kinds: &[fabric_core::harness::HarnessKind],
    mut identity: BatchIdentity,
    run: &contract::Run,
) -> Result<Index> {
    let batch = &identity.batch;
    let dir = directory()?;
    make_directory(&dir)?;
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
            index.fingerprint == identity.fingerprint
                && index.scoped.as_ref().map(|s| &s.scope) == identity.scope.as_ref()
                && index
                    .scoped
                    .as_ref()
                    .is_none_or(|s| s.bases.len() == goals.len()),
            "operation key already used with different inputs"
        );
        index
    } else {
        let index = new_index(
            client,
            &staged,
            &identity.fingerprint,
            identity.scope.take(),
            (
                identity.restart,
                identity.model.as_ref().map(|name| name.as_str().to_owned()),
                identity
                    .picked
                    .as_ref()
                    .map(issues::Pick::records)
                    .unwrap_or_default(),
            ),
        )
        .await?;
        persist(&path, &index)?;
        index
    };
    let (mut sent, staged) = staged.split();
    drop(staged);
    identity.restart = index.restart;
    let snapshot = index.base.parse::<SnapshotId>()?;
    let label = display_id(&dir, batch, run.modes);
    run.notes().print(&[format!("Batch {label}")])?;
    let count = goals.len();
    let mut ordered: Vec<_> = goals.into_iter().enumerate().collect();
    if identity.automatic.is_some() {
        // Let restricted work claim existing slots first, retaining each goal's
        // original position in operation keys, partial retries and review.
        ordered.sort_by_key(|(i, _)| identity.eligible(*i).is_some());
        ensure!(index.jobs.len() <= count, "invalid batch size");
        index.jobs.resize(count, None);
    }
    let mut requests = Vec::with_capacity(count);
    let mut positions = Vec::with_capacity(count);
    for (i, goal) in ordered {
        let base = index.scoped.as_ref().map_or(snapshot, |s| s.bases[i]);
        requests.push(identity.request(i, count, goal, kinds[i % kinds.len()].clone(), base)?);
        positions.push(i);
    }
    let mut offset = 0;
    // A missing owner pool must not roll back already approved restricted
    // siblings. Keep the partial admission contract of mixed route plans.
    let mut grouped = identity.capsule.is_none() && identity.automatic.is_none();
    while offset < requests.len() {
        let accepted = match submit_ready(client, &requests[offset..], run, &mut grouped).await {
            Ok(ids) => ids,
            Err(error) => {
                if let Some(sent) = sent.take_if(|_| offset == 0 && sent::lost(&error)) {
                    import_again(client, &sent.copy()?, &mut requests, &mut index, &path).await?;
                    continue;
                }
                return Err(AdmissionFailure {
                    key: identity.batch,
                    submitted: Submitted::Direct(index.acknowledged()),
                    error,
                }
                .into());
            }
        };
        let mut dirty = false;
        for id in accepted {
            let i = positions[offset];
            offset += 1;
            dirty |= index.acknowledge(i, id.to_string())?;
        }
        if dirty {
            persist(&path, &index)?;
        }
    }
    drop(lock);
    Ok(index)
}

#[cfg(test)]
mod primary_tests {
    use super::*;

    #[test]
    fn policy_is_bound_to_the_approved_route() -> Result<()> {
        use clap::Parser;
        let original = r#"{"primary":"pool","model":"codex","goal_indices":[0],"max_starts":1,"replay_safe":true}"#;
        let mut route: Automatic = serde_json::from_str(original)?;
        assert_eq!(serde_json::to_string(&route)?, original);
        assert_eq!(route.marker(), format!("{DIRECT_CAPSULE_AUTO}pool:1"));
        let mut keys = std::collections::BTreeSet::from([route.bind("base")?]);
        let valid = |value| {
            crate::Cli::try_parse_from([
                "fabric",
                "run",
                "--from-plan",
                "preview",
                "--capsule-auto",
                "--eligible-goal",
                "1",
                "--replay-safe",
                "--policy",
                value,
            ])
            .is_ok()
        };
        for value in ["auto-cost", "auto-balance", "auto-performance"] {
            assert!(valid(value));
            route.policy = Some(value.parse().map_err(anyhow::Error::msg)?);
            assert_eq!(json!(route)["policy"], value);
            assert_eq!(
                route.marker(),
                format!("{DIRECT_CAPSULE_AUTO}pool:1:{value}")
            );
            assert!(keys.insert(route.bind("base")?));
        }
        assert!(!valid("fast"));
        for flag in ["--approve", "--goal"] {
            assert!(
                crate::Cli::try_parse_from([
                    "fabric",
                    "run",
                    flag,
                    "example",
                    "--policy",
                    "auto-performance"
                ])
                .is_err()
            );
        }
        Ok(())
    }

    #[test]
    fn missing_capacity_never_implies_free_slots() {
        let capacity = Capacity::estimate(3, None);
        assert_eq!(
            json!(capacity),
            json!({
                "requested": 3,
                "local_slot_ceiling": null,
                "estimated_available_local_slots": null,
                "local_queue_lower_bound": null,
            })
        );
        assert!(capacity.summary().contains("unknown"));
    }

    #[test]
    fn local_queue_counts_truncated_claims_and_cordons() -> Result<()> {
        let mut report: DrainReport = serde_json::from_value(json!({
            "node": NodeId::from_bytes([1; 32]).to_string(),
            "cordoned": false,
            "blockers": [{
                "job": "01JABCDEFGHJKMNPQRSTVWXYZ1", "attempt": "01JABCDEFGHJKMNPQRSTVWXYZ4",
                "reason": "private-canary",
            }],
            "left_out": 0,
        }))?;
        // Older nodes omit the ceiling.
        assert_eq!(
            Capacity::estimate(3, Some(&report)).local_queue_lower_bound,
            None
        );
        report.configured_slots = std::num::NonZeroU16::new(2);
        assert_eq!(
            Capacity::estimate(3, Some(&report)).local_queue_lower_bound,
            Some(2)
        );
        report.left_out = 1;
        let full = Capacity::estimate(3, Some(&report));
        assert_eq!(full.estimated_available_local_slots, Some(0));
        assert_eq!(full.local_queue_lower_bound, Some(3));
        assert!(full.summary().contains("At least 3"));
        assert!(!json!(full).to_string().contains("private-canary"));
        report.left_out = 0;
        report.cordoned = true;
        assert_eq!(
            Capacity::estimate(3, Some(&report)).local_queue_lower_bound,
            Some(3)
        );
        Ok(())
    }

    #[test]
    fn batch_prefix_requires_one_canonical_match() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let dir = temp.path();
        let id = "a".repeat(64);
        let prefix = &id[..SHORT_ID];
        fs::write(dir.join(format!("{id}.lock")), "")?;
        assert!(resolve_prefix(dir, prefix).is_err());
        fs::write(dir.join(&id), "")?;
        assert_eq!(resolve_prefix(dir, prefix)?, id);
        assert!(resolve_prefix(dir, &prefix[..11]).is_err());
        assert!(resolve_prefix(dir, "../aaaaaaaaa").is_err());
        fs::write(dir.join(format!("{prefix}{}", "b".repeat(52))), "")?;
        assert!(resolve_prefix(dir, prefix).is_err());
        assert_eq!(resolve_prefix(dir, &id[..13])?, id);
        Ok(())
    }

    #[test]
    fn never_guess_a_paid_route_or_echo_the_command() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let pool = temp.path().join("pool");
        assert!(pool_primary(&pool).is_err());
        for config in [
            "command = ['private-canary'",
            "[overflow]\nprimaries = []",
            "[overflow]\nprimaries = ['a', 'b']",
        ] {
            fs::write(&pool, config)?;
            let err = pool_primary(&pool).unwrap_err();
            assert!(!format!("{err:#}").contains("private-canary"));
        }
        Ok(())
    }
}
