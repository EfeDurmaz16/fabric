//! The attempts this node runs for an authority (docs/managed-jobs.md,
//! "Launch path", the node side): a `Launch` takes a grant, an `Instruct`
//! asks the running attempt to cut, stop or spawn, and every outcome goes
//! back as a `Report`, in order, one at a time per attempt.
//!
//! Invariant: a node acts on a grant only while it is the job's live
//! grant. A launch of a generation older than one this node knows is
//! refused `Superseded`; a heartbeat verdict or a report refusal that
//! ends the grant (the fence's `Stale`, `Superseded`, `WrongNode`,
//! `UnknownAttempt`, `UnknownJob`, or `NotWritable` for an ended attempt:
//! `FenceVerdict::ends_grant`, `ReportRefusal::ends_grant`) stops every
//! group of the attempt and reports nothing more. A launch is idempotent by attempt: its record is
//! written before the attempt starts, so a launch sent again, even after
//! this node restarted, is answered `AlreadyLaunched`. An answer says the
//! node took the message, never what came of it: the outcome is a report.
//! Nothing read from a message is trusted past its check: the request's
//! own bounds and every program are checked again here.
//!
//! What the runner counts: launches taken, reports sent and refused,
//! heartbeats and grant-ending verdicts obeyed. Recovery phases are timed on the runner.

mod adaptive;
mod heartbeat;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use fabric_core::BoxFuture;
use fabric_core::harness::HarnessKind;
use fabric_core::id::NodeId;
use fabric_core::managed::launch::{
    AfterCut, HEARTBEAT_MS, Heartbeat, HeartbeatAnswer, InstructAnswer, InstructRefusal,
    Instruction, LaunchAnswer, LaunchRefusal, LaunchRequest, Report, ReportAnswer, ReportRefusal,
    TaskLaunch,
};
use fabric_core::managed::placement::PathLayout;
use fabric_core::managed::readiness::UsageLimit;
use fabric_core::managed::{
    AllowedFidelity, AttemptId, DrainBudget, ExitOutcome, Fidelity, GrantToken, Lineage,
    NodeAdvert, Observation, OperationId, Program, ReceiptStatus, SourceBinding, Succession,
    TaskClass, TaskReceipt,
};
use fabric_core::path::AbsPath;
use fabric_core::session::SessionId;
use fabric_core::version::HarnessVersion;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, Notify, mpsc, watch};

use crate::executor::{Executor, ExecutorError};
use crate::local;
use crate::managers::{HearError, Heard, Managers};

mod activity;
pub(crate) mod approval;
mod awareness;

fn log_recovery_phase(token: GrantToken, phase: &'static str, start: Instant) {
    tracing::info!(
        job = %token.job,
        attempt = %token.attempt,
        generation = token.generation.get(),
        phase,
        elapsed_us = u64::try_from(start.elapsed().as_micros()).unwrap_or(u64::MAX),
        "managed runner phase"
    );
}

/// What a prepared root offers the harness task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Prepared {
    /// The root the attempt's tasks run in.
    pub root: AbsPath,
    /// The fidelities this node can offer a continuation from it, as
    /// `offered_fidelity` gives them; empty for a launch that continues nothing.
    pub offered: Vec<Fidelity>,
    /// The restored session, for a native-session continuation.
    pub session: Option<SessionId>,
}

/// What the harness task is started with (the launch path, step 4).
#[derive(Debug, Clone)]
pub(crate) struct HarnessPlan {
    direct_snapshot: bool,
    codex_model: Option<String>,
    /// The exact grant.
    token: GrantToken,
    /// The harness.
    pub harness: HarnessKind,
    /// The root it runs in.
    pub root: AbsPath,
    /// The session to continue, for a native-session continuation.
    pub resume: Option<SessionId>,
    /// The first message.
    pub prompt: String,
    /// The job's secrets, under their names. Held only until the launch.
    pub env: Vec<(String, String)>,
}

impl HarnessPlan {
    fn managed_adapter(
        &self,
        harness_env: &crate::harnesses::HarnessEnv,
        runner: &Arc<Runner>,
        launch_start: Instant,
    ) -> Result<Box<dyn fabric_harness::Harness>, String> {
        let token = self.token;
        Ok(if let HarnessKind::Acp { program, args } = &self.harness {
            let mut acp = crate::harnesses::acp_adapter(program, args, harness_env)
                .map_err(|e| e.to_string())?;
            if std::env::var("FABRIC_ACP_V2").as_deref() == Ok("1") {
                acp = acp.with_v2_preview();
            }
            if std::env::var("FABRIC_ACP_APPROVAL").as_deref() == Ok("1") {
                let runner = Arc::downgrade(runner);
                acp = acp.with_approval_handler(Arc::new(move |request| {
                    let runner = runner.clone();
                    Box::pin(async move {
                        heartbeat::ask_owner(&runner, token, launch_start, request.kind).await
                    })
                }));
            }
            Box::new(acp)
        } else {
            self.adapter(harness_env)?
        })
    }

    fn environment(vars: Vec<(String, String)>) -> Vec<(fabric_core::env::EnvVarName, String)> {
        // The daemon's environment, as a CLI run passes the user's,
        // without the node's secrets; the job's own under their names.
        let mut env: Vec<(fabric_core::env::EnvVarName, String)> = std::env::vars_os()
            .filter_map(|(name, value)| {
                let name = name.to_str()?;
                if name == "OSC7577_TOKEN"
                    || name.starts_with(fabric_core::managed::SECRET_ENV_PREFIX)
                {
                    return None;
                }
                let name = fabric_core::env::EnvVarName::parse(name).ok()?;
                Some((name, value.into_string().ok()?))
            })
            .collect();
        for (name, value) in vars {
            if name == "OSC7577_TOKEN" {
                continue;
            }
            if let Ok(name) = fabric_core::env::EnvVarName::parse(&name) {
                env.retain(|(have, _)| *have != name);
                env.push((name, value));
            }
        }
        env
    }

    fn adapter(
        &self,
        env: &crate::harnesses::HarnessEnv,
    ) -> Result<Box<dyn fabric_harness::Harness>, String> {
        use fabric_harness::codex::{
            Codex,
            overrides::{CodexOverrides, SandboxMode},
        };
        if self.direct_snapshot && self.harness == HarnessKind::Codex && self.resume.is_none() {
            return Ok(Box::new(
                Codex::new(env.home.clone(), env.path_var.clone())
                    .for_direct_snapshot()
                    .with_overrides(CodexOverrides {
                        model: self
                            .codex_model
                            .as_deref()
                            .map(fabric_harness::ModelName::parse)
                            .transpose()
                            .map_err(|e| e.to_string())?,
                        sandbox: Some(SandboxMode::WorkspaceWrite),
                        ..Default::default()
                    }),
            ));
        }
        crate::harnesses::adapter(&self.harness, env, None).map_err(|e| e.to_string())
    }
}

/// Process evidence stays independent of a protocol rejection.
pub(crate) struct HarnessExit {
    code: Option<i32>,
    turn_ok: bool,
    /// The usage limit of this node's account that ended the turn.
    limit: Option<UsageLimit>,
}

/// A harness process its adapter started held in a group of its own.
pub(crate) trait HarnessProcess: Send {
    /// The pid, which leads its group.
    fn pid(&self) -> u32;
    /// Lets the harness run, once the executor recorded it.
    fn release(&mut self) -> Result<(), String>;
    /// Waits for it to end; its exit code, `None` for a signal.
    fn wait(self: Box<Self>) -> BoxFuture<'static, HarnessExit>;
}

/// What the runner needs of the node it runs on: the root, the harness
/// and the link to the authority. The node wires the real one
/// ([`NodeHost`]); the tests a fake.
pub(crate) trait Host: Send + Sync {
    /// Where the runner's own spans go (ADR 0031); off by default.
    fn trace(&self) -> crate::otel::Tracer {
        crate::otel::Tracer::off()
    }
    /// Existing state directory, even before the first launch record.
    fn state_root(&self) -> Option<PathBuf>;
    /// Whether this node can start `harness`.
    fn has_harness(&self, harness: &HarnessKind) -> BoxFuture<'_, bool>;
    /// Prepares the attempt's root (the launch path, step 2).
    fn prepare<'a>(
        &'a self,
        from: Option<NodeId>,
        request: &'a LaunchRequest,
    ) -> BoxFuture<'a, Result<Prepared, String>>;
    /// Starts the harness task, held.
    fn launch_harness(
        &self,
        plan: HarnessPlan,
    ) -> BoxFuture<'_, Result<Box<dyn HarnessProcess>, String>>;
    /// Builds a build or test task's command in `root`.
    fn task_command(&self, root: &AbsPath, program: &Program) -> std::process::Command;
    /// Sends a report to the authority `to` (`None`: this node). `Err` is
    /// a link that did not carry it.
    fn report(
        &self,
        to: Option<NodeId>,
        report: Report,
    ) -> BoxFuture<'_, Result<ReportAnswer, String>>;
    /// Sends a heartbeat to the authority `to`.
    fn heartbeat(
        &self,
        to: Option<NodeId>,
        beat: Heartbeat,
    ) -> BoxFuture<'_, Result<HeartbeatAnswer, String>>;
    /// Another machine manages a list of jobs from now on, which may be
    /// this node's own (ADR 0037).
    fn managed_by(&self, _now: Succession) -> BoxFuture<'_, ()> {
        Box::pin(async {})
    }
    /// Called once an attempt's root is known and before anything starts in
    /// it, and once it ended (`None`), so the capturer can find it.
    fn attempt_root(&self, attempt: AttemptId, root: Option<(&LaunchRequest, &AbsPath)>);
}

/// What the runner counted since it started.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "read by the tests; the Perf step reads the same atomics"
    )
)]
pub(crate) struct Counters {
    /// Launches taken.
    pub launches: u64,
    /// Reports answered by the authority.
    pub reports_sent: u64,
    /// Reports the authority refused.
    pub reports_refused: u64,
    /// Heartbeats answered.
    pub heartbeats: u64,
    /// Verdicts or refusals that ended a grant, obeyed by a stop.
    pub stale_obeyed: u64,
    /// Grants taken before a restart and presented after it.
    pub presented: u64,
}

/// The durable record of a launch taken, which answers a launch sent
/// again: the local marker of a grant this node ran.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Taken {
    pub(crate) token: GrantToken,
    /// The authority that granted it; `None` is this node's own.
    #[serde(default)]
    pub(crate) from: Option<NodeId>,
    /// The list its job is in; `None` in a record from before ADR 0037.
    #[serde(default)]
    pub(crate) list: Option<Lineage>,
    /// How this node's part in the grant ended; `None` while it may run.
    #[serde(default)]
    pub(crate) ended: Option<TakenEnd>,
}

/// How a grant this node took ended here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum TakenEnd {
    /// Its loop ran to its end on this node.
    Finished,
    /// The authority's verdict ended it; nothing more was reported.
    GrantEnded {
        /// The verdict's or the refusal's name.
        verdict: String,
    },
    /// This node restarted while it ran: it is never resumed here. The
    /// authority's answer when the grant was presented after the restart
    /// is kept; a grant still live there is left to fall silent, so the
    /// authority's own loss handling decides it (ADR 0028).
    Abandoned {
        /// The name of the verdict the presentation got.
        verdict: String,
    },
}

/// The verdict on a grant of a machine that no longer manages the job, as
/// `FenceVerdict::Superseded` is named.
const SUPERSEDED: &str = "superseded";

/// What an agent hears when an attempt before it ran the same task and
/// ended without a handoff. Its work in other places, such as a pull
/// request it opened, is still there.
fn earlier_run(request: &LaunchRequest) -> String {
    if !request.ran_before || request.continuation.is_some() {
        return String::new();
    }
    let source = match request.source {
        SourceBinding::Snapshot { snapshot } => Some(snapshot),
        _ => None,
    };
    let files = if request.initial_checkpoint.is_none() || request.initial_checkpoint == source {
        "as they were before that run"
    } else {
        "from its last checkpoint"
    };
    format!(
        "\n\nThis task was started before and that run was cut off. The files here are {files}. \
         Commands it ran may have taken effect outside this folder. Before you push, open a pull \
         request, publish or send anything, check whether it is there already."
    )
}

/// Work the attempt's own task does on an instruction.
#[derive(Debug)]
enum Work {
    Checkpoint(AfterCut),
    Stop(String),
}

/// One attempt this node runs.
struct Ctl {
    charge: fabric_journal::ResourceCharge,
    token: GrantToken,
    /// The authority that launched it; only it instructs it.
    from: Option<NodeId>,
    /// The list its job is in.
    list: Lineage,
    /// Set to the verdict that ended the grant, which stops the attempt.
    stale: watch::Sender<Option<&'static str>>,
    work: mpsc::UnboundedSender<Work>,
    /// Set while an instruction's work runs; a second one is `Busy`.
    busy: AtomicBool,
    /// The root, once prepared.
    root: OnceLock<AbsPath>,
    /// Its process groups are gone and its exit is about to be reported:
    /// only its records are left to close, so it takes no place (`admit`).
    over: AtomicBool,
}

/// The attempts this node runs for authorities.
pub(crate) struct Runner {
    executor: Arc<Executor>,
    host: OnceLock<Arc<dyn Host>>,
    /// Where the records of the launches taken live.
    taken: PathBuf,
    /// Who manages each list of jobs that changed hands.
    pub(crate) managers: Managers,
    limits: Option<(NodeId, Arc<crate::authority_config::RunnerLimits>)>,
    adaptive: Option<adaptive::Monitor>,
    attempts: Mutex<BTreeMap<AttemptId, Arc<Ctl>>>,
    heartbeat: Duration,
    beats: heartbeat::Batches,
    launches: AtomicU64,
    reports_sent: AtomicU64,
    reports_refused: AtomicU64,
    heartbeats: AtomicU64,
    stale_obeyed: AtomicU64,
    presented: AtomicU64,
    first_activity: activity::Recent,
}

impl std::fmt::Debug for Runner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Runner({})", self.taken.display())
    }
}

fn refused(reason: LaunchRefusal) -> LaunchAnswer {
    LaunchAnswer::Refused { reason }
}

fn instruct_refused(reason: InstructRefusal) -> InstructAnswer {
    InstructAnswer::Refused { reason }
}

/// The harness task's receipt when it never started.
fn blocked(task: fabric_core::managed::TaskId, reason: String) -> TaskReceipt {
    TaskReceipt {
        task,
        class: TaskClass::Harness,
        status: ReceiptStatus::Blocked { reason },
        exit: None,
        interrupted: false,
        workspace: None,
    }
}

/// Why an attempt's loop ended early.
enum Ended {
    /// The authority said the grant ended (a verdict or a refusal for
    /// which `ends_grant` holds), by that verdict's name; everything is
    /// stopped.
    Stale(&'static str),
}

impl Runner {
    /// A runner whose tasks the executor runs and whose launch records
    /// live under `taken`. The host is bound once the node exists.
    pub(crate) fn new(executor: Arc<Executor>, taken: PathBuf, managers: Managers) -> Self {
        Runner {
            executor,
            host: OnceLock::new(),
            taken,
            managers,
            limits: None,
            adaptive: None,
            attempts: Mutex::new(BTreeMap::new()),
            heartbeat: Duration::from_millis(HEARTBEAT_MS),
            beats: heartbeat::Batches::default(),
            launches: AtomicU64::new(0),
            reports_sent: AtomicU64::new(0),
            reports_refused: AtomicU64::new(0),
            heartbeats: AtomicU64::new(0),
            stale_obeyed: AtomicU64::new(0),
            presented: AtomicU64::new(0),
            first_activity: activity::Recent::default(),
        }
    }

    pub(crate) fn with_limits(
        mut self,
        node: NodeId,
        limits: Option<Arc<crate::authority_config::RunnerLimits>>,
    ) -> Self {
        self.adaptive = (std::env::var("FABRIC_RUNNER_ADAPTIVE").as_deref() == Ok("1"))
            .then(adaptive::Monitor::configured);
        self.limits = limits.map(|limits| (node, limits));
        self
    }

    // The caller holds the attempts lock through insertion. A charge lives from
    // preparation until the attempt's processes are gone. The authority grants
    // the next job as soon as it hears the exit, while the attempt that ended
    // still closes its records, so such an attempt no longer counts. At most
    // one per slot is left out: a dead link must not pile them up.
    fn admit(
        self: &Arc<Self>,
        attempts: &BTreeMap<AttemptId, Arc<Ctl>>,
        request: &LaunchRequest,
    ) -> Result<fabric_journal::ResourceCharge, LaunchRefusal> {
        let Some((node, limits)) = &self.limits else {
            return Ok(fabric_journal::ResourceCharge::default());
        };
        let slots = limits
            .slots_for(*node)
            .map(|slots| usize::from(slots.get()));
        let mut spare = slots.unwrap_or(1);
        let counted: Vec<&Arc<Ctl>> = attempts
            .values()
            .filter(|ctl| {
                let skip = spare > 0 && ctl.over.load(Ordering::Acquire);
                spare -= usize::from(skip);
                !skip
            })
            .collect();
        let resources = limits
            .resources
            .as_ref()
            .filter(|pool| pool.runners.contains_key(node));
        let charge = if let Some(pool) = resources {
            let charge = pool.charge(&request.intent, &request.policy);
            if !pool.admits(*node, std::iter::empty(), charge) {
                return Err(LaunchRefusal::Inconsistent {
                    reason: "job exceeds the local runner budget".into(),
                });
            }
            if !pool.admits(*node, counted.iter().map(|ctl| ctl.charge), charge) {
                return Err(LaunchRefusal::AtCapacity);
            }
            charge
        } else {
            fabric_journal::ResourceCharge::default()
        };
        if let Some(cap) = slots {
            if counted.len() >= cap {
                return Err(LaunchRefusal::AtCapacity);
            }
            // Only lower a configured local limit. A remote authority cannot
            // enable sampling or raise the worker's hard reservations.
            if cap > 1
                && resources.is_some()
                && let Some(monitor) = &self.adaptive
                && !monitor.permits(self, &counted, cap, request.policy.placement.disk_bytes)
            {
                return Err(LaunchRefusal::AtCapacity);
            }
        }
        Ok(charge)
    }

    /// Gives back the place of an attempt that is about to report its exit,
    /// when its processes are proven gone. One that is not keeps its place
    /// until it is forgotten.
    async fn leave_place(&self, ctl: &Ctl) {
        if self.limits.is_some() && self.executor.stopped(ctl.token.attempt).await {
            ctl.over.store(true, Ordering::Release);
        }
    }

    /// Binds the host; a second bind changes nothing.
    pub(crate) fn bind(&self, host: Arc<dyn Host>) {
        let _ = self.host.set(host);
    }

    /// The executor that runs the attempts' tasks.
    #[cfg(test)]
    pub(crate) fn executor(&self) -> &Arc<Executor> {
        &self.executor
    }

    #[cfg(test)]
    fn with_heartbeat(mut self, every: Duration) -> Self {
        self.heartbeat = every;
        self
    }

    /// What the runner counted.
    #[cfg_attr(not(test), expect(dead_code, reason = "read by the tests"))]
    pub(crate) fn counters(&self) -> Counters {
        Counters {
            launches: self.launches.load(Ordering::Relaxed),
            reports_sent: self.reports_sent.load(Ordering::Relaxed),
            reports_refused: self.reports_refused.load(Ordering::Relaxed),
            heartbeats: self.heartbeats.load(Ordering::Relaxed),
            stale_obeyed: self.stale_obeyed.load(Ordering::Relaxed),
            presented: self.presented.load(Ordering::Relaxed),
        }
    }

    /// The grants of the attempts this node runs now, and the attempts its
    /// executor holds open: what `gc` holds live on the launch path (ADR
    /// 0030). Read under the lock a launch takes before it writes
    /// anything of the attempt, so an attempt launched after this read
    /// left nothing a read before it saw.
    pub(crate) async fn running(&self) -> (Vec<GrantToken>, Vec<AttemptId>) {
        let tokens = self
            .attempts
            .lock()
            .await
            .values()
            .map(|ctl| ctl.token)
            .collect();
        (tokens, self.executor.open().await)
    }

    fn taken_path(&self, attempt: AttemptId) -> PathBuf {
        self.taken.join(format!("{attempt}.json"))
    }

    /// Takes in who manages a list of jobs. When that is another machine
    /// than before, what the one before it launched here is stopped, and
    /// the node learns of it. It is on disk before either.
    pub(crate) async fn hear(&self, told: &Succession) -> Result<Heard, HearError> {
        let heard = self.managers.hear(told)?;
        if heard == Heard::New {
            let (list, now) = (told.lineage(), told.manager());
            tracing::info!(%list, manager = %now, term = %told.term(), "who manages a list of jobs changed");
            for ctl in self.attempts.lock().await.values() {
                if ctl.list == list && ctl.from.unwrap_or(self.managers.own()) != now {
                    ctl.stale.send_replace(Some(SUPERSEDED));
                }
            }
            if let Some(host) = self.host.get().cloned() {
                host.managed_by(told.clone()).await;
            }
        }
        Ok(heard)
    }

    /// Whether `from` may launch a job of the list `told` names (ADR 0037).
    async fn check_manager(
        &self,
        from: Option<NodeId>,
        told: &Succession,
    ) -> Result<(), LaunchRefusal> {
        if told.manager() != from.unwrap_or(self.managers.own()) {
            return Err(LaunchRefusal::NotTheManager {
                reason: format!("the launch says that {} does", told.manager()),
            });
        }
        match self.hear(told).await {
            Ok(Heard::New | Heard::Known) => Ok(()),
            Ok(Heard::Below(by)) => Err(LaunchRefusal::Retired { by }),
            Err(HearError::NotBelieved(e)) => Err(LaunchRefusal::NotTheManager {
                reason: e.to_string(),
            }),
            Err(e) => Err(LaunchRefusal::Internal {
                reason: e.to_string(),
            }),
        }
    }

    fn record_launch(
        &self,
        token: GrantToken,
        from: Option<NodeId>,
        list: Lineage,
    ) -> Result<(), local::LocalError> {
        std::fs::create_dir_all(&self.taken).map_err(|source| local::LocalError::Io {
            path: self.taken.clone(),
            source,
        })?;
        local::write(
            &self.taken_path(token.attempt),
            &Taken {
                token,
                from,
                list: Some(list),
                ended: None,
            },
        )
    }

    /// Takes a grant: checks it, writes the launch record, answers, and
    /// runs the attempt in a task of its own. `from` is the authority
    /// (`None`: this node).
    pub(crate) async fn launch(
        self: &Arc<Self>,
        from: Option<NodeId>,
        request: LaunchRequest,
    ) -> LaunchAnswer {
        let Some(host) = self.host.get().cloned() else {
            return refused(LaunchRefusal::Internal {
                reason: "the runner is not bound to its node yet".into(),
            });
        };
        if let Err(reason) = request.check() {
            return refused(reason);
        }
        let token = request.token;
        for launch in &request.tasks {
            if !matches!(launch.class, TaskClass::Build | TaskClass::Test) {
                return refused(LaunchRefusal::Inconsistent {
                    reason: format!(
                        "task {} is of class {}, which runs no program",
                        launch.task,
                        launch.class.name()
                    ),
                });
            }
        }
        if let Err(reason) = self.check_manager(from, &request.managed_by).await {
            return refused(reason);
        }
        let mut attempts = self.attempts.lock().await;
        // Again under the lock `hear` stops attempts under: a hand-over
        // heard since then would otherwise miss this one.
        if let Some(by) = self.managers.above(&request.managed_by) {
            return refused(LaunchRefusal::Retired { by });
        }
        if attempts.contains_key(&token.attempt) {
            return refused(LaunchRefusal::AlreadyLaunched);
        }
        match local::read::<Taken>(&self.taken_path(token.attempt)) {
            Ok(Some(_)) => return refused(LaunchRefusal::AlreadyLaunched),
            Ok(None) => {}
            Err(e) => {
                return refused(LaunchRefusal::Internal {
                    reason: e.to_string(),
                });
            }
        }
        if let Some(current) = self.executor.current(token.job).await
            && current > token.generation
        {
            return refused(LaunchRefusal::Superseded { current });
        }
        // The machine behind a node ID can change between probe and launch.
        // Refuse before writing the taken marker or preparing the workspace.
        if let Some(need) = &request.policy.placement.platform
            && (need.os != std::env::consts::OS || need.arch != std::env::consts::ARCH)
        {
            return refused(LaunchRefusal::Inconsistent {
                reason: "runner platform changed since placement".into(),
            });
        }
        if !host.has_harness(&request.intent.harness).await {
            return refused(LaunchRefusal::HarnessMissing {
                harness: request.intent.harness.clone(),
            });
        }
        if let Some(name) = self
            .executor
            .unresolved(&request.policy.secrets)
            .into_iter()
            .next()
        {
            return refused(LaunchRefusal::SecretUnresolved { name });
        }
        let charge = match self.admit(&attempts, &request) {
            Ok(charge) => charge,
            Err(reason) => return refused(reason),
        };
        let list = request.managed_by.lineage();
        if let Err(e) = self.record_launch(token, from, list) {
            return refused(LaunchRefusal::Internal {
                reason: e.to_string(),
            });
        }
        let (work, rx) = mpsc::unbounded_channel();
        let ctl = Arc::new(Ctl {
            charge,
            token,
            from,
            list,
            stale: watch::Sender::new(None),
            work,
            busy: AtomicBool::new(false),
            root: OnceLock::new(),
            over: AtomicBool::new(false),
        });
        attempts.insert(token.attempt, Arc::clone(&ctl));
        drop(attempts);
        self.launches.fetch_add(1, Ordering::Relaxed);
        let runner = Arc::clone(self);
        tokio::spawn(async move {
            runner.run_attempt(host, from, ctl, request, rx).await;
        });
        LaunchAnswer::Accepted
    }

    /// Takes an instruction for an attempt this node runs from the
    /// authority `from` that launched it; answers at once.
    pub(crate) async fn instruct(
        &self,
        from: Option<NodeId>,
        token: GrantToken,
        instruction: Instruction,
    ) -> InstructAnswer {
        let Some(ctl) = self.attempts.lock().await.get(&token.attempt).cloned() else {
            return instruct_refused(InstructRefusal::NotRunning);
        };
        if ctl.from != from {
            // Another authority than the one that granted it names nothing
            // this node runs for it.
            return instruct_refused(InstructRefusal::NotRunning);
        }
        if let Some(current) = self.executor.current(token.job).await
            && current > token.generation
        {
            return instruct_refused(InstructRefusal::Superseded { current });
        }
        if ctl.token != token {
            return instruct_refused(InstructRefusal::NotRunning);
        }
        match instruction {
            Instruction::Spawn(launch) => self.spawn(&ctl, &launch).await,
            Instruction::Checkpoint { then } => {
                if ctl.busy.swap(true, Ordering::AcqRel) {
                    return instruct_refused(InstructRefusal::Busy {
                        what: "another instruction".into(),
                    });
                }
                if ctl.work.send(Work::Checkpoint(then)).is_err() {
                    return instruct_refused(InstructRefusal::NotRunning);
                }
                InstructAnswer::Accepted
            }
            Instruction::Stop { reason } => {
                if ctl.busy.swap(true, Ordering::AcqRel) {
                    return instruct_refused(InstructRefusal::Busy {
                        what: "another instruction".into(),
                    });
                }
                if ctl.work.send(Work::Stop(reason)).is_err() {
                    return instruct_refused(InstructRefusal::NotRunning);
                }
                InstructAnswer::Accepted
            }
        }
    }

    /// Spawns one build or test task of a running attempt.
    async fn spawn(&self, ctl: &Ctl, launch: &TaskLaunch) -> InstructAnswer {
        if let Err(error) = launch.program.check() {
            return instruct_refused(InstructRefusal::BadProgram(error));
        }
        if !matches!(launch.class, TaskClass::Build | TaskClass::Test) {
            return instruct_refused(InstructRefusal::Internal {
                reason: format!("a {} task runs no program", launch.class.name()),
            });
        }
        let (Some(root), Some(host)) = (ctl.root.get(), self.host.get()) else {
            return instruct_refused(InstructRefusal::Busy {
                what: "the root is being prepared".into(),
            });
        };
        let command = host.task_command(root, &launch.program);
        match self
            .executor
            .spawn(ctl.token.attempt, launch.task, launch.class, command)
            .await
        {
            Ok(_) => InstructAnswer::Accepted,
            Err(ExecutorError::Frozen { .. }) => instruct_refused(InstructRefusal::Frozen),
            Err(ExecutorError::NotRunning { .. }) => instruct_refused(InstructRefusal::NotRunning),
            Err(e) => instruct_refused(InstructRefusal::Internal {
                reason: e.to_string(),
            }),
        }
    }

    /// Forgets an attempt whose loop ended; its launch record stays.
    async fn forget(&self, attempt: AttemptId) {
        self.attempts.lock().await.remove(&attempt);
    }

    /// The runner loop of one attempt (the launch path, steps 1 to 10).
    #[expect(
        clippy::too_many_lines,
        reason = "the loop's steps read in their order in one place"
    )]
    async fn run_attempt(
        self: Arc<Self>,
        host: Arc<dyn Host>,
        from: Option<NodeId>,
        ctl: Arc<Ctl>,
        request: LaunchRequest,
        mut work: mpsc::UnboundedReceiver<Work>,
    ) {
        let token = ctl.token;
        let attempt = token.attempt;
        let budget = DrainBudget::new(request.policy.drain_budget_ms).unwrap_or_default();
        // Step 7's heartbeat runs beside everything else: a verdict that
        // the grant is stale reaches every wait below.
        let stale = ctl.stale.subscribe();
        let retry = Arc::new(Notify::new());
        let beat = self.monitor_grant(from, token, ctl.stale.clone(), Arc::clone(&retry));
        let reporter = Reporter {
            runner: &self,
            host: &*host,
            from,
            token,
            retry,
            stale,
        };
        let outcome = async {
            // Step 2: the root.
            let prepare_start = Instant::now();
            let prepared = match host.prepare(from, &request).await {
                Ok(prepared) => prepared,
                Err(reason) => {
                    reporter.fail_to_start(request.task, reason).await?;
                    return Ok(());
                }
            };
            let restoring = request.initial_checkpoint.is_some();
            if restoring {
                log_recovery_phase(token, "prepare", prepare_start);
            }
            // Step 1: the executor's attempt, with its root and secrets.
            self.executor
                .begin(
                    attempt,
                    token.job,
                    token.generation,
                    prepared.root.clone(),
                    request.policy.secrets.clone(),
                )
                .await;
            let _ = ctl.root.set(prepared.root.clone());
            host.attempt_root(attempt, Some((&request, &prepared.root)));
            // Step 3: what a continuation achieves; a refusal is never lowered.
            let achieved = match &request.continuation {
                Some(ask) => match ask.allowed.highest(&prepared.offered) {
                    Ok(achieved) => Some(achieved),
                    Err(refusal) => {
                        reporter
                            .fail_to_start(
                                request.task,
                                format!(
                                    "no allowed fidelity is offered here: {}",
                                    refusal
                                        .offered
                                        .iter()
                                        .map(|f| f.name())
                                        .collect::<Vec<_>>()
                                        .join(", ")
                                ),
                            )
                            .await?;
                        return Ok(());
                    }
                },
                None => None,
            };
            if achieved == Some(Fidelity::WorkspaceOnly) {
                // Workspace only starts no harness: the workspace is the work.
                reporter
                    .send(Observation::Started {
                        attempt,
                        generation: token.generation,
                    })
                    .await?;
                if let Some(ask) = &request.continuation {
                    reporter
                        .send(Observation::Continued {
                            attempt,
                            generation: token.generation,
                            from: ask.from,
                            achieved: Fidelity::WorkspaceOnly,
                            package: None,
                        })
                        .await?;
                }
                reporter
                    .send(Observation::Exited {
                        attempt,
                        generation: token.generation,
                        outcome: ExitOutcome::Succeeded,
                    })
                    .await?;
                return Ok(());
            }
            // Step 4: the harness task, through its adapter.
            let with_package = achieved == Some(Fidelity::NewNativeSessionWithPackage);
            let mut prompt = request.intent.goal.clone();
            prompt.push_str(&earlier_run(&request));
            if with_package && let Some(package) = &request.package {
                let path = package_path(&prepared.root, attempt);
                if let Err(e) = std::fs::write(&path, package.canonical_json()) {
                    reporter
                        .fail_to_start(request.task, format!("the package was not written: {e}"))
                        .await?;
                    return Ok(());
                }
                let _ = std::fmt::Write::write_fmt(
                    &mut prompt,
                    format_args!(
                        "\n\nThe work so far is described in the work package at {}.",
                        path.display()
                    ),
                );
            }
            let env = match self.executor.secret_env(attempt).await {
                Ok(env) => env,
                Err(e) => {
                    reporter.fail_to_start(request.task, e.to_string()).await?;
                    return Ok(());
                }
            };
            let plan = HarnessPlan {
                codex_model: request.intent.acceptance.iter().find_map(|line|
                    line.strip_prefix(fabric_core::managed::launch::DIRECT_CODEX_MODEL)
                        .map(str::to_owned)),
                direct_snapshot: request.intent.acceptance.iter().any(|s| s == crate::launch::OUTPUT_CRITERION),
                token,
                harness: request.intent.harness.clone(),
                root: prepared.root.clone(),
                resume: if achieved == Some(Fidelity::NativeSession) {
                    prepared.session.clone()
                } else {
                    None
                },
                prompt,
                env,
            };
            let launch_start = Instant::now();
            let mut harness = match host.launch_harness(plan).await {
                Ok(harness) => harness,
                Err(reason) => {
                    reporter.fail_to_start(request.task, reason).await?;
                    return Ok(());
                }
            };
            if restoring {
                log_recovery_phase(token, "harness_spawn", launch_start);
            }
            let adopt_start = Instant::now();
            if let Err(e) = self
                .executor
                .adopt(attempt, request.task, harness.pid(), None)
                .await
            {
                drop(harness);
                reporter.fail_to_start(request.task, e.to_string()).await?;
                return Ok(());
            }
            if let Err(reason) = harness.release() {
                let _ = self.executor.stop(attempt, budget).await;
                reporter.fail_to_start(request.task, reason).await?;
                return Ok(());
            }
            if restoring {
                log_recovery_phase(token, "harness_adopt_release", adopt_start);
            }
            let mut exit = harness.wait();
            let started_report = Instant::now();
            // Step 5: started, and what a continuation achieved.
            reporter
                .send(Observation::Started {
                    attempt,
                    generation: token.generation,
                })
                .await?;
            if restoring {
                log_recovery_phase(token, "started_report", started_report);
            }
            if let (Some(ask), Some(achieved)) = (&request.continuation, achieved) {
                reporter
                    .send(Observation::Continued {
                        attempt,
                        generation: token.generation,
                        from: ask.from,
                        achieved,
                        package: if with_package {
                            request.package.as_ref().map(fabric_core::managed::WorkPackage::digest)
                        } else {
                            None
                        },
                    })
                    .await?;
            }
            // Step 6: the build and test tasks the launch names; one that
            // does not start is reported `Blocked` with why, as a spawn
            // instruction that fails is refused with why.
            let mut unstarted = Vec::new();
            for launch in &request.tasks {
                let command = host.task_command(&prepared.root, &launch.program);
                if let Err(e) = self
                    .executor
                    .spawn(attempt, launch.task, launch.class, command)
                    .await
                {
                    tracing::warn!(%attempt, task = %launch.task, error = %e, "a task of the launch did not start");
                    unstarted.push(TaskReceipt {
                        class: launch.class,
                        ..blocked(launch.task, e.to_string())
                    });
                }
            }
            if !unstarted.is_empty() {
                reporter
                    .send(Observation::Receipts {
                        attempt,
                        generation: token.generation,
                        receipts: unstarted,
                    })
                    .await?;
            }
            // Steps 7 to 10.
            let mut stale = reporter.stale.clone();
            loop {
                tokio::select! {
                    changed = stale.changed() => {
                        if changed.is_err() {
                            return Err(Ended::Stale("unknown_job"));
                        }
                        if let Some(verdict) = *stale.borrow() {
                            return Err(Ended::Stale(verdict));
                        }
                    }
                    HarnessExit { code, turn_ok, limit } = &mut exit => {
                        // Step 8: the harness ended; what still runs is stopped.
                        let mut receipts = self.executor.stop(attempt, budget).await.unwrap_or_default();
                        for receipt in &mut receipts {
                            if receipt.task == request.task {
                                receipt.status = ReceiptStatus::Exited;
                                receipt.exit = code;
                                receipt.interrupted = false;
                                if let Some(limit) = &limit {
                                    // The authority and the clients read the
                                    // reason back; the outcome stays a failure.
                                    receipt.status = ReceiptStatus::Blocked { reason: limit.to_string() };
                                    receipt.exit = None;
                                }
                            }
                        }
                        let capture = turn_ok && code == Some(0) && request.intent.acceptance.iter()
                            .any(|s| s == crate::launch::OUTPUT_CRITERION);
                        let verified = !capture || self.final_output(&reporter, &prepared.root, request.task, &receipts).await?;
                        reporter.send(Observation::Receipts { attempt, generation: token.generation, receipts }).await?;
                        let outcome = if !turn_ok || !verified {
                            ExitOutcome::Failed { code: None }
                        } else if code == Some(0) {
                            ExitOutcome::Succeeded
                        } else {
                            ExitOutcome::Failed { code }
                        };
                        self.leave_place(&ctl).await;
                        reporter.send(Observation::Exited { attempt, generation: token.generation, outcome }).await?;
                        return Ok(());
                    }
                    next = work.recv() => {
                        let Some(next) = next else { return Ok(()); };
                        let done = match next {
                            Work::Checkpoint(AfterCut::PreparePortable { operation }) => {
                                self.portable_cut(&reporter, budget, operation).await?
                            }
                            Work::Checkpoint(AfterCut::PrepareNative) => {
                                self.native_cut(&reporter, budget, request.task).await?
                            }
                            Work::Checkpoint(then) => self.checkpoint(&reporter, budget, then).await?,
                            Work::Stop(_reason) => {
                                // Step 10.
                                let receipts = self.executor.stop(attempt, budget).await.unwrap_or_default();
                                reporter.send(Observation::Receipts { attempt, generation: token.generation, receipts }).await?;
                                self.leave_place(&ctl).await;
                                reporter.send(Observation::Exited { attempt, generation: token.generation, outcome: ExitOutcome::Cancelled }).await?;
                                true
                            }
                        };
                        ctl.busy.store(false, Ordering::Release);
                        if done {
                            // The harness process is the caller's to reap.
                            let _ = tokio::time::timeout(Duration::from_secs(5), &mut exit).await;
                            return Ok(());
                        }
                    }
                }
            }
        }
        .await;
        let end = match &outcome {
            Err(Ended::Stale(verdict)) => {
                self.stale_obeyed.fetch_add(1, Ordering::Relaxed);
                let _ = self.executor.stop(attempt, budget).await;
                TakenEnd::GrantEnded {
                    verdict: (*verdict).to_owned(),
                }
            }
            Ok(()) => TakenEnd::Finished,
        };
        self.mark_ended(&Taken {
            token,
            from,
            list: Some(ctl.list),
            ended: Some(end),
        });
        drop(beat);
        let _ = self.executor.end(attempt).await;
        host.attempt_root(attempt, None);
        self.forget(attempt).await;
    }

    /// The harness has exited and its process group has been stopped. Do
    /// not release the grant until the authority has verified the bytes.
    async fn final_output(
        &self,
        reporter: &Reporter<'_>,
        root: &AbsPath,
        primary: fabric_core::managed::TaskId,
        receipts: &[TaskReceipt],
    ) -> Result<bool, Ended> {
        let token = reporter.token;
        let attempt = token.attempt;
        if !receipts.iter().any(|r| r.task == primary && r.passed())
            || !self.executor.blockers(attempt, root).await.is_empty()
        {
            tracing::warn!(%attempt, "final workspace is not quiescent or lacks an exit receipt");
            return Ok(false);
        }
        let stopped = crate::executor::Quiescence {
            receipts: receipts.to_owned(),
            blockers: Vec::new(),
        };
        let snapshot = match self.executor.final_cut(attempt, &stopped).await {
            Ok(cut) => cut.snapshot,
            Err(error) => {
                tracing::warn!(%attempt, %error, "final workspace capture failed");
                return Ok(false);
            }
        };
        let report = reporter.send(Observation::Captured {
            attempt,
            generation: token.generation,
            snapshot,
            cut: token.output_digest(snapshot),
        });
        if let Ok(answer) = tokio::time::timeout(Duration::from_mins(1), report).await {
            Ok(matches!(answer?, ReportAnswer::Recorded { .. }))
        } else {
            tracing::warn!(%attempt, %snapshot, "final workspace was not acknowledged in time");
            Ok(false)
        }
    }

    async fn native_cut(
        &self,
        reporter: &Reporter<'_>,
        budget: DrainBudget,
        task: fabric_core::managed::TaskId,
    ) -> Result<bool, Ended> {
        let token = reporter.token;
        let deadline = tokio::time::Instant::now() + budget.duration();
        let prepared =
            tokio::time::timeout_at(deadline, self.executor.hold_cut(token.attempt, true)).await;
        // The guard owns its post-signal verification deadline. Do not
        // report a capture rollback once termination was requested.
        let reason = match prepared {
            Ok(Ok((mut hold, cut))) => match hold.stop(deadline).await {
                Ok(crate::executor::ReleaseProof::Stopped) => {
                    let answer = reporter
                        .send(Observation::Checkpointed {
                            attempt: token.attempt,
                            generation: token.generation,
                            snapshot: cut.snapshot,
                            cut,
                        })
                        .await?;
                    if matches!(answer, ReportAnswer::Recorded { .. }) {
                        if let Err(error) = self.executor.confirm_departure(token.attempt).await {
                            tracing::warn!(%error, "could not confirm departure after yield");
                        }
                    } else {
                        reporter
                            .send(Observation::Exited {
                                attempt: token.attempt,
                                generation: token.generation,
                                outcome: ExitOutcome::Failed { code: None },
                            })
                            .await?;
                    }
                    return Ok(true);
                }
                Ok(crate::executor::ReleaseProof::Unknown) => {
                    tracing::warn!(attempt = %token.attempt, "native source termination was not verified");
                    return Ok(false);
                }
                Err(reason) => reason,
            },
            Ok(Err(reason)) => reason,
            Err(_) => "native capture deadline elapsed".into(),
        };
        // The process guard has lifted the hold. Also unfreeze spawning.
        let _ = self.executor.resume(token.attempt).await;
        tracing::warn!(attempt = %token.attempt, %reason, "native preemption refused");
        reporter
            .send(Observation::HandoffBlocked {
                attempt: token.attempt,
                generation: token.generation,
                blockers: vec![fabric_core::managed::HandoffBlocker::CheckpointFailed {
                    task,
                    reason: "could not verify a native cut before release".into(),
                }],
            })
            .await?;
        Ok(false)
    }

    async fn portable_cut(
        &self,
        reporter: &Reporter<'_>,
        budget: DrainBudget,
        operation: OperationId,
    ) -> Result<bool, Ended> {
        let token = reporter.token;
        let deadline = tokio::time::Instant::now() + budget.duration();
        let prepared = tokio::time::timeout_at(deadline, async {
            let (hold, cut) = self
                .executor
                .hold_cut(token.attempt, false)
                .await
                .map_err(Ok)?;
            loop {
                let answer = reporter
                    .send(Observation::PortableCutPrepared {
                        operation,
                        attempt: token.attempt,
                        generation: token.generation,
                        cut: cut.clone(),
                    })
                    .await
                    .map_err(Err)?;
                match answer {
                    ReportAnswer::PortableAccepted { snapshot } if snapshot == cut.snapshot => {
                        return Ok((hold, cut));
                    }
                    ReportAnswer::PortablePending => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                    _ => {
                        return Err(Ok(
                            "the authority did not approve the held portable cut".into()
                        ));
                    }
                }
            }
        })
        .await;
        match prepared {
            Ok(Err(Err(ended))) => return Err(ended),
            Ok(Ok((mut hold, cut))) => {
                match hold.stop(deadline).await {
                    Ok(crate::executor::ReleaseProof::Stopped) => {
                        reporter
                            .send(Observation::Checkpointed {
                                attempt: token.attempt,
                                generation: token.generation,
                                snapshot: cut.snapshot,
                                cut,
                            })
                            .await?;
                        return Ok(true);
                    }
                    Ok(crate::executor::ReleaseProof::Unknown) => {
                        tracing::warn!(attempt = %token.attempt, "portable source termination was not verified");
                        // Keep the executor frozen and wait for the owned child
                        // to exit normally. No planned handoff may be placed.
                        return Ok(false);
                    }
                    Err(reason) => {
                        tracing::warn!(attempt = %token.attempt, %reason, "the portable release was refused");
                    }
                }
            }
            Ok(Err(Ok(reason))) => {
                tracing::warn!(attempt = %token.attempt, %reason, "the portable cut was aborted");
            }
            Err(_) => {
                tracing::warn!(attempt = %token.attempt, "the portable cut approval timed out");
            }
        }
        let _ = self.executor.resume(token.attempt).await;
        reporter
            .send(Observation::PortableCutAborted {
                attempt: token.attempt,
                generation: token.generation,
                operation,
            })
            .await?;
        Ok(false)
    }

    /// Step 9: quiesce, then a cut reported, or the blockers reported.
    /// True when the attempt ended with it.
    async fn checkpoint(
        &self,
        reporter: &Reporter<'_>,
        budget: DrainBudget,
        then: AfterCut,
    ) -> Result<bool, Ended> {
        let token = reporter.token;
        let attempt = token.attempt;
        let quiescence = match self.executor.quiesce(attempt, budget, then).await {
            Ok(quiescence) => quiescence,
            Err(e) => {
                tracing::warn!(%attempt, error = %e, "the quiescence failed");
                return Ok(false);
            }
        };
        tracing::debug!(%attempt, blockers = quiescence.blockers.len(), receipts = quiescence.receipts.len(), "quiesced");
        if !quiescence.blockers.is_empty() {
            reporter
                .send(Observation::HandoffBlocked {
                    attempt,
                    generation: token.generation,
                    blockers: quiescence.blockers,
                })
                .await?;
            let _ = self.executor.resume(attempt).await;
            return Ok(false);
        }
        let cut = match self.executor.cut(attempt, &quiescence).await {
            Ok(cut) => cut,
            Err(e) => {
                reporter
                    .send(Observation::HandoffBlocked {
                        attempt,
                        generation: token.generation,
                        blockers: vec![fabric_core::managed::HandoffBlocker::CheckpointFailed {
                            task: quiescence
                                .receipts
                                .first()
                                .map_or(fabric_core::managed::TaskId::from_bytes([0; 16]), |r| {
                                    r.task
                                }),
                            reason: e.to_string(),
                        }],
                    })
                    .await?;
                let _ = self.executor.resume(attempt).await;
                return Ok(false);
            }
        };
        tracing::debug!(%attempt, snapshot = %cut.snapshot, "cut");
        // A cut that ends the attempt stops what still runs before it is
        // reported: the authority places the replacement as soon as the
        // cut is recorded, so nothing of this attempt may run by then.
        let stopped = match then {
            AfterCut::End => Some(
                self.executor
                    .stop(attempt, budget)
                    .await
                    .unwrap_or_default(),
            ),
            AfterCut::Resume | AfterCut::PreparePortable { .. } | AfterCut::PrepareNative => None,
        };
        let answer = reporter
            .send(Observation::Checkpointed {
                attempt,
                generation: token.generation,
                snapshot: cut.snapshot,
                cut,
            })
            .await?;
        if matches!(answer, ReportAnswer::Recorded { .. }) {
            // Only a recorded cut is a departure: a refused one is never
            // continued from, so its state must not count at a restore here.
            if let Err(e) = self.executor.confirm_departure(attempt).await {
                tracing::warn!(%attempt, error = %e, "the departure of the cut's harness state was not confirmed");
            }
        }
        if let Some(receipts) = stopped {
            if !matches!(answer, ReportAnswer::Recorded { .. }) {
                // The cut was refused and nothing runs any more: the
                // attempt's end is reported as a failure, so its task is
                // free for another continue.
                reporter
                    .send(Observation::Receipts {
                        attempt,
                        generation: token.generation,
                        receipts,
                    })
                    .await?;
                reporter
                    .send(Observation::Exited {
                        attempt,
                        generation: token.generation,
                        outcome: ExitOutcome::Failed { code: None },
                    })
                    .await?;
            }
            return Ok(true);
        }
        // Resumed, or refused for another reason than a stale grant: the
        // attempt goes on.
        let _ = self.executor.resume(attempt).await;
        Ok(false)
    }
}

/// The name a report refusal is recorded under in a taken marker.
fn refusal_name(reason: &ReportRefusal) -> &'static str {
    match reason {
        ReportRefusal::StaleGeneration { .. } => "stale",
        ReportRefusal::UnknownJob => "unknown_job",
        ReportRefusal::UnknownAttempt => "unknown_attempt",
        ReportRefusal::WrongNode => "wrong_node",
        ReportRefusal::Superseded { .. } => "superseded",
        ReportRefusal::NotWritable { .. } => "not_writable",
        ReportRefusal::TokenMismatch => "token_mismatch",
        ReportRefusal::NotReportable => "not_reportable",
        ReportRefusal::Domain { .. } => "domain",
        ReportRefusal::Unavailable => "unavailable",
    }
}

impl Runner {
    /// Writes how this node's part in `token`'s grant ended into its
    /// marker; a marker that cannot be written is logged, never retried
    /// into a second run.
    fn mark_ended(&self, marker: &Taken) {
        let attempt = marker.token.attempt;
        if let Err(e) = local::write(&self.taken_path(attempt), marker) {
            tracing::warn!(%attempt, error = %e, "the taken marker was not updated");
        }
    }

    /// After a restart: every grant this node had taken and not seen end
    /// is presented to its authority in a heartbeat until the authority
    /// answers it, and its marker records the answer. None is resumed: the
    /// node's handles on its processes died with the previous run, and
    /// what that run left running was stopped before this one started
    /// (`Executor::recover`). A grant the authority still holds live is
    /// left to fall silent, so its loss handling and recovery policy
    /// decide it (ADR 0028). Returns the markers it wrote, in attempt order.
    pub(crate) async fn present_taken(&self) -> Vec<Taken> {
        let Some(host) = self.host.get().cloned() else {
            return Vec::new();
        };
        let mut open: Vec<Taken> = match std::fs::read_dir(&self.taken) {
            Ok(entries) => {
                let mut found: Vec<Taken> = entries
                    .flatten()
                    .filter_map(|e| local::read::<Taken>(&e.path()).ok().flatten())
                    .filter(|t| t.ended.is_none())
                    .collect();
                found.sort_by_key(|t| t.token.attempt);
                found
            }
            Err(_) => Vec::new(),
        };
        let running = self.attempts.lock().await;
        open.retain(|t| !running.contains_key(&t.token.attempt));
        drop(running);
        let mut written = Vec::new();
        let mut interval = tokio::time::interval(self.heartbeat);
        while !open.is_empty() {
            interval.tick().await;
            let mut still = Vec::new();
            for taken in open {
                // Its list has another manager, so there is nobody to ask.
                let from = taken.from.unwrap_or(self.managers.own());
                if taken
                    .list
                    .is_some_and(|list| self.managers.left(list, from))
                {
                    let marker = Taken {
                        ended: Some(TakenEnd::GrantEnded {
                            verdict: SUPERSEDED.to_owned(),
                        }),
                        ..taken
                    };
                    self.mark_ended(&marker);
                    written.push(marker);
                    continue;
                }
                let answer = host
                    .heartbeat(
                        taken.from,
                        Heartbeat {
                            activity: None,
                            attempts: vec![taken.token],
                            running: false,
                        },
                    )
                    .await;
                let verdict = answer.ok().and_then(|a| {
                    a.verdicts
                        .into_iter()
                        .find(|(attempt, _)| *attempt == taken.token.attempt)
                        .map(|(_, v)| v)
                });
                let Some(verdict) = verdict else {
                    still.push(taken);
                    continue;
                };
                self.presented.fetch_add(1, Ordering::Relaxed);
                let trace = host.trace();
                if trace.on() {
                    trace.emit(crate::otel::hooks::present(
                        &taken.token,
                        taken.from,
                        &verdict,
                    ));
                }
                let end = if verdict.ends_grant() {
                    TakenEnd::GrantEnded {
                        verdict: verdict.name().to_owned(),
                    }
                } else {
                    TakenEnd::Abandoned {
                        verdict: verdict.name().to_owned(),
                    }
                };
                tracing::info!(attempt = %taken.token.attempt, verdict = verdict.name(), "a grant taken before the restart was presented; it is not resumed");
                let marker = Taken {
                    ended: Some(end),
                    ..taken
                };
                self.mark_ended(&marker);
                written.push(marker);
            }
            open = still;
        }
        written
    }
}

/// Where a continuation's package is written: beside the root.
fn package_path(root: &AbsPath, attempt: AttemptId) -> PathBuf {
    let root = std::path::Path::new(root.as_str());
    root.parent()
        .unwrap_or(root)
        .join(format!("package-{attempt}.json"))
}

/// The reports of one attempt: in order, one in flight; a link failure or
/// `Unavailable` waits for the next heartbeat answer and sends again.
struct Reporter<'a> {
    runner: &'a Runner,
    host: &'a dyn Host,
    from: Option<NodeId>,
    token: GrantToken,
    retry: Arc<Notify>,
    stale: watch::Receiver<Option<&'static str>>,
}

impl Reporter<'_> {
    async fn send(&self, observation: Observation) -> Result<ReportAnswer, Ended> {
        let mut stale = self.stale.clone();
        loop {
            if let Some(verdict) = *stale.borrow() {
                return Err(Ended::Stale(verdict));
            }
            let report = Report {
                token: self.token,
                observation: observation.clone(),
            };
            match self.host.report(self.from, report).await {
                Ok(ReportAnswer::Refused {
                    reason: ReportRefusal::Unavailable,
                })
                | Err(_) => {
                    tokio::select! {
                        () = self.retry.notified() => {}
                        _ = stale.changed() => {}
                    }
                }
                Ok(answer) => {
                    self.runner.reports_sent.fetch_add(1, Ordering::Relaxed);
                    if let ReportAnswer::Refused { reason } = &answer {
                        self.runner.reports_refused.fetch_add(1, Ordering::Relaxed);
                        tracing::info!(attempt = %self.token.attempt, ?reason, "a report was refused");
                        if reason.ends_grant() {
                            return Err(Ended::Stale(refusal_name(reason)));
                        }
                    }
                    return Ok(answer);
                }
            }
        }
    }

    /// Steps 2 and 3 failing: the harness receipt `Blocked`, then `Failed`.
    async fn fail_to_start(
        &self,
        task: fabric_core::managed::TaskId,
        reason: String,
    ) -> Result<(), Ended> {
        self.send(Observation::Receipts {
            attempt: self.token.attempt,
            generation: self.token.generation,
            receipts: vec![blocked(task, reason)],
        })
        .await?;
        self.send(Observation::Exited {
            attempt: self.token.attempt,
            generation: self.token.generation,
            outcome: ExitOutcome::Failed { code: None },
        })
        .await?;
        Ok(())
    }
}

/// How long a report or a heartbeat waits for the authority's answer.
const LINK_DEADLINE: Duration = Duration::from_secs(10);

/// The node a runner runs on: its sources, store, adapters and links.
pub(crate) struct NodeHost {
    node: std::sync::Weak<crate::node::Node>,
    capturer: Arc<crate::capturer::NodeCapturer>,
}

impl NodeHost {
    pub(crate) fn new(
        node: std::sync::Weak<crate::node::Node>,
        capturer: Arc<crate::capturer::NodeCapturer>,
    ) -> Self {
        NodeHost { node, capturer }
    }

    fn node(&self) -> Result<Arc<crate::node::Node>, String> {
        self.node
            .upgrade()
            .ok_or_else(|| "the node is stopping".to_owned())
    }
}

/// A harness its adapter started, which this node reaps.
struct AdapterHarness(
    fabric_harness::Running,
    Option<tokio::task::JoinHandle<bool>>,
    Account,
);

/// How long a failed turn's output is awaited after its process ended.
const LAST_OUTPUT: Duration = Duration::from_secs(2);

/// The turn as the account it runs on sees it: what its end says of the
/// next turn on this node (`placement::readiness`).
struct Account {
    node: std::sync::Weak<crate::node::Node>,
    harness: HarnessKind,
    /// The job brought its own account, so its end says nothing of this node's.
    own: bool,
    /// The failure the turn printed, from the task that reads its output.
    failure: Option<tokio::task::JoinHandle<Option<String>>>,
}

impl Account {
    /// Records how the turn that exited with `code` ended, and returns the
    /// usage limit that ended it. The failure text goes no further.
    async fn settle(self, code: Option<i32>) -> Option<UsageLimit> {
        let node = self.node.upgrade().filter(|_| !self.own)?;
        let code = code?;
        node.readiness.turn_ended(&self.harness, code == 0).await;
        if code == 0 {
            return None;
        }
        let failure = tokio::time::timeout(LAST_OUTPUT, self.failure?).await;
        let failure = failure.ok()?.ok()??;
        let limit = fabric_harness::usage_limit::UsageLimit::read(
            &self.harness,
            &failure,
            crate::clock::now_ms(),
        )?;
        node.readiness.limited(&self.harness, limit.resets_ms);
        Some(UsageLimit {
            agent: self.harness.to_string(),
            node: node.id,
            until_ms: limit.resets_ms,
        })
    }
}

impl HarnessProcess for AdapterHarness {
    fn pid(&self) -> u32 {
        self.0.pid().get()
    }
    fn release(&mut self) -> Result<(), String> {
        self.0.release().map_err(|e| e.to_string())
    }
    fn wait(self: Box<Self>) -> BoxFuture<'static, HarnessExit> {
        let Self(mut running, turn, account) = *self;
        Box::pin(async move {
            let code = running
                .child_mut()
                .wait()
                .await
                .ok()
                .and_then(|status| status.code());
            // The protocol driver normally reports before closing stdin. If a
            // broken peer exits early, do not wait forever for a missing report.
            let turn_ok = match turn {
                None => true,
                Some(mut task) => {
                    let ok = matches!(
                        tokio::time::timeout(Duration::from_secs(2), &mut task).await,
                        Ok(Ok(true))
                    );
                    if !ok {
                        task.abort();
                        tracing::warn!("managed harness turn failed or did not finish");
                    }
                    ok
                }
            };
            let limit = account.settle(code).await;
            HarnessExit {
                code,
                turn_ok,
                limit,
            }
        })
    }
}

/// The harness state a cut holds, as its manifest names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CapturedSession {
    /// The harness that wrote it.
    pub harness: HarnessKind,
    /// The session it continues.
    pub session: SessionId,
    /// The root and home it was captured under (ADR 0011).
    pub layout: PathLayout,
    /// The version that last wrote it, when the manifest names one.
    pub writer: Option<HarnessVersion>,
}

/// What this node offers a continuation of `harness` from a cut that holds
/// `captured`, with `advert` its own and `here` its physical root and home,
/// and the session it restores for it: one only when the continuation
/// allows a native session and this node can offer one. The layout is the
/// same only when the harness, the root and the home all are (ADR 0011).
pub(crate) fn continuation_offer(
    harness: &HarnessKind,
    allowed: AllowedFidelity,
    captured: Option<&CapturedSession>,
    here: &PathLayout,
    advert: &NodeAdvert,
) -> (Vec<Fidelity>, Option<SessionId>) {
    let same = captured.filter(|c| c.harness == *harness && c.layout == *here);
    let writer = same.and_then(|c| c.writer.as_ref());
    let offered = fabric_core::managed::offered_fidelity(harness, writer, advert, same.is_some());
    let restore = same
        .filter(|_| allowed.native_session && offered.contains(&Fidelity::NativeSession))
        .map(|c| c.session.clone());
    (offered, restore)
}

/// Reads the harness state a restore wrote to `dir`; `None` when the cut
/// held none, which leaves `dir` absent or empty. A state that is there
/// and cannot be read is an error.
fn captured_in(dir: &std::path::Path) -> Result<Option<CapturedSession>, String> {
    match std::fs::read_dir(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
        Ok(mut entries) => {
            if entries.next().is_none() {
                return Ok(None);
            }
        }
    }
    let manifest = fabric_harness::manifest::StateManifest::read(dir)
        .map_err(|e| format!("the cut's harness state cannot be read: {e}"))?;
    Ok(Some(CapturedSession {
        harness: manifest.kind().clone(),
        session: manifest.session().clone(),
        layout: PathLayout {
            home: manifest.home().clone(),
            root: manifest.root().clone(),
        },
        writer: manifest
            .harness_version()
            .and_then(|v| HarnessVersion::parse(v).ok()),
    }))
}

/// Removes `dir`, this node's own copy of a cut's harness state.
fn remove_state(dir: &std::path::Path) -> Result<(), String> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}: {e}", dir.display()))
        }
        _ => Ok(()),
    }
}

/// What this node offers the continuation `ask` of `request` from the
/// root it prepared, and the session it restored for a native session:
/// the cut's harness state in `state_dir` goes back through the adapter's
/// restore, as `job resume` does, when the layout is the same. A refusal
/// there fails the launch, never lowers the fidelity.
async fn native_offer(
    node: &crate::node::Node,
    request: &LaunchRequest,
    ask: &fabric_core::managed::launch::ContinuationAsk,
    root: &AbsPath,
    state_dir: Option<&std::path::Path>,
) -> Result<(Vec<Fidelity>, Option<SessionId>), String> {
    let wire = fabric_net::rpc::Advertise {
        job: request.token.job,
        harness: request.intent.harness.clone(),
        root: root.clone(),
        snapshot: request.initial_checkpoint,
        secrets: Vec::new(),
    };
    let advert = crate::placement::advert_from_wire(&node.installed_advert(&wire).await);
    let harness_env = node
        .harness_env(&node.node_env())
        .map_err(|e| e.to_string())?;
    let physical = std::fs::canonicalize(root.as_str())
        .ok()
        .and_then(|p| AbsPath::parse(p.to_str()?).ok())
        .ok_or_else(|| format!("{root} has no physical path"))?;
    let here = PathLayout {
        home: harness_env.home.clone(),
        root: physical,
    };
    offer_restoring(
        &request.intent.harness,
        ask.allowed,
        state_dir,
        std::path::Path::new(root.as_str()),
        &here,
        &advert,
        || {
            crate::harnesses::adapter(&request.intent.harness, &harness_env, None)
                .map_err(|e| e.to_string())
        },
    )
    .await
}

/// The offer of a node whose layout is `here` for a continuation from a
/// cut whose harness state is in `state_dir`, and the session it restored
/// for the workspace at `workspace` through the adapter `adapter` builds. A state that cannot be
/// read, or a restore that refuses, is an error: never a lower fidelity.
async fn offer_restoring(
    harness: &HarnessKind,
    allowed: AllowedFidelity,
    state_dir: Option<&std::path::Path>,
    workspace: &std::path::Path,
    here: &PathLayout,
    advert: &NodeAdvert,
    adapter: impl FnOnce() -> Result<Box<dyn fabric_harness::Harness>, String>,
) -> Result<(Vec<Fidelity>, Option<SessionId>), String> {
    let captured = match state_dir {
        Some(dir) => captured_in(dir)?,
        None => None,
    };
    let (offered, session) = continuation_offer(harness, allowed, captured.as_ref(), here, advert);
    if let (Some(_), Some(dir)) = (&session, state_dir) {
        adapter()?
            .restore(workspace, dir)
            .await
            .map_err(|e| format!("the harness state was not restored: {e}"))?;
    }
    Ok((offered, session))
}

/// Moves a root a previous attempt left aside, so the new attempt's
/// preparation starts from an empty directory and nothing is lost.
fn set_aside(root: &std::path::Path, attempt: AttemptId) -> Result<(), String> {
    let Ok(mut entries) = std::fs::read_dir(root) else {
        return Ok(());
    };
    if entries.next().is_none() {
        return Ok(());
    }
    let name = root
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| format!("{} has no name", root.display()))?;
    let aside = root.with_file_name(format!("{name}.before-{attempt}"));
    std::fs::rename(root, &aside).map_err(|e| format!("{}: {e}", root.display()))
}

/// Reads the turn a headless harness prints to its end: for its session,
/// which `capturer` keeps, and its failure, which it returns. The rest is
/// dropped, so a full pipe never stops the harness.
async fn read_turn(
    stdout: tokio::process::ChildStdout,
    harness: HarnessKind,
    capturer: Arc<crate::capturer::NodeCapturer>,
    recent: activity::Recent,
    token: GrantToken,
    launch_start: Instant,
) -> Option<String> {
    use tokio::io::AsyncBufReadExt;

    let read_line: Option<fn(&mut fabric_harness::TurnReport, &str) -> bool> = match harness {
        HarnessKind::ClaudeCode => Some(fabric_harness::claude::ClaudeCode::read_headless_line),
        HarnessKind::OpenCode => Some(fabric_harness::opencode::OpenCode::read_headless_line),
        HarnessKind::Pi => Some(fabric_harness::pi::Pi::read_headless_line),
        HarnessKind::GeminiCli => Some(fabric_harness::gemini::GeminiCli::read_headless_line),
        HarnessKind::CursorAgent => Some(fabric_harness::cursor::CursorAgent::read_headless_line),
        HarnessKind::Codex => {
            return activity::capture_codex(stdout, &capturer, Some(&recent), token, launch_start)
                .await;
        }
        HarnessKind::Acp { .. } => None,
    };
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let mut report = fabric_harness::TurnReport::default();
    let mut named = false;
    while let Ok(Some(line)) = lines.next_line().await {
        if let Some(read) = read_line {
            read(&mut report, &line);
            if !named && let Some(session) = report.session.clone() {
                capturer.set_session(token.attempt, session);
                named = true;
            }
        }
    }
    report.failure
}

impl Host for NodeHost {
    fn managed_by(&self, now: Succession) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let Ok(node) = self.node() else { return };
            node.tell_open_sessions();
            node.stop_managing(now).await;
        })
    }

    fn state_root(&self) -> Option<PathBuf> {
        Some(self.node.upgrade()?.cfg.state.root().to_owned())
    }

    fn trace(&self) -> crate::otel::Tracer {
        self.node()
            .map_or_else(|_| crate::otel::Tracer::off(), |node| node.trace.clone())
    }

    fn has_harness(&self, harness: &HarnessKind) -> BoxFuture<'_, bool> {
        let harness = harness.clone();
        Box::pin(async move {
            let Ok(node) = self.node() else {
                return false;
            };
            let env = node.node_env();
            if let HarnessKind::Acp { program, .. } = &harness {
                return crate::facts::find_on_path(program.as_str(), env.path_var()).is_some();
            }
            let Ok(harness_env) = node.harness_env(&env) else {
                return false;
            };
            match crate::harnesses::adapter(&harness, &harness_env, None) {
                Ok(adapter) => matches!(adapter.detect().await, Ok(Some(_))),
                Err(_) => false,
            }
        })
    }

    fn prepare<'a>(
        &'a self,
        from: Option<NodeId>,
        request: &'a LaunchRequest,
    ) -> BoxFuture<'a, Result<Prepared, String>> {
        Box::pin(async move {
            let node = self.node()?;
            let job = request.token.job;
            let root = crate::sources::root_for(&node, job);
            set_aside(&root, request.token.attempt)?;
            let source = match request.initial_checkpoint {
                Some(snapshot) => {
                    let check_start = Instant::now();
                    let complete = crate::transfer::is_complete(&node.store, snapshot)
                        .await
                        .map_err(|e| e.to_string())?;
                    log_recovery_phase(request.token, "checkpoint_check", check_start);
                    if !complete
                        && let Some(peer) = request.snapshot_at
                        && peer != node.id
                    {
                        let fetch_start = Instant::now();
                        node.fetch_launch_base(from, peer, snapshot, request)
                            .await
                            .map_err(|e| e.to_string())?;
                        log_recovery_phase(request.token, "checkpoint_fetch", fetch_start);
                    }
                    fabric_core::managed::SourceBinding::Snapshot { snapshot }
                }
                None => request.source.clone(),
            };
            // A continuation that allows a native session takes the cut's
            // harness state too, into this node's own copy of it.
            let native = request.initial_checkpoint.is_some()
                && request
                    .continuation
                    .as_ref()
                    .is_some_and(|ask| ask.allowed.native_session);
            let state_dir = native.then(|| {
                node.cfg
                    .state
                    .root()
                    .join("runs")
                    .join("restored")
                    .join(request.token.attempt.to_string())
            });
            if let Some(dir) = &state_dir {
                remove_state(dir)?;
                if let Some(parent) = dir.parent() {
                    std::fs::create_dir_all(parent)
                        .map_err(|e| format!("{}: {e}", parent.display()))?;
                }
            }
            let restore_start = Instant::now();
            let prepared = crate::sources::prepare(&node, job, &source, state_dir.clone())
                .await
                .map_err(|e| e.to_string())?;
            if request.initial_checkpoint.is_some() {
                log_recovery_phase(request.token, "workspace_restore", restore_start);
            }
            let root = match prepared {
                crate::sources::Prepared::Cloned { root, .. }
                | crate::sources::Prepared::Restored { root, .. }
                | crate::sources::Prepared::Empty { root } => root,
            };
            let Some(ask) = &request.continuation else {
                return Ok(Prepared {
                    root,
                    offered: Vec::new(),
                    session: None,
                });
            };
            let offer = native_offer(&node, request, ask, &root, state_dir.as_deref()).await;
            if let Some(dir) = &state_dir {
                remove_state(dir)?;
            }
            let (offered, session) = offer?;
            Ok(Prepared {
                root,
                offered,
                session,
            })
        })
    }

    fn launch_harness(
        &self,
        plan: HarnessPlan,
    ) -> BoxFuture<'_, Result<Box<dyn HarnessProcess>, String>> {
        Box::pin(async move {
            let launch_start = Instant::now();
            let node = self.node()?;
            let tool_env = node.node_env();
            let harness_env = node.harness_env(&tool_env).map_err(|e| e.to_string())?;
            let token = plan.token;
            let recent = node.runner.first_activity.clone();
            let adapter = plan.managed_adapter(&harness_env, &node.runner, launch_start)?;
            let own = crate::placement::readiness::own_account(
                plan.env.iter().map(|(name, _)| name.as_str()),
            );
            let env = HarnessPlan::environment(plan.env);
            let launch = fabric_harness::Launch::Headless {
                resume: plan.resume,
                prompt: plan.prompt,
            };
            let mut running = adapter
                .launch(std::path::Path::new(plan.root.as_str()), launch, &env)
                .await
                .map_err(|e| e.to_string())?;
            drop(env);
            let capturer = Arc::clone(&self.capturer);
            let attempt = plan.token.attempt;
            let failure = running.child_mut().stdout.take().map(|stdout| {
                let recent = node.runner.first_activity.clone();
                let kind = plan.harness.clone();
                tokio::spawn(read_turn(
                    stdout,
                    kind,
                    capturer,
                    recent,
                    token,
                    launch_start,
                ))
            });
            if let Some(stderr) = running.child_mut().stderr.take() {
                tokio::spawn(async move {
                    let mut stderr = stderr;
                    let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
                });
            }
            let turn = running.take_turn().map(|mut turn| {
                let capturer = Arc::clone(&self.capturer);
                tokio::spawn(async move {
                    while let Some(event) = turn.next().await {
                        match event {
                            fabric_harness::TurnEvent::Session(session) => {
                                capturer.set_session(attempt, session);
                            }
                            fabric_harness::TurnEvent::Activity(event) => {
                                recent.event(token, launch_start, event);
                            }
                            fabric_harness::TurnEvent::Ended(report) => {
                                return report.failure.is_none();
                            }
                        }
                    }
                    false
                })
            });
            let account = Account {
                node: self.node.clone(),
                harness: plan.harness,
                own,
                failure,
            };
            Ok(Box::new(AdapterHarness(running, turn, account)) as Box<dyn HarnessProcess>)
        })
    }

    fn task_command(&self, root: &AbsPath, program: &Program) -> std::process::Command {
        let mut command = std::process::Command::new(&program.argv[0]);
        command.args(&program.argv[1..]);
        let dir = match &program.cwd {
            Some(cwd) => std::path::Path::new(root.as_str()).join(cwd.as_str()),
            None => PathBuf::from(root.as_str()),
        };
        command.current_dir(dir);
        // Of the node's environment only `PATH`, `HOME` and what the
        // program names; the executor adds the job's secrets.
        command.env_clear();
        if let Some(node) = self.node.upgrade() {
            command.env("PATH", node.node_env().path_var());
            command.env("HOME", &node.cfg.home);
        }
        for name in &program.env_allowlist {
            if !name
                .as_str()
                .starts_with(fabric_core::managed::SECRET_ENV_PREFIX)
                && let Some(value) = std::env::var_os(name.as_str())
            {
                command.env(name.as_str(), value);
            }
        }
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        command
    }

    fn report(
        &self,
        to: Option<NodeId>,
        report: Report,
    ) -> BoxFuture<'_, Result<ReportAnswer, String>> {
        Box::pin(async move {
            let node = self.node()?;
            match to {
                None => Ok(node.accept_report(None, report).await),
                Some(peer) => {
                    let span = node.trace.on().then(|| {
                        crate::otel::hooks::launch_begin(
                            crate::otel::SpanOp::REPORT,
                            &report.token,
                            Some(peer),
                        )
                    });
                    let session = node.session(peer).await.map_err(|e| e.to_string());
                    let answer = match session {
                        Ok(session) => session
                            .report(report, LINK_DEADLINE)
                            .await
                            .map_err(|e| e.to_string()),
                        Err(e) => Err(e),
                    };
                    if let Some(mut span) = span {
                        match &answer {
                            Ok(ReportAnswer::Refused { reason }) => {
                                crate::otel::hooks::answer_end(&mut span, Some(reason));
                            }
                            Ok(
                                ReportAnswer::Recorded { .. }
                                | ReportAnswer::PortablePending
                                | ReportAnswer::PortableAccepted { .. },
                            ) => {
                                crate::otel::hooks::answer_end::<()>(&mut span, None);
                            }
                            Err(_) => span.failed(
                                crate::otel::SpanResult::Unknown,
                                crate::otel::Code::fixed("Unreachable"),
                            ),
                        }
                        node.trace.emit(span);
                    }
                    answer
                }
            }
        })
    }

    fn heartbeat(
        &self,
        to: Option<NodeId>,
        beat: Heartbeat,
    ) -> BoxFuture<'_, Result<HeartbeatAnswer, String>> {
        Box::pin(async move {
            let node = self.node()?;
            match to {
                None => Ok(node.accept_heartbeat(None, &beat).await),
                Some(peer) => {
                    let session = node.session(peer).await.map_err(|e| e.to_string())?;
                    session
                        .heartbeat(beat, LINK_DEADLINE)
                        .await
                        .map_err(|e| e.to_string())
                }
            }
        })
    }

    fn attempt_root(&self, attempt: AttemptId, root: Option<(&LaunchRequest, &AbsPath)>) {
        self.capturer.set(
            attempt,
            root.map(|(request, root)| crate::capturer::Attempt {
                job: request.token.job,
                root: root.clone(),
                harness: request.intent.harness.clone(),
                export: request.policy.export_allowlist.clone(),
                session: None,
            }),
        );
    }
}

/// Builds the adapter of a harness on this node.
type AdapterFor =
    dyn Fn(&HarnessKind) -> Result<Box<dyn fabric_harness::Harness>, String> + Send + Sync;

/// The adapters' suspend path, for the capturer: the capture `job
/// suspend` makes, and the confirmation of its departure record.
pub(crate) struct AdapterSuspend {
    adapter: Box<AdapterFor>,
}

impl AdapterSuspend {
    pub(crate) fn new(node: std::sync::Weak<crate::node::Node>) -> Self {
        Self::with(move |harness| {
            let node = node
                .upgrade()
                .ok_or_else(|| "the node is stopping".to_owned())?;
            let env = node
                .harness_env(&node.node_env())
                .map_err(|e| e.to_string())?;
            crate::harnesses::adapter(harness, &env, None).map_err(|e| e.to_string())
        })
    }

    /// The suspend path over the adapters `adapter` builds.
    pub(crate) fn with(
        adapter: impl Fn(&HarnessKind) -> Result<Box<dyn fabric_harness::Harness>, String>
        + Send
        + Sync
        + 'static,
    ) -> Self {
        AdapterSuspend {
            adapter: Box::new(adapter),
        }
    }
}

impl crate::capturer::Suspend for AdapterSuspend {
    fn suspend<'a>(
        &'a self,
        attempt: &'a crate::capturer::Attempt,
        session: &'a SessionId,
        out: &'a std::path::Path,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let adapter = (self.adapter)(&attempt.harness)?;
            adapter
                .capture(std::path::Path::new(attempt.root.as_str()), session, out)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string())
        })
    }

    fn confirm<'a>(
        &'a self,
        attempt: &'a crate::capturer::Attempt,
        dir: &'a std::path::Path,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            let manifest = fabric_harness::manifest::StateManifest::read(dir)
                .map_err(|e| format!("the cut's harness state cannot be read: {e}"))?;
            let adapter = (self.adapter)(&attempt.harness)?;
            match adapter.confirm_departure(&manifest).await {
                Ok(()) | Err(fabric_harness::HarnessError::DepartureNotPending { .. }) => Ok(()),
                Err(e) => Err(e.to_string()),
            }
        })
    }
}

/// The node's facts a cut records, measured when it is taken.
pub(crate) struct NodeFactsNow {
    node: std::sync::Weak<crate::node::Node>,
}

impl NodeFactsNow {
    pub(crate) fn new(node: std::sync::Weak<crate::node::Node>) -> Self {
        NodeFactsNow { node }
    }
}

impl crate::capturer::Facts for NodeFactsNow {
    fn measure(&self) -> BoxFuture<'_, Vec<(String, String)>> {
        Box::pin(async move {
            let Some(node) = self.node.upgrade() else {
                return Vec::new();
            };
            let facts = crate::facts::NodeFacts::measure(
                &node.cfg.home,
                &node.node_env(),
                crate::facts::Probes::NONE,
            )
            .await;
            let mut facts: Vec<(String, String)> = facts
                .iter()
                .map(|(name, value)| (name.to_owned(), value.to_owned()))
                .collect();
            facts.sort();
            facts
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::num::NonZeroU32;
    use std::os::unix::process::CommandExt;
    use std::sync::Mutex as StdMutex;

    use fabric_core::id::{JobId, SnapshotId};
    use fabric_core::managed::launch::ContinuationAsk;
    use fabric_core::managed::{
        AllowedFidelity, EventDigest, FenceVerdict, Generation, Intent, JobPolicy, RestartPolicy,
        SourceBinding, TaskId, WorkPackage, WorkRevision, WorkspaceRevision,
    };

    use super::*;
    use crate::executor::Capturer;
    use crate::secrets::LocalResolver;

    struct NoCapture;

    impl Capturer for NoCapture {
        fn checkpoint_harness(
            &self,
            attempt: AttemptId,
            _task: fabric_core::managed::TaskId,
            _run: crate::executor::HarnessRun,
        ) -> BoxFuture<'_, Result<SnapshotId, String>> {
            Box::pin(async move { Ok(SnapshotId::of(&attempt.to_bytes())) })
        }
        fn capture(&self, attempt: AttemptId) -> BoxFuture<'_, Result<SnapshotId, String>> {
            Box::pin(async move { Ok(SnapshotId::of(&[attempt.to_bytes(), [1; 16]].concat())) })
        }
        fn capture_finished(
            &self,
            attempt: AttemptId,
        ) -> BoxFuture<'_, Result<SnapshotId, String>> {
            Box::pin(async move { Ok(SnapshotId::of(&[attempt.to_bytes(), [2; 16]].concat())) })
        }
        fn confirm_departure(&self, _attempt: AttemptId) -> BoxFuture<'_, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
        fn facts(&self) -> Vec<(String, String)> {
            vec![("os".into(), "test".into())]
        }
    }

    /// A harness that is `sleep` in a group of its own.
    struct Sleeper(std::process::Child);

    impl HarnessProcess for Sleeper {
        fn pid(&self) -> u32 {
            self.0.id()
        }
        fn release(&mut self) -> Result<(), String> {
            Ok(())
        }
        fn wait(self: Box<Self>) -> BoxFuture<'static, HarnessExit> {
            let mut child = self.0;
            Box::pin(async move {
                let code =
                    tokio::task::spawn_blocking(move || child.wait().ok().and_then(|s| s.code()))
                        .await
                        .ok()
                        .flatten();
                HarnessExit {
                    code,
                    turn_ok: true,
                    limit: None,
                }
            })
        }
    }

    /// How the fake authority answers.
    #[derive(Default)]
    struct Script {
        omitted: Option<AttemptId>,
        /// The verdict every heartbeat gets.
        verdict: Option<FenceVerdict>,
        /// A verdict for a named attempt, before `verdict`.
        verdicts_by_attempt: Vec<(AttemptId, FenceVerdict)>,
        /// What every report is refused with.
        refuse: Option<ReportRefusal>,
        /// How many reports fail on the link before one goes through.
        link_failures: u32,
        /// Every report of an exit fails on the link.
        no_exits: bool,
        /// The preparation fails with this.
        prepare_fails: Option<String>,
        /// What the node offers a continuation.
        offered: Vec<Fidelity>,
        /// The harness exits on its own after this many seconds.
        harness_secs: u32,
    }

    #[derive(Default)]
    struct FakeHost {
        beats: StdMutex<Vec<(Option<NodeId>, Heartbeat)>>,
        stall_beat: AtomicBool,
        script: StdMutex<Script>,
        reports: StdMutex<Vec<Observation>>,
        /// What happened, in order: `report`, `link-fail`, `heartbeat`,
        /// `presentation` (a heartbeat that does not run its grants).
        log: StdMutex<Vec<&'static str>>,
        harness_pids: StdMutex<Vec<u32>>,
        /// Whether the last harness ran when each cut was reported.
        alive_at_cut: StdMutex<Vec<bool>>,
        dir: PathBuf,
    }

    impl Host for FakeHost {
        fn state_root(&self) -> Option<PathBuf> {
            Some(self.dir.parent()?.to_owned())
        }
        fn has_harness(&self, _harness: &HarnessKind) -> BoxFuture<'_, bool> {
            Box::pin(async { true })
        }
        fn prepare<'a>(
            &'a self,
            _from: Option<NodeId>,
            request: &'a LaunchRequest,
        ) -> BoxFuture<'a, Result<Prepared, String>> {
            Box::pin(async move {
                let script = self.script.lock().unwrap();
                if let Some(reason) = &script.prepare_fails {
                    return Err(reason.clone());
                }
                let root = self.dir.join(request.token.attempt.to_string());
                std::fs::create_dir_all(&root).unwrap();
                Ok(Prepared {
                    root: AbsPath::parse(root.to_str().unwrap()).unwrap(),
                    offered: script.offered.clone(),
                    session: None,
                })
            })
        }
        fn launch_harness(
            &self,
            _plan: HarnessPlan,
        ) -> BoxFuture<'_, Result<Box<dyn HarnessProcess>, String>> {
            let secs = self.script.lock().unwrap().harness_secs.max(1);
            Box::pin(async move {
                let mut command = std::process::Command::new("sh");
                command
                    .arg("-c")
                    .arg(format!("exec sleep {secs}"))
                    .process_group(0)
                    .stdin(std::process::Stdio::null());
                let child = command.spawn().map_err(|e| e.to_string())?;
                self.harness_pids.lock().unwrap().push(child.id());
                Ok(Box::new(Sleeper(child)) as Box<dyn HarnessProcess>)
            })
        }
        fn task_command(&self, root: &AbsPath, program: &Program) -> std::process::Command {
            let mut command = std::process::Command::new(&program.argv[0]);
            command
                .args(&program.argv[1..])
                .current_dir(root.as_str())
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            command
        }
        fn report(
            &self,
            _to: Option<NodeId>,
            report: Report,
        ) -> BoxFuture<'_, Result<ReportAnswer, String>> {
            Box::pin(async move {
                let mut script = self.script.lock().unwrap();
                if script.link_failures > 0 {
                    script.link_failures -= 1;
                    self.log.lock().unwrap().push("link-fail");
                    return Err("the link is down".into());
                }
                if script.no_exits && matches!(report.observation, Observation::Exited { .. }) {
                    return Err("the link is down".into());
                }
                self.log.lock().unwrap().push("report");
                if matches!(report.observation, Observation::Checkpointed { .. }) {
                    let harness = self.harness_pids.lock().unwrap().last().copied();
                    self.alive_at_cut
                        .lock()
                        .unwrap()
                        .push(harness.is_some_and(alive));
                }
                self.reports.lock().unwrap().push(report.observation);
                if let Some(reason) = script.refuse.clone() {
                    return Ok(ReportAnswer::Refused { reason });
                }
                Ok(ReportAnswer::Recorded {
                    revision: WorkRevision::new(2).unwrap(),
                })
            })
        }
        fn heartbeat(
            &self,
            to: Option<NodeId>,
            beat: Heartbeat,
        ) -> BoxFuture<'_, Result<HeartbeatAnswer, String>> {
            Box::pin(async move {
                self.beats.lock().unwrap().push((to, beat.clone()));
                if self.stall_beat.swap(false, Ordering::Relaxed) {
                    std::future::pending::<()>().await;
                }
                self.log.lock().unwrap().push(if beat.running {
                    "heartbeat"
                } else {
                    "presentation"
                });
                let script = self.script.lock().unwrap();
                let verdict = script.verdict.clone().unwrap_or(FenceVerdict::Live);
                Ok(HeartbeatAnswer {
                    decision: None,
                    verdicts: beat
                        .attempts
                        .iter()
                        .filter(|t| Some(t.attempt) != script.omitted)
                        .map(|t| {
                            let named = script
                                .verdicts_by_attempt
                                .iter()
                                .find(|(a, _)| *a == t.attempt)
                                .map(|(_, v)| v.clone());
                            (t.attempt, named.unwrap_or_else(|| verdict.clone()))
                        })
                        .collect(),
                })
            })
        }
        fn attempt_root(&self, _attempt: AttemptId, _root: Option<(&LaunchRequest, &AbsPath)>) {}
    }

    struct Bench {
        dir: tempfile::TempDir,
        runner: Arc<Runner>,
        host: Arc<FakeHost>,
    }

    fn bench(script: Script) -> Bench {
        let dir = tempfile::tempdir().unwrap();
        let resolver = LocalResolver::with_environment(dir.path(), Vec::new());
        let executor = Arc::new(Executor::new(
            dir.path().join("records"),
            resolver,
            Arc::new(NoCapture),
        ));
        let runner = Arc::new(
            Runner::new(executor, dir.path().join("taken"), managers(dir.path()))
                .with_heartbeat(Duration::from_millis(50)),
        );
        let host = Arc::new(FakeHost {
            script: StdMutex::new(script),
            dir: dir.path().join("roots"),
            ..FakeHost::default()
        });
        runner.bind(host.clone());
        Bench { dir, runner, host }
    }

    #[test]
    fn an_agent_hears_of_a_run_before_it_unless_that_one_handed_over() {
        let (given, later) = (SnapshotId::of(b"given"), SnapshotId::of(b"later"));
        let mut again = request(1);
        again.source = SourceBinding::Snapshot { snapshot: given };
        again.initial_checkpoint = Some(given);
        assert_eq!(earlier_run(&again), "", "nothing ran before");
        again.ran_before = true;
        assert!(earlier_run(&again).contains("as they were before that run"));
        again.initial_checkpoint = Some(later);
        assert!(earlier_run(&again).contains("from its last checkpoint"));
    }

    const JOB: JobId = JobId::from_bytes([1; 16]);
    const HERE: NodeId = NodeId::from_bytes([42; 32]);

    fn managers(dir: &std::path::Path) -> Managers {
        Managers::open(HERE, dir.join("managers")).unwrap()
    }

    fn token(n: u8) -> GrantToken {
        GrantToken {
            job: JOB,
            attempt: AttemptId::from_bytes([n; 16]),
            generation: Generation::FIRST,
        }
    }

    pub(crate) fn request(n: u8) -> LaunchRequest {
        let mut policy = JobPolicy::m2_defaults(RestartPolicy::ExplicitOnly);
        policy.drain_budget_ms = DrainBudget::MIN_MS;
        LaunchRequest {
            token: token(n),
            task: TaskId::from_bytes([9; 16]),
            intent: Intent {
                goal: "make it work".into(),
                harness: HarnessKind::Codex,
                acceptance: Vec::new(),
            },
            source: SourceBinding::Empty,
            policy,
            initial_checkpoint: None,
            snapshot_at: None,
            tasks: Vec::new(),
            continuation: None,
            package: None,
            managed_by: Succession::founded(HERE, [0; 16]),
            ran_before: false,
        }
    }

    #[test]
    fn seed_requires_the_authenticated_authority_and_first_base() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seed.toml");
        let authority = NodeId::from_bytes([1; 32]);
        let seed = NodeId::from_bytes([2; 32]);
        let base = SnapshotId::of(b"approved");
        let private = SnapshotId::of(b"private");
        std::fs::write(
            &path,
            format!("authority='{authority}'\nseed='{seed}'\nsnapshots=['{base}']"),
        )
        .unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let route = crate::seed::Route::load(&path).unwrap().unwrap();
        let mut req = request(1);
        req.source = SourceBinding::Snapshot { snapshot: base };
        req.initial_checkpoint = Some(base);
        req.snapshot_at = Some(authority);
        assert!(route.permits(Some(authority), authority, base, &req));
        assert!(!route.permits(None, authority, base, &req));
        assert!(!route.permits(Some(seed), authority, base, &req));
        assert!(!route.permits(Some(authority), seed, base, &req));
        req.source = SourceBinding::Snapshot { snapshot: private };
        assert!(!route.permits(Some(authority), authority, base, &req));
        assert!(!route.permits(Some(authority), authority, private, &req));
        req.source = SourceBinding::Snapshot { snapshot: base };
        req.token.generation = Generation::FIRST.next().unwrap();
        assert!(!route.permits(Some(authority), authority, base, &req));
    }

    fn test_task(n: u8, argv: &[&str]) -> TaskLaunch {
        TaskLaunch {
            task: TaskId::from_bytes([n; 16]),
            class: TaskClass::Test,
            program: Program {
                argv: argv.iter().map(|a| (*a).to_owned()).collect(),
                cwd: None,
                env_allowlist: Vec::new(),
            },
        }
    }

    fn package() -> WorkPackage {
        WorkPackage {
            version: fabric_core::managed::PACKAGE_VERSION,
            job: JOB,
            revision: WorkRevision::new(3).unwrap(),
            intent: Intent {
                goal: "make it work".into(),
                harness: HarnessKind::Codex,
                acceptance: Vec::new(),
            },
            decisions: Vec::new(),
            tasks: Vec::new(),
            workspace: WorkspaceRevision {
                bundle_head: SnapshotId::of(b"head"),
                ledger_head: EventDigest::from_bytes([2; 32]),
            },
            evidence: Vec::new(),
            questions: Vec::new(),
            artifacts: Vec::new(),
            next_actions: Vec::new(),
        }
    }

    fn alive(pid: u32) -> bool {
        NonZeroU32::new(pid).is_some_and(|pid| {
            std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", &pid.to_string()])
                .output()
                .is_ok_and(|o| {
                    let s = String::from_utf8_lossy(&o.stdout);
                    !s.trim().is_empty() && !s.trim_start().starts_with('Z')
                })
        })
    }

    /// The observations' names, in the order the authority got them.
    fn names(host: &FakeHost) -> Vec<&'static str> {
        host.reports
            .lock()
            .unwrap()
            .iter()
            .map(|o| match o {
                Observation::Started { .. } => "started",
                Observation::Checkpointed { .. } => "checkpointed",
                Observation::Receipts { .. } => "receipts",
                Observation::HandoffBlocked { .. } => "handoff_blocked",
                Observation::Continued { .. } => "continued",
                Observation::Exited { .. } => "exited",
                _ => "other",
            })
            .collect()
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while !done() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn ended(b: &Bench, n: u8) {
        let runner = Arc::clone(&b.runner);
        let attempt = token(n).attempt;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while runner.attempts.lock().await.contains_key(&attempt) {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the attempt did not end"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    fn exited(host: &FakeHost) -> Option<ExitOutcome> {
        host.reports.lock().unwrap().iter().find_map(|o| match o {
            Observation::Exited { outcome, .. } => Some(*outcome),
            _ => None,
        })
    }

    #[tokio::test]
    async fn a_runner_rechecks_the_platform_before_taking_a_grant() {
        let b = bench(Script::default());
        let mut launch = request(1);
        launch.policy.placement.platform = Some(fabric_core::snapshot::Platform {
            os: std::env::consts::OS.into(),
            arch: "other_arch".into(),
        });
        assert_eq!(
            b.runner.launch(None, launch).await,
            refused(LaunchRefusal::Inconsistent {
                reason: "runner platform changed since placement".into(),
            })
        );
        assert_eq!(b.runner.counters().launches, 0);
        assert!(!b.runner.taken_path(token(1).attempt).exists());
        assert!(b.host.harness_pids.lock().unwrap().is_empty());
    }

    include!("runner/adaptive/launch_tests.rs");

    fn limited_bench(cpu: u32, memory: u32, slots: u16) -> Bench {
        limited_bench_with_disk(cpu, memory, slots, 17_179_869_184)
    }

    fn limited_bench_with_disk(cpu: u32, memory: u32, slots: u16, disk: u64) -> Bench {
        let mut b = bench(Script::default());
        let node = NodeId::from_bytes([3; 32]);
        let path = b.dir.path().join("authority.toml");
        std::fs::write(
            &path,
            format!(
                "[runner_slots]\n{node}={slots}\n[runner_resources.{node}]\n\
             cpu_millis={cpu}\nmemory_mib={memory}\ndisk_bytes={disk}\n\
             [workload_resources.default]\ncpu_millis=1000\nmemory_mib=512\n"
            ),
        )
        .unwrap();
        let limits = crate::authority_config::load(&path)
            .unwrap()
            .runner_limits
            .unwrap();
        Arc::get_mut(&mut b.runner).unwrap().limits = Some((node, limits));
        b
    }

    #[tokio::test]
    async fn adaptive_disk_is_checked_before_the_first_record_even_with_a_cold_or_optimistic_sample()
     {
        let mut b = limited_bench_with_disk(2000, 2048, 2, i64::MAX.unsigned_abs());
        let (monitor, cpu) = adaptive::Monitor::controlled();
        Arc::get_mut(&mut b.runner).unwrap().adaptive = Some(monitor);
        let mut launch = request(1);
        launch.policy.placement.disk_bytes = i64::MAX.unsigned_abs();
        for warm in [false, true] {
            if warm {
                cpu(10);
            }
            assert_eq!(
                b.runner.launch(None, launch.clone()).await,
                refused(LaunchRefusal::AtCapacity)
            );
            assert!(!b.runner.taken.exists());
            assert_eq!(b.runner.counters().launches, 0);
        }
        launch.policy.placement.disk_bytes = 1;
        assert_eq!(
            b.runner.launch(None, launch.clone()).await,
            LaunchAnswer::Accepted
        );
        until("started", || names(&b.host).contains(&"started")).await;
        b.runner
            .instruct(
                None,
                launch.token,
                Instruction::Stop {
                    reason: "done".into(),
                },
            )
            .await;
        ended(&b, 1).await;
    }

    #[tokio::test]
    async fn adaptive_pressure_defers_without_a_marker_and_recovers_under_hard_caps() {
        let mut b = limited_bench(2000, 2048, 3);
        let (monitor, cpu) = adaptive::Monitor::controlled();
        Arc::get_mut(&mut b.runner).unwrap().adaptive = Some(monitor);
        let distinct = |n| {
            let mut r = request(n);
            r.token.job = JobId::from_bytes([n; 16]);
            r.policy.placement.disk_bytes = 1;
            r
        };
        let first = distinct(1);
        let second = distinct(2);
        let third = distinct(3);
        assert_eq!(
            b.runner.launch(None, first.clone()).await,
            LaunchAnswer::Accepted
        );
        cpu(90);
        assert_eq!(
            b.runner.launch(None, second.clone()).await,
            refused(LaunchRefusal::AtCapacity)
        );
        assert!(!b.runner.taken_path(second.token.attempt).exists());
        assert_eq!(
            b.runner.launch(None, first.clone()).await,
            refused(LaunchRefusal::AlreadyLaunched)
        );
        cpu(20);
        assert_eq!(
            b.runner.launch(None, second.clone()).await,
            LaunchAnswer::Accepted
        );
        // Three slots, but only two CPU reservations.
        assert_eq!(
            b.runner.launch(None, third).await,
            refused(LaunchRefusal::AtCapacity)
        );
        assert!(!b.runner.taken_path(token(3).attempt).exists());
        cpu(95);
        until("both still active", || {
            names(&b.host).iter().filter(|n| **n == "started").count() == 2
        })
        .await;
        for (n, grant) in [(1, first), (2, second)] {
            b.runner
                .instruct(
                    None,
                    grant.token,
                    Instruction::Stop {
                        reason: "done".into(),
                    },
                )
                .await;
            ended(&b, n).await;
        }
    }

    fn grant(n: u8) -> LaunchRequest {
        let mut request = request(n);
        request.token.job = JobId::from_bytes([n; 16]);
        request
    }

    fn stop() -> Instruction {
        Instruction::Stop {
            reason: "done".into(),
        }
    }

    async fn ctl(b: &Bench, n: u8) -> Arc<Ctl> {
        Arc::clone(&b.runner.attempts.lock().await[&token(n).attempt])
    }

    #[tokio::test]
    async fn an_attempt_that_is_over_takes_no_place_but_a_dead_link_does_not_pile_them_up() {
        let b = limited_bench(1000, 1024, 1);
        b.host.script.lock().unwrap().no_exits = true;
        let at_capacity = refused(LaunchRefusal::AtCapacity);
        for n in [1, 2] {
            assert_eq!(
                b.runner.launch(None, grant(n)).await,
                LaunchAnswer::Accepted
            );
            until("started", || {
                names(&b.host).iter().filter(|r| **r == "started").count() == usize::from(n)
            })
            .await;
            assert_eq!(
                b.runner.launch(None, grant(9)).await,
                at_capacity,
                "attempt {n} still runs"
            );
            b.runner.instruct(None, grant(n).token, stop()).await;
            let ctl = ctl(&b, n).await;
            until("over", || ctl.over.load(Ordering::Acquire)).await;
            let harness = *b.host.harness_pids.lock().unwrap().last().unwrap();
            assert!(!alive(harness));
        }
        // Two exits wait for the link: one is left out, one still counts.
        assert_eq!(b.runner.launch(None, grant(3)).await, at_capacity);
        assert!(!b.runner.taken_path(token(3).attempt).exists());
        b.host.script.lock().unwrap().no_exits = false;
        for n in [1, 2] {
            ended(&b, n).await;
        }
    }

    #[tokio::test]
    async fn an_attempt_whose_group_is_not_proven_gone_keeps_its_place() {
        let b = limited_bench(1000, 1024, 1);
        assert_eq!(
            b.runner.launch(None, grant(1)).await,
            LaunchAnswer::Accepted
        );
        until("started", || names(&b.host).contains(&"started")).await;
        let ctl = ctl(&b, 1).await;
        b.runner.leave_place(&ctl).await;
        assert!(!ctl.over.load(Ordering::Acquire));
        b.runner.instruct(None, grant(1).token, stop()).await;
        ended(&b, 1).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn exits_and_launches_in_a_tight_loop_never_run_more_than_the_slots() {
        const SLOTS: usize = 2;
        let b = limited_bench(2000, 1024, 2);
        let (host, done) = (Arc::clone(&b.host), Arc::new(AtomicBool::new(false)));
        let watching = Arc::clone(&done);
        let most = std::thread::spawn(move || {
            let mut most = 0;
            while !watching.load(Ordering::Acquire) {
                let pids = host.harness_pids.lock().unwrap().clone();
                most = most.max(pids.into_iter().filter(|pid| alive(*pid)).count());
            }
            most
        });
        for n in 1..=24 {
            // As the dispatcher does, but without its pause.
            let deadline = Instant::now() + Duration::from_secs(15);
            while b.runner.launch(None, grant(n)).await != LaunchAnswer::Accepted {
                assert!(Instant::now() < deadline, "no place for {n}");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            if usize::from(n) >= SLOTS {
                let old = n + 1 - u8::try_from(SLOTS).unwrap();
                until("it started", || {
                    names(&b.host).iter().filter(|r| **r == "started").count() >= usize::from(n)
                })
                .await;
                assert_eq!(
                    b.runner.launch(None, grant(n + 1)).await,
                    refused(LaunchRefusal::AtCapacity),
                    "every slot runs an agent"
                );
                b.runner.instruct(None, grant(old).token, stop()).await;
            }
        }
        b.runner.instruct(None, grant(24).token, stop()).await;
        for n in 1..=24 {
            ended(&b, n).await;
        }
        done.store(true, Ordering::Release);
        assert_eq!(most.join().unwrap(), SLOTS);
    }

    #[tokio::test]
    async fn concurrent_grants_share_local_capacity_and_retry_without_duplicate_launches() {
        for (cpu, memory, slots) in [(1000, 1024, 2), (2000, 512, 2), (2000, 1024, 1)] {
            let b = limited_bench(cpu, memory, slots);
            let a = request(1);
            let mut c = request(2);
            c.token.job = JobId::from_bytes([2; 16]);
            let (left, right) = tokio::join!(
                b.runner.launch(None, a.clone()),
                b.runner.launch(None, c.clone()),
            );
            let (winner, pending, first, second, refusal) = if left == LaunchAnswer::Accepted {
                (a, c, 1, 2, right)
            } else {
                assert_eq!(right, LaunchAnswer::Accepted);
                (c, a, 2, 1, left)
            };
            assert_eq!(refusal, refused(LaunchRefusal::AtCapacity));
            assert!(!b.runner.taken_path(pending.token.attempt).exists());
            // A lost acceptance retried under pressure must still be idempotent.
            assert_eq!(
                b.runner.launch(None, winner.clone()).await,
                refused(LaunchRefusal::AlreadyLaunched)
            );
            assert_eq!(b.runner.counters().launches, 1);
            until("started", || names(&b.host).contains(&"started")).await;
            let stop = Instruction::Stop {
                reason: "done".into(),
            };
            b.runner.instruct(None, winner.token, stop.clone()).await;
            ended(&b, first).await;
            assert_eq!(
                b.runner.launch(None, pending.clone()).await,
                LaunchAnswer::Accepted
            );
            until("started twice", || {
                names(&b.host)
                    .iter()
                    .filter(|name| **name == "started")
                    .count()
                    == 2
            })
            .await;
            b.runner.instruct(None, pending.token, stop).await;
            ended(&b, second).await;
            assert_eq!(b.runner.counters().launches, 2);
        }
    }

    #[tokio::test]
    async fn an_oversized_grant_is_permanently_refused_before_taking_it() {
        let b = limited_bench(999, 1024, 1);
        assert!(matches!(
            b.runner.launch(None, request(1)).await,
            LaunchAnswer::Refused {
                reason: LaunchRefusal::Inconsistent { .. }
            }
        ));
        assert!(!b.runner.taken_path(token(1).attempt).exists());
    }

    #[tokio::test]
    async fn a_launch_is_idempotent_by_attempt() {
        let b = bench(Script::default());
        assert_eq!(
            b.runner.launch(None, request(1)).await,
            LaunchAnswer::Accepted
        );
        assert_eq!(
            b.runner.launch(None, request(1)).await,
            refused(LaunchRefusal::AlreadyLaunched)
        );
        until("started", || names(&b.host).contains(&"started")).await;
        // A runner made again over the same records, as after a restart,
        // still knows the attempt was taken.
        let again = Arc::new(Runner::new(
            Arc::clone(b.runner.executor()),
            b.dir.path().join("taken"),
            managers(b.dir.path()),
        ));
        again.bind(b.host.clone());
        assert_eq!(
            again.launch(None, request(1)).await,
            refused(LaunchRefusal::AlreadyLaunched)
        );
        assert_eq!(b.runner.counters().launches, 1);
        assert_eq!(
            b.host.harness_pids.lock().unwrap().len(),
            1,
            "one harness started"
        );
        b.runner
            .instruct(
                None,
                token(1),
                Instruction::Stop {
                    reason: "done".into(),
                },
            )
            .await;
        ended(&b, 1).await;
    }

    #[tokio::test]
    async fn a_launch_of_a_superseded_generation_is_refused() {
        let b = bench(Script::default());
        let newer = Generation::FIRST.next().unwrap();
        b.runner.executor().supersede(JOB, newer).await;
        assert_eq!(
            b.runner.launch(None, request(1)).await,
            refused(LaunchRefusal::Superseded { current: newer })
        );
        assert!(b.host.harness_pids.lock().unwrap().is_empty());
        assert_eq!(b.runner.counters().launches, 0);
    }

    #[tokio::test]
    async fn heartbeat_batches_split_at_the_wire_limit_and_by_authority() {
        let b = bench(Script {
            verdict: Some(FenceVerdict::UnknownAttempt),
            ..Script::default()
        });
        let peer = NodeId::from_bytes([7; 32]);
        let subscribe = |to, n| {
            b.runner
                .monitor_grant(to, token(n), watch::channel(None).0, Arc::default())
        };
        let _active: Vec<_> = (1..=67)
            .map(|n| subscribe((n > 65).then_some(peer), n))
            .collect();
        drop(subscribe(None, 68));
        until("all 67 answers", || b.runner.counters().heartbeats == 67).await;
        let calls = b.host.beats.lock().unwrap();
        assert_eq!(calls.len(), 3);
        for (to, beat) in calls.iter() {
            assert!(beat.running);
            assert!(beat.attempts.len() <= fabric_core::managed::launch::MAX_HEARTBEAT_ATTEMPTS);
            assert!(!beat.attempts.contains(&token(68)));
            if *to == Some(peer) {
                assert_eq!(beat.attempts, vec![token(66), token(67)]);
            } else {
                assert_eq!(*to, None);
                assert!(beat.attempts.iter().all(|t| t.attempt <= token(65).attempt));
            }
        }
        assert_eq!(calls.iter().filter(|(to, _)| *to == Some(peer)).count(), 1);
    }

    #[tokio::test]
    async fn heartbeat_isolates_activity_without_splitting_ordinary_grants() {
        let b = bench(Script {
            verdict: Some(FenceVerdict::UnknownAttempt),
            ..Script::default()
        });
        let state = fabric_core::managed::launch::AgentState::ExecutingTool;
        b.runner
            .first_activity
            .phase(token(2), Instant::now(), state);
        let _active: Vec<_> = (1..=3)
            .map(|n| {
                b.runner
                    .monitor_grant(None, token(n), watch::channel(None).0, Arc::default())
            })
            .collect();
        until("three answers", || b.runner.counters().heartbeats == 3).await;
        let calls = b.host.beats.lock().unwrap();
        assert_eq!(calls.len(), 2);
        for (_, beat) in calls.iter() {
            if let Some(activity) = &beat.activity {
                assert_eq!(beat.attempts, [token(2)]);
                assert_eq!(activity.state, state);
            } else {
                assert_eq!(beat.attempts, [token(1), token(3)]);
            }
        }
    }

    #[tokio::test]
    async fn heartbeat_missing_verdict_does_not_shift_a_stop_onto_the_wrong_grant() {
        let b = bench(Script {
            omitted: Some(token(1).attempt),
            verdicts_by_attempt: vec![(token(2).attempt, FenceVerdict::Superseded { by: None })],
            ..Script::default()
        });
        let (tx1, first) = watch::channel(None);
        let (tx2, second) = watch::channel(None);
        let retry = Arc::new(Notify::new());
        let _first = b
            .runner
            .monitor_grant(None, token(1), tx1, Arc::clone(&retry));
        let _second = b.runner.monitor_grant(None, token(2), tx2, Arc::default());
        tokio::time::timeout(Duration::from_secs(3), retry.notified())
            .await
            .unwrap();
        assert_eq!(*first.borrow(), None);
        assert_eq!(*second.borrow(), Some("superseded"));
        assert_eq!(
            b.host.beats.lock().unwrap()[0].1.attempts,
            vec![token(1), token(2)]
        );
    }

    #[tokio::test]
    async fn heartbeat_timeout_releases_the_grant_without_retrying_a_report() {
        let b = bench(Script {
            verdict: Some(FenceVerdict::UnknownAttempt),
            ..Script::default()
        });
        b.host.stall_beat.store(true, Ordering::Relaxed);
        let retry = Arc::new(Notify::new());
        let (tx, mut stale) = watch::channel(None);
        let _grant = b
            .runner
            .monitor_grant(None, token(1), tx, Arc::clone(&retry));
        let deadline = tokio::time::Instant::now() + Duration::from_millis(150);
        assert!(b.runner.beat_due(None, deadline));
        tokio::select! {
            () = retry.notified() => panic!("a timeout must not wake a waiting report"),
            result = tokio::time::timeout(Duration::from_secs(3), stale.changed()) => result.unwrap().unwrap(),
        }
        assert!(tokio::time::Instant::now() >= deadline);
        assert_eq!(b.host.beats.lock().unwrap().len(), 2);
        assert_eq!(b.runner.counters().heartbeats, 1);
    }

    /// Opens a question of grant 1, on a runner whose regular beats never
    /// come due, so each beat is one of the question.
    fn asking(b: &mut Bench) -> (Arc<heartbeat::Grant>, tokio::task::JoinHandle<bool>) {
        Arc::get_mut(&mut b.runner).unwrap().heartbeat = Duration::from_hours(1);
        let (tx, _) = watch::channel(None);
        let grant = b.runner.monitor_grant(None, token(1), tx, Arc::default());
        let runner = Arc::downgrade(&b.runner);
        let asked = tokio::spawn(async move {
            heartbeat::ask_owner(&runner, token(1), Instant::now(), "read").await
        });
        (grant, asked)
    }

    #[tokio::test]
    async fn an_open_question_beats_at_once_and_again_until_its_answer() {
        let mut b = bench(Script::default());
        let (_grant, asked) = asking(&mut b);
        let _other = b
            .runner
            .monitor_grant(None, token(2), watch::channel(None).0, Arc::default());
        let beats = || b.host.beats.lock().unwrap().len();
        // The timers fire in order, also on a machine that stalls.
        tokio::time::sleep(awareness::ASK_AGAIN / 2).await;
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(beats() > 0, "the owner sees the question at once");
        until("the next beats", || beats() > 2).await;
        let mut request = String::new();
        for (_, beat) in b.host.beats.lock().unwrap().iter() {
            assert_eq!(beat.attempts, [token(1)]);
            let permission = beat.activity.as_ref().unwrap().permission.as_ref();
            request.clone_from(&permission.unwrap().request);
        }
        let decision = fabric_core::managed::launch::AgentDecision {
            request,
            allow: true,
        };
        b.runner.first_activity.answer(token(1), &decision);
        assert!(asked.await.unwrap());
        let last = beats();
        tokio::time::sleep(3 * awareness::ASK_AGAIN).await;
        assert_eq!(beats(), last, "an answered question beats no more");
    }

    #[tokio::test]
    async fn a_question_has_one_beat_on_its_way_and_waits_for_a_live_authority() {
        for stalled in [true, false] {
            let mut b = bench(Script {
                omitted: (!stalled).then_some(token(1).attempt),
                ..Script::default()
            });
            b.host.stall_beat.store(stalled, Ordering::Relaxed);
            let (_grant, _asked) = asking(&mut b);
            let beats = || b.host.beats.lock().unwrap().len();
            tokio::time::sleep(4 * awareness::ASK_AGAIN).await;
            assert_eq!(beats(), 1, "stalled: {stalled}");
            if !stalled {
                // The next regular beat finds the authority back.
                b.host.script.lock().unwrap().omitted = None;
                let deadline = tokio::time::Instant::now() + LINK_DEADLINE;
                assert!(b.runner.beat_due(None, deadline));
                until("the beats of the question", || beats() > 3).await;
            }
        }
    }

    /// Every fence verdict that ends the grant stops the attempt: the
    /// runner obeys the one verdict type the authority answers with.
    #[tokio::test]
    async fn every_heartbeat_verdict_that_ends_the_grant_stops_the_attempt() {
        for verdict in [
            FenceVerdict::Stale {
                current: Generation::FIRST.next().unwrap(),
            },
            FenceVerdict::Superseded { by: None },
            FenceVerdict::Superseded {
                by: Generation::FIRST.next(),
            },
            FenceVerdict::NotWritable {
                status: fabric_core::managed::AttemptStatus::Lost,
            },
            FenceVerdict::WrongNode {
                granted: NodeId::from_bytes([1; 32]),
                from: NodeId::from_bytes([2; 32]),
            },
            FenceVerdict::UnknownAttempt,
            FenceVerdict::UnknownJob,
        ] {
            let b = bench(Script {
                harness_secs: 30,
                ..Script::default()
            });
            let mut req = request(1);
            req.tasks.push(test_task(2, &["sleep", "30"]));
            assert_eq!(b.runner.launch(None, req).await, LaunchAnswer::Accepted);
            until("started", || names(&b.host).contains(&"started")).await;
            let harness = b.host.harness_pids.lock().unwrap()[0];
            assert!(alive(harness));
            b.host.script.lock().unwrap().verdict = Some(verdict);
            ended(&b, 1).await;
            assert!(!alive(harness), "the harness's group was stopped");
            assert_eq!(names(&b.host), vec!["started"], "nothing more is reported");
            assert_eq!(b.runner.counters().stale_obeyed, 1);
        }
    }

    #[tokio::test]
    async fn a_checkpoint_instruction_cuts_then_resumes_or_ends() {
        let b = bench(Script {
            harness_secs: 30,
            ..Script::default()
        });
        assert_eq!(
            b.runner.launch(None, request(1)).await,
            LaunchAnswer::Accepted
        );
        until("started", || names(&b.host).contains(&"started")).await;
        let harness = b.host.harness_pids.lock().unwrap()[0];
        assert_eq!(
            b.runner
                .instruct(
                    None,
                    token(1),
                    Instruction::Checkpoint {
                        then: AfterCut::Resume
                    }
                )
                .await,
            InstructAnswer::Accepted
        );
        until("the cut", || names(&b.host).contains(&"checkpointed")).await;
        let cut = b.host.reports.lock().unwrap().iter().find_map(|o| match o {
            Observation::Checkpointed { cut, .. } => Some(cut.clone()),
            _ => None,
        });
        let cut = cut.unwrap();
        assert_eq!(
            cut.receipts.len(),
            1,
            "the cut carries the harness's receipt"
        );
        assert!(matches!(
            cut.receipts[0].status,
            ReceiptStatus::Checkpointed { .. }
        ));
        assert!(alive(harness), "a resume leaves the harness running");
        // Resumed: a spawn is taken again.
        until("resumed", || {
            !b.runner.attempts.try_lock().is_ok_and(|a| {
                a.get(&token(1).attempt)
                    .is_some_and(|c| c.busy.load(Ordering::Acquire))
            })
        })
        .await;
        assert_eq!(
            b.runner
                .instruct(None, token(1), Instruction::Spawn(test_task(3, &["true"])))
                .await,
            InstructAnswer::Accepted
        );
        assert_eq!(
            b.runner
                .instruct(
                    None,
                    token(1),
                    Instruction::Checkpoint {
                        then: AfterCut::End
                    }
                )
                .await,
            InstructAnswer::Accepted
        );
        ended(&b, 1).await;
        assert_eq!(
            names(&b.host),
            vec!["started", "checkpointed", "checkpointed"]
        );
        assert!(!alive(harness), "an end stops what still runs");
        assert_eq!(
            *b.host.alive_at_cut.lock().unwrap(),
            vec![true, false],
            "an end's cut is reported only once the harness is stopped"
        );
    }

    /// The result of a finished harness is the capture that leaves folders
    /// out; the cut of a checkpoint that resumes, of one that ends the
    /// attempt and of a portable switch is the capture that holds them all.
    #[tokio::test]
    async fn only_the_result_of_a_finished_harness_is_the_finished_capture() {
        let of = |kind: u8| SnapshotId::of(&[token(1).attempt.to_bytes(), [kind; 16]].concat());
        let b = bench(Script::default());
        let mut req = request(1);
        req.intent
            .acceptance
            .push(crate::launch::OUTPUT_CRITERION.to_owned());
        assert_eq!(b.runner.launch(None, req).await, LaunchAnswer::Accepted);
        ended(&b, 1).await;
        let result = b.host.reports.lock().unwrap().iter().find_map(|o| match o {
            Observation::Captured { snapshot, .. } => Some(*snapshot),
            _ => None,
        });
        assert_eq!(result, Some(of(2)));

        let operation = fabric_core::managed::OperationId::from_bytes([4; 16]);
        for then in [
            AfterCut::Resume,
            AfterCut::End,
            AfterCut::PreparePortable { operation },
        ] {
            let b = bench(Script {
                harness_secs: 30,
                ..Script::default()
            });
            assert_eq!(
                b.runner.launch(None, request(1)).await,
                LaunchAnswer::Accepted
            );
            until("started", || names(&b.host).contains(&"started")).await;
            assert_eq!(
                b.runner
                    .instruct(None, token(1), Instruction::Checkpoint { then })
                    .await,
                InstructAnswer::Accepted
            );
            let cut = || {
                b.host.reports.lock().unwrap().iter().find_map(|o| match o {
                    Observation::Checkpointed { cut, .. }
                    | Observation::PortableCutPrepared { cut, .. } => Some(cut.snapshot),
                    _ => None,
                })
            };
            until("the cut", || cut().is_some()).await;
            assert_eq!(cut(), Some(of(1)), "{then:?}");
            let _ = b
                .runner
                .executor
                .stop(
                    token(1).attempt,
                    DrainBudget::new(DrainBudget::MIN_MS).unwrap(),
                )
                .await;
        }
    }

    /// A task of the launch whose program does not start is reported
    /// `Blocked` with why, so it is never left open with no record.
    #[tokio::test]
    async fn a_launch_task_that_does_not_start_is_reported_blocked() {
        let b = bench(Script {
            harness_secs: 30,
            ..Script::default()
        });
        let mut req = request(1);
        req.tasks
            .push(test_task(2, &["/nonexistent/fabric-no-such-program"]));
        assert_eq!(b.runner.launch(None, req).await, LaunchAnswer::Accepted);
        until("the receipt", || names(&b.host).contains(&"receipts")).await;
        let receipts = b.host.reports.lock().unwrap().iter().find_map(|o| match o {
            Observation::Receipts { receipts, .. } => Some(receipts.clone()),
            _ => None,
        });
        let receipts = receipts.unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].task, TaskId::from_bytes([2; 16]));
        assert_eq!(receipts[0].class, TaskClass::Test);
        assert!(matches!(receipts[0].status, ReceiptStatus::Blocked { .. }));
        b.runner
            .instruct(
                None,
                token(1),
                Instruction::Stop {
                    reason: "done".into(),
                },
            )
            .await;
        ended(&b, 1).await;
    }

    #[tokio::test]
    async fn a_stop_instruction_reports_every_task_interrupted_then_cancelled() {
        let b = bench(Script {
            harness_secs: 30,
            ..Script::default()
        });
        let mut req = request(1);
        req.tasks.push(test_task(2, &["sleep", "30"]));
        assert_eq!(b.runner.launch(None, req).await, LaunchAnswer::Accepted);
        until("started", || names(&b.host).contains(&"started")).await;
        until("the test runs", || {
            b.runner
                .executor()
                .pids(token(1).attempt)
                .now_or_never_len()
                == 2
        })
        .await;
        assert_eq!(
            b.runner
                .instruct(
                    None,
                    token(1),
                    Instruction::Stop {
                        reason: "cancelled".into()
                    }
                )
                .await,
            InstructAnswer::Accepted
        );
        ended(&b, 1).await;
        assert_eq!(names(&b.host), vec!["started", "receipts", "exited"]);
        let receipts = b.host.reports.lock().unwrap().iter().find_map(|o| match o {
            Observation::Receipts { receipts, .. } => Some(receipts.clone()),
            _ => None,
        });
        let receipts = receipts.unwrap();
        assert_eq!(receipts.len(), 2);
        assert!(
            receipts
                .iter()
                .all(|r| r.status == ReceiptStatus::Interrupted && r.interrupted),
            "{receipts:?}"
        );
        assert_eq!(exited(&b.host), Some(ExitOutcome::Cancelled));
        assert_eq!(
            b.runner
                .instruct(
                    None,
                    token(1),
                    Instruction::Stop {
                        reason: "again".into()
                    }
                )
                .await,
            instruct_refused(InstructRefusal::NotRunning)
        );
    }

    /// After a restart, every grant taken and not seen end is presented to
    /// its authority and never resumed: a superseded one is marked ended by
    /// the verdict, a live one abandoned, and neither starts a harness or
    /// sends a report; a marker that ended is not presented again, and the
    /// grant is not taken a second time.
    #[tokio::test]
    async fn a_restarted_runner_presents_its_taken_grants_and_resumes_none() {
        let b = bench(Script::default());
        let superseded = token(1);
        let live = token(2);
        let finished = token(3);
        std::fs::create_dir_all(b.dir.path().join("taken")).unwrap();
        for (t, ended) in [
            (superseded, None),
            (live, None),
            (finished, Some(TakenEnd::Finished)),
        ] {
            local::write(
                &b.dir
                    .path()
                    .join("taken")
                    .join(format!("{}.json", t.attempt)),
                &Taken {
                    token: t,
                    from: None,
                    list: None,
                    ended,
                },
            )
            .unwrap();
        }
        // The authority answers the first superseded and the second live.
        b.host.script.lock().unwrap().verdicts_by_attempt = vec![
            (superseded.attempt, FenceVerdict::Superseded { by: None }),
            (live.attempt, FenceVerdict::Live),
        ];
        let written = b.runner.present_taken().await;
        let ends: Vec<_> = written.iter().map(|t| (t.token, t.ended.clone())).collect();
        assert_eq!(
            ends,
            vec![
                (
                    superseded,
                    Some(TakenEnd::GrantEnded {
                        verdict: "superseded".into()
                    })
                ),
                (
                    live,
                    Some(TakenEnd::Abandoned {
                        verdict: "live".into()
                    })
                ),
            ]
        );
        assert_eq!(b.runner.counters().presented, 2);
        assert!(
            b.host.harness_pids.lock().unwrap().is_empty(),
            "nothing resumed"
        );
        // Presented as not running, so the authority never takes it as
        // presence (review finding on PR #39).
        let log = b.host.log.lock().unwrap().clone();
        assert!(log.contains(&"presentation"), "{log:?}");
        assert!(!log.contains(&"heartbeat"), "{log:?}");
        assert!(!names(&b.host).contains(&"report"), "nothing reported");
        // The markers say so on disk, and a second start presents nothing.
        let marker: Taken = local::read(
            &b.dir
                .path()
                .join("taken")
                .join(format!("{}.json", superseded.attempt)),
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            marker.ended,
            Some(TakenEnd::GrantEnded {
                verdict: "superseded".into()
            })
        );
        assert!(b.runner.present_taken().await.is_empty());
        // The grant is not taken again.
        assert_eq!(
            b.runner.launch(None, request(1)).await,
            refused(LaunchRefusal::AlreadyLaunched)
        );
    }

    /// Once a node hears that another machine took over a list of jobs, the
    /// machine before it launches nothing here and what it launched stops,
    /// without a word to it. Only the machine that took over may launch.
    #[tokio::test]
    async fn a_replaced_manager_launches_nothing_and_what_it_launched_stops() {
        use fabric_net::identity::NodeIdentity;

        use crate::managers::tests::{handed, identity};

        let b = bench(Script {
            harness_secs: 30,
            ..Script::default()
        });
        let (laptop, desk) = (identity(b.dir.path(), "a"), identity(b.dir.path(), "b"));
        let first = Succession::founded(laptop.node_id(), [1; 16]);
        let now = handed(&first, &laptop, desk.node_id());
        let from = |list: &Succession, n| LaunchRequest {
            managed_by: list.clone(),
            ..request(n)
        };
        let launch = |by: &NodeIdentity, request| b.runner.launch(Some(by.node_id()), request);

        assert_eq!(
            launch(&laptop, from(&first, 1)).await,
            LaunchAnswer::Accepted
        );
        until("started", || names(&b.host).contains(&"started")).await;
        let harness = b.host.harness_pids.lock().unwrap()[0];
        // A grant of the old manager that a crash left open.
        b.runner
            .record_launch(token(7), Some(laptop.node_id()), first.lineage())
            .unwrap();

        assert_eq!(b.runner.hear(&now).await.unwrap(), Heard::New);
        until("the harness stopped", || !alive(harness)).await;
        let marker = || {
            local::read::<Taken>(&b.runner.taken_path(token(1).attempt))
                .unwrap()
                .unwrap()
                .ended
        };
        until("the grant's end", || marker().is_some()).await;
        let superseded = TakenEnd::GrantEnded {
            verdict: "superseded".into(),
        };
        assert_eq!(marker(), Some(superseded.clone()));

        assert_eq!(
            launch(&laptop, from(&first, 2)).await,
            refused(LaunchRefusal::Retired {
                by: Box::new(now.clone())
            })
        );
        assert!(matches!(
            launch(&laptop, from(&now, 2)).await,
            LaunchAnswer::Refused {
                reason: LaunchRefusal::NotTheManager { .. }
            }
        ));
        let presented = b.runner.present_taken().await;
        assert_eq!(presented.len(), 1);
        assert_eq!(presented[0].ended, Some(superseded));
        assert_eq!(b.runner.counters().presented, 0, "nobody was asked");

        assert_eq!(launch(&desk, from(&now, 3)).await, LaunchAnswer::Accepted);
        b.runner
            .instruct(
                Some(desk.node_id()),
                token(3),
                Instruction::Stop {
                    reason: "end of test".into(),
                },
            )
            .await;
        ended(&b, 3).await;
    }

    /// A `NotWritable { Unknown }` heartbeat verdict is the authority not
    /// knowing: the attempt keeps running and its reports wait.
    #[tokio::test]
    async fn an_unknown_heartbeat_verdict_keeps_the_attempt() {
        let b = bench(Script {
            harness_secs: 30,
            ..Script::default()
        });
        assert_eq!(
            b.runner.launch(None, request(1)).await,
            LaunchAnswer::Accepted
        );
        until("started", || names(&b.host).contains(&"started")).await;
        b.host.script.lock().unwrap().verdict = Some(FenceVerdict::NotWritable {
            status: fabric_core::managed::AttemptStatus::Unknown,
        });
        let seen = b.runner.counters().heartbeats;
        until("two more heartbeats", || {
            b.runner.counters().heartbeats >= seen + 2
        })
        .await;
        let harness = b.host.harness_pids.lock().unwrap()[0];
        assert!(alive(harness), "the attempt was stopped on unknown");
        assert_eq!(b.runner.counters().stale_obeyed, 0);
        b.runner
            .instruct(
                None,
                token(1),
                Instruction::Stop {
                    reason: "end of test".into(),
                },
            )
            .await;
        ended(&b, 1).await;
    }

    /// Every report refusal that ends the grant stops the attempt, and
    /// one that says nothing of the grant does not.
    #[tokio::test]
    async fn every_report_refusal_that_ends_the_grant_stops_the_attempt() {
        for reason in [
            ReportRefusal::StaleGeneration {
                current: Generation::FIRST.next().unwrap(),
            },
            ReportRefusal::Superseded { by: None },
            ReportRefusal::NotWritable {
                status: fabric_core::managed::AttemptStatus::Lost,
            },
            ReportRefusal::WrongNode,
            ReportRefusal::UnknownAttempt,
            ReportRefusal::UnknownJob,
        ] {
            let b = bench(Script {
                harness_secs: 30,
                refuse: Some(reason.clone()),
                ..Script::default()
            });
            assert_eq!(
                b.runner.launch(None, request(1)).await,
                LaunchAnswer::Accepted
            );
            ended(&b, 1).await;
            let harness = b.host.harness_pids.lock().unwrap()[0];
            assert!(!alive(harness), "{reason:?} left the harness running");
            assert_eq!(names(&b.host), vec!["started"], "{reason:?}");
            assert_eq!(b.runner.counters().reports_refused, 1);
            assert_eq!(b.runner.counters().stale_obeyed, 1, "{reason:?}");
        }
    }

    #[tokio::test]
    async fn a_preparation_failure_is_reported_blocked_then_failed() {
        let b = bench(Script {
            prepare_fails: Some("git clone failed".into()),
            ..Script::default()
        });
        assert_eq!(
            b.runner.launch(None, request(1)).await,
            LaunchAnswer::Accepted
        );
        ended(&b, 1).await;
        assert_eq!(names(&b.host), vec!["receipts", "exited"]);
        let receipts = b.host.reports.lock().unwrap().iter().find_map(|o| match o {
            Observation::Receipts { receipts, .. } => Some(receipts.clone()),
            _ => None,
        });
        assert_eq!(
            receipts.unwrap()[0].status,
            ReceiptStatus::Blocked {
                reason: "git clone failed".into()
            }
        );
        assert_eq!(exited(&b.host), Some(ExitOutcome::Failed { code: None }));
        assert!(
            b.host.harness_pids.lock().unwrap().is_empty(),
            "nothing started"
        );
    }

    #[tokio::test]
    async fn an_unallowed_fidelity_starts_nothing() {
        let b = bench(Script {
            offered: vec![
                Fidelity::NewNativeSessionWithPackage,
                Fidelity::WorkspaceOnly,
            ],
            ..Script::default()
        });
        let mut req = request(1);
        req.continuation = Some(ContinuationAsk {
            from: AttemptId::from_bytes([5; 16]),
            allowed: AllowedFidelity {
                native_session: true,
                new_native_session_with_package: false,
                workspace_only: false,
            },
        });
        req.package = Some(package());
        assert_eq!(b.runner.launch(None, req).await, LaunchAnswer::Accepted);
        ended(&b, 1).await;
        assert_eq!(names(&b.host), vec!["receipts", "exited"], "never lowered");
        assert!(b.host.harness_pids.lock().unwrap().is_empty());
        assert_eq!(exited(&b.host), Some(ExitOutcome::Failed { code: None }));

        // An allowed fidelity starts the harness with the package and says so.
        let b = bench(Script {
            offered: vec![
                Fidelity::NewNativeSessionWithPackage,
                Fidelity::WorkspaceOnly,
            ],
            ..Script::default()
        });
        let mut req = request(2);
        req.continuation = Some(ContinuationAsk {
            from: AttemptId::from_bytes([5; 16]),
            allowed: AllowedFidelity::DEFAULT,
        });
        req.package = Some(package());
        assert_eq!(b.runner.launch(None, req).await, LaunchAnswer::Accepted);
        until("continued", || names(&b.host).contains(&"continued")).await;
        let continued = b.host.reports.lock().unwrap().iter().find_map(|o| match o {
            Observation::Continued {
                achieved, package, ..
            } => Some((*achieved, *package)),
            _ => None,
        });
        assert_eq!(
            continued,
            Some((
                Fidelity::NewNativeSessionWithPackage,
                Some(package().digest())
            ))
        );
        ended(&b, 2).await;
        assert_eq!(exited(&b.host), Some(ExitOutcome::Succeeded));
    }

    #[tokio::test]
    async fn reports_leave_in_order_and_wait_for_the_link() {
        let b = bench(Script {
            link_failures: 2,
            ..Script::default()
        });
        assert_eq!(
            b.runner.launch(None, request(1)).await,
            LaunchAnswer::Accepted
        );
        ended(&b, 1).await;
        assert_eq!(names(&b.host), vec!["started", "receipts", "exited"]);
        let log = b.host.log.lock().unwrap().clone();
        // After a link failure a report goes again only after a heartbeat answered.
        for (i, entry) in log.iter().enumerate() {
            if *entry == "link-fail" {
                let next_send = log[i + 1..]
                    .iter()
                    .position(|e| *e != "heartbeat")
                    .map(|p| p + i + 1);
                if let Some(next) = next_send {
                    assert!(
                        log[i + 1..next].contains(&"heartbeat"),
                        "a report went again before a heartbeat answered: {log:?}"
                    );
                }
            }
        }
        assert_eq!(b.runner.counters().reports_sent, 3);
        assert!(b.runner.counters().heartbeats >= 2);
    }

    /// The pids of a running attempt without waiting on a lock another
    /// task holds.
    trait NowOrNever {
        fn now_or_never_len(self) -> usize;
    }

    impl<F: std::future::Future<Output = Vec<u32>>> NowOrNever for F {
        fn now_or_never_len(self) -> usize {
            futures_lite_now(self).map_or(0, |v| v.len())
        }
    }

    fn futures_lite_now<F: std::future::Future>(future: F) -> Option<F::Output> {
        let waker = std::task::Waker::noop();
        let mut context = std::task::Context::from_waker(waker);
        let mut future = std::pin::pin!(future);
        match future.as_mut().poll(&mut context) {
            std::task::Poll::Ready(output) => Some(output),
            std::task::Poll::Pending => None,
        }
    }

    #[test]
    fn a_claude_codex_handoff_offers_only_portable_fidelity_in_both_directions() {
        let here = PathLayout {
            home: AbsPath::parse("/home/u").unwrap(),
            root: AbsPath::parse("/home/u/fabric/jobs/j/work").unwrap(),
        };
        let only_native = AllowedFidelity {
            new_native_session_with_package: false,
            ..AllowedFidelity::DEFAULT
        };
        for (source, target) in [
            (HarnessKind::ClaudeCode, HarnessKind::Codex),
            (HarnessKind::Codex, HarnessKind::ClaudeCode),
        ] {
            let mut advert = codex_advert(&here);
            advert.harnesses[0].kind = target.clone();
            let captured = CapturedSession {
                harness: source,
                session: SessionId::parse("019f233e-bb33-7342-85fa-f2d33b14368a").unwrap(),
                layout: here.clone(),
                writer: None,
            };

            let (offered, restored) = continuation_offer(
                &target,
                AllowedFidelity::DEFAULT,
                Some(&captured),
                &here,
                &advert,
            );
            assert_eq!(
                offered,
                [
                    Fidelity::NewNativeSessionWithPackage,
                    Fidelity::WorkspaceOnly
                ]
            );
            assert!(restored.is_none());
            assert_eq!(
                AllowedFidelity::DEFAULT.highest(&offered),
                Ok(Fidelity::NewNativeSessionWithPackage)
            );
            assert!(only_native.highest(&offered).is_err());
        }
    }

    /// A native session is offered, and its session restored, only for the
    /// same harness, root and home, a version not older than its writer,
    /// and a continuation that allows it; anything else offers the package.
    #[test]
    fn a_native_session_is_restored_only_for_the_same_layout() {
        let abs = |p: &str| AbsPath::parse(p).unwrap();
        let here = PathLayout {
            home: abs("/home/u"),
            root: abs("/home/u/fabric/jobs/j/work"),
        };
        let advert = codex_advert(&here);
        let session = SessionId::parse("019f233e-bb33-7342-85fa-f2d33b14368a").unwrap();
        let captured = CapturedSession {
            harness: HarnessKind::Codex,
            session: session.clone(),
            layout: here.clone(),
            writer: Some(HarnessVersion::parse("0.155.1").unwrap()),
        };
        let allowed = AllowedFidelity::DEFAULT;
        let offer = |captured: Option<&CapturedSession>, allowed: AllowedFidelity| {
            continuation_offer(&HarnessKind::Codex, allowed, captured, &here, &advert)
        };
        let package = vec![
            Fidelity::NewNativeSessionWithPackage,
            Fidelity::WorkspaceOnly,
        ];

        let (offered, restored) = offer(Some(&captured), allowed);
        assert_eq!(offered[0], Fidelity::NativeSession);
        assert_eq!(restored, Some(session.clone()));
        assert_eq!(allowed.highest(&offered).unwrap(), Fidelity::NativeSession);

        for other in [
            CapturedSession {
                layout: PathLayout {
                    home: abs("/home/v"),
                    ..here.clone()
                },
                ..captured.clone()
            },
            CapturedSession {
                layout: PathLayout {
                    root: abs("/home/u/elsewhere"),
                    ..here.clone()
                },
                ..captured.clone()
            },
            CapturedSession {
                harness: HarnessKind::ClaudeCode,
                ..captured.clone()
            },
            CapturedSession {
                writer: Some(HarnessVersion::parse("0.200.0").unwrap()),
                ..captured.clone()
            },
        ] {
            assert_eq!(
                offer(Some(&other), allowed),
                (package.clone(), None),
                "{other:?}"
            );
        }
        assert_eq!(
            offer(None, allowed),
            (package.clone(), None),
            "no state in the cut"
        );
        let no_native = AllowedFidelity {
            native_session: false,
            ..AllowedFidelity::DEFAULT
        };
        let (offered, restored) = offer(Some(&captured), no_native);
        assert_eq!(
            restored, None,
            "a native session not allowed restores nothing"
        );
        assert_eq!(
            no_native.highest(&offered).unwrap(),
            Fidelity::NewNativeSessionWithPackage
        );
    }

    /// The advert of a node with Codex 0.155.1 and the layout `here`.
    fn codex_advert(here: &PathLayout) -> NodeAdvert {
        use fabric_core::managed::placement::{Capacity, HarnessInventory, Warmth};
        use fabric_core::snapshot::Platform;

        NodeAdvert {
            node: NodeId::from_bytes([2; 32]),
            platform: Platform {
                os: "macos".to_owned(),
                arch: "aarch64".to_owned(),
            },
            harnesses: vec![HarnessInventory {
                kind: HarnessKind::Codex,
                version: HarnessVersion::parse("0.155.1").unwrap(),
            }],
            unready: Vec::new(),
            layout: here.clone(),
            capacity: Capacity {
                load_1m_milli: 0,
                free_disk_bytes: 0,
            },
            warmth: Warmth {
                bundle_chain: false,
                workspace: false,
            },
            measured_at_ms: 0,
        }
    }

    /// A Codex session captured on a node with home `home` and root
    /// `work`, its state in `out`, with the adapter that captured it.
    async fn codex_state(
        home: &std::path::Path,
        work: &std::path::Path,
        out: &std::path::Path,
    ) -> (PathBuf, fabric_harness::codex::Codex) {
        use fabric_harness::Harness;

        const THREAD: &str = "019f233e-bb33-7342-85fa-f2d33b14368a";
        let day = home.join(".codex/sessions/2026/10/19");
        std::fs::create_dir_all(&day).unwrap();
        let rollout = day.join(format!("rollout-2026-10-19T11-00-00-{THREAD}.jsonl"));
        std::fs::write(
            &rollout,
            format!(
                "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"{THREAD}\",\"cwd\":\"{}\",\"cli_version\":\"0.155.1\"}}}}\n{{\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":[{{\"type\":\"input_text\",\"text\":\"hi\"}}]}}}}\n",
                work.display()
            ),
        )
        .unwrap();
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        crate::fake_tool::write(
            &bin.join("codex"),
            "#!/bin/sh\n[ \"$1\" = --version ] && echo \"codex-cli 0.155.1\"\nexit 0\n",
        );
        let adapter = fabric_harness::codex::Codex::new(
            AbsPath::parse(home.to_str().unwrap()).unwrap(),
            bin.into_os_string(),
        );
        adapter
            .capture(work, &SessionId::parse(THREAD).unwrap(), out)
            .await
            .unwrap();
        (rollout, adapter)
    }

    /// A native session the layout allows is restored through the
    /// adapter; when the adapter refuses, or the cut's state cannot be
    /// read, the launch fails: the continuation never takes a lower
    /// fidelity than the one it was offered.
    #[tokio::test]
    async fn a_restore_failure_fails_the_launch_never_a_lower_fidelity() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap().join("home");
        let work = home.join("w");
        std::fs::create_dir_all(&work).unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir_all(&state).unwrap();
        let (rollout, adapter) = codex_state(&home, &work, &state).await;
        let here = PathLayout {
            home: AbsPath::parse(home.to_str().unwrap()).unwrap(),
            root: AbsPath::parse(work.to_str().unwrap()).unwrap(),
        };
        let advert = codex_advert(&here);
        let offer = |state: &std::path::Path| {
            let adapter = adapter.clone();
            let advert = advert.clone();
            let here = here.clone();
            let state = state.to_owned();
            let work = work.clone();
            async move {
                offer_restoring(
                    &HarnessKind::Codex,
                    AllowedFidelity::DEFAULT,
                    Some(&state),
                    &work,
                    &here,
                    &advert,
                    move || Ok(Box::new(adapter) as Box<dyn fabric_harness::Harness>),
                )
                .await
            }
        };

        let (offered, session) = offer(&state).await.unwrap();
        assert_eq!(offered[0], Fidelity::NativeSession);
        assert!(session.is_some(), "the same layout restores the session");

        // This node's copy of the thread grew after the cut was taken:
        // the adapter refuses the restore as divergence.
        let mut grown = std::fs::read(&rollout).unwrap();
        grown.extend_from_slice(b"{\"type\":\"response_item\",\"payload\":{\"type\":\"message\",\"role\":\"user\",\"content\":[{\"type\":\"input_text\",\"text\":\"here\"}]}}\n");
        std::fs::write(&rollout, &grown).unwrap();
        let err = offer(&state).await.unwrap_err();
        assert!(err.contains("the harness state was not restored"), "{err}");
        assert_eq!(
            std::fs::read(&rollout).unwrap(),
            grown,
            "nothing was placed"
        );

        // A state that is there and cannot be read.
        let broken = dir.path().join("broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("manifest.json"), b"{").unwrap();
        let err = offer(&broken).await.unwrap_err();
        assert!(err.contains("cannot be read"), "{err}");
    }
}
