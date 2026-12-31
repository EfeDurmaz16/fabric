//! The `fabric` command, as a library so its tests can build it with the
//! node's fault points; `main.rs` only calls [`main`].
//!
//! Every command but `serve` is a client of the node daemon on this
//! machine: it sends one request over the control socket in the state
//! directory through `fabric-client` (ADR 0018) and prints the node's
//! typed events and reply as lines (`render`) as they arrive. The one thing
//! the CLI does itself is the harness, because an interactive agent needs
//! the user's terminal and the user's shell environment and a daemon has
//! neither (ADR 0003, Who supervises the harness): it materializes the
//! environment, launches the harness in its own process group, tells the
//! daemon, which records `Resumed` under the planned epoch or refuses, and
//! waits for the harness to exit. Every harness is held before its exec
//! until the daemon has recorded it, so a CLI killed before then, even by
//! `SIGKILL`, leaves nothing of it running (issue #17), and an interactive
//! one launched from a terminal until its group owns the terminal too
//! (`terminal`).
//!
//! The exit code says what happened without parsing text (ADR 0016, Exit
//! codes; docs/cli-contract.md): 0 for success, 2 for a usage error, the
//! harness's own code when it exits, 128 plus the signal when it was
//! stopped by one, 80 to 85 for a refusal of a kind the daemon names, and 1
//! for any other failure. What prints where, the help layout, `--json` and
//! the shape of a failure are the contract's (`contract`).

use std::ffi::OsString;
use std::fmt;
use std::io::Write;
use std::net::SocketAddr;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Parser, Subcommand, ValueEnum};
use fabric_client::api::{
    ClientEnv, Decision, DoctorReport, Event, RefusalKind, Reply, Request, RunPlan, SystemPath,
};
use fabric_client::{Client, ClientError, Launched, Started};
use fabric_core::env::{EnvVarName, SetupArg};
use fabric_core::harness::HarnessKind;
use fabric_core::id::{EnvSpecId, JobId, NodeId};
use fabric_core::session::SessionId;
use fabric_env::materialize::{CacheHealth, MaterializeError, NodeEnv, TreeLock};
use fabric_harness::claude::{ClaudeCode, LeftReason, TrustOutcome, VersionAhead};
use fabric_harness::codex::Codex;
use fabric_harness::cursor::CursorAgent;
use fabric_harness::gemini::GeminiCli;
use fabric_harness::opencode::OpenCode;
use fabric_harness::pi::Pi;
use fabric_harness::{
    Harness, Launch, LaunchSettings, Origin, PassedSetting, Running, TurnEvent, TurnFeed,
    TurnReport,
};
use fabric_net::endpoint::DialOrder;
use fabric_net::names::NodeName;
use fabricd::harnesses::{HarnessConfig, HarnessEnv, acp_adapter, parse_harness};
use fabricd::node::{Node, NodeConfig, Standby};
use fabricd::otel::OtlpEndpoint;
use fabricd::paths::{STATE_DIR_ENV, StateDir};
use fabricd::tool_env::ToolEnv;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, BufReader};

mod add;
mod audit;
mod backup;
mod checkpoint_fork;
mod codex_checkpoint;
mod codex_handoff;
mod codex_runner;
mod codex_vm;
mod connect;
pub mod contract;
mod dashboard;
mod demo;
mod doctor;
mod gateway;
mod gc;
mod github;
mod guard;
mod init;
mod install;
mod invite;
mod llms;
mod login;
mod managed;
mod names;
mod next;
mod psf;
mod render;
mod setup;
mod skills;
mod stop;
mod terminal;
mod uninstall;
mod update;
mod workspace;

/// Move a development job between your machines and harnesses.
#[derive(Debug, Parser)]
#[command(name = "fabric", version)]
pub(crate) struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
enum Command {
    #[command(flatten)]
    Demo(demo::Commands),
    /// Prepare a private local fleet and check the harness.
    Init(init::Args),
    /// Replace this Fabric with the newest release.
    Update(update::Args),
    /// Remove this Fabric from the machine. It keeps your jobs and this machine's identity.
    Uninstall(uninstall::Args),
    /// Stop this machine's node. It asks first when jobs run here.
    Stop(stop::Args),
    /// Keep a copy of this machine's jobs on another one, which can go on with them if this one is gone.
    Backup(backup::BackupArgs),
    /// Manage the jobs this machine keeps a copy of, in place of the machine that did. It asks first.
    Takeover(backup::TakeoverArgs),
    /// Let another machine join this one: print a code that works once, for 10 minutes.
    Invite(invite::InviteArgs),
    /// Join the machine that made a code with fabric invite, starting this machine's node if needed.
    Join(invite::JoinArgs),
    /// Make a server you can ssh into one of your machines: install and start Fabric there, pair, connect through SSH.
    Add(add::Args),
    /// Check or pair a trusted worker by its verified identity.
    Connect(connect::Args),
    /// Restore two independent workspace copies from one local checkpoint (offline).
    CheckpointFork(checkpoint_fork::Args),
    /// Save, fork, restore and accept local workspace versions.
    #[command(subcommand)]
    Workspace(workspace::Command),
    /// List managed attempts or follow a batch.
    Ps(managed::ps::Args),
    /// Compare verified outputs from a direct batch.
    Diff(managed::diff::Args),
    /// Preview or apply verified edits to a clean checkout.
    Accept(managed::accept::Args),
    /// Start the local fleet dashboard.
    Dashboard,
    /// Run a manifest, repeat --goal or preview an objective with --agents.
    Run {
        /// Run one or two goals through a trusted `FABRIC_HERDR_DRIVER` script (experimental).
        #[arg(long, requires = "goals", value_name = "CONFIG", conflicts_with_all = [
            "manifest", "agents", "plan", "follow", "approve", "repo", "include",
            "harness", "model", "capacity", "operation_key", "from_plan",
        ])]
        herdr: Option<PathBuf>,
        /// Version 1 TOML manifest, or an objective with --agents.
        #[arg(required_unless_present_any = ["goals", "issues", "approve", "from_plan"])]
        manifest: Option<PathBuf>,
        /// Preview N goals for Git HEAD using local Codex (may incur model costs).
        #[arg(long, groups = ["goal_source", "plan_source"], requires = "manifest", conflicts_with_all = ["plan", "follow", "approve"], value_parser = clap::value_parser!(u8).range(1..=10), value_name = "N")]
        agents: Option<u8>,
        #[command(flatten)]
        direct: managed::batch::Direct,
        /// Check routes and declared costs offline without starting jobs.
        #[arg(long, conflicts_with = "follow")]
        plan: bool,
        /// Wait for all jobs and report progress. Interrupting leaves them running.
        #[arg(long)]
        follow: bool,
    },
    /// Run the node daemon in the foreground.
    Serve(ServeArgs),
    /// Serve the scoped job facade over HTTPS for one authority.
    Gateway(gateway::Args),
    /// Read this node's identity and pair it with other nodes.
    #[command(subcommand)]
    Node(NodeCommand),
    /// Make, run, suspend, move and resume jobs.
    #[command(subcommand)]
    Job(JobCommand),
    /// Make, cancel and read managed jobs, and the M5 operations on them (experimental).
    #[command(subcommand)]
    Managed(managed::ManagedCommand),
    /// Mint and revoke facade tokens; reach a job's authority from any of your nodes (experimental).
    #[command(subcommand)]
    Facade(managed::FacadeCommand),
    /// Read Portable Session Format containers.
    #[command(subcommand)]
    Psf(psf::PsfCommand),
    /// Read a managed job's whole state, or one attempt's, from its authority.
    Inspect(audit::InspectArgs),
    /// Export the authority's journal for an audit, as JSON lines.
    #[command(subcommand)]
    Audit(audit::AuditCommand),
    /// Print this node's facts, or compare them with a paired node's before a move.
    Doctor {
        /// Check a Codex model against the local cache without making a model call.
        #[arg(long, conflicts_with = "peer", value_name = "NAME", value_parser = fabric_harness::ModelName::parse)]
        model: Option<fabric_harness::ModelName>,
        /// The node to compare with.
        #[arg(long, value_name = "NODE", value_parser = names::node_arg)]
        peer: Option<NodeId>,
        /// The job a move would carry; only with --peer.
        #[arg(long, requires = "peer", value_name = "JOB")]
        job: Option<JobId>,
    },
    /// Tell coding agents about Fabric: write or remove a skill they read.
    #[command(subcommand)]
    Skills(skills::Command),
    /// Report what crashed or ended work left on this node; remove it with --yes.
    Gc(gc::GcArgs),
    /// Continue a local Codex thread in a Vercel Sandbox (experimental).
    CodexHandoff(codex_handoff::HandoffArgs),
    /// Submit and process detached Codex handoffs on a trusted SSH runner.
    #[command(subcommand)]
    CodexRunner(codex_runner::RunnerCommand),
}

const DEFAULT_LISTEN: &str = "0.0.0.0:7777";

#[derive(Debug, Args)]
struct ServeArgs {
    /// Wait for this active local authority to release its state lock, then serve its journal.
    #[arg(long, value_name = "NODE", value_parser = names::node_arg)]
    standby_for: Option<NodeId>,
    /// Where both transports listen.
    #[arg(long, default_value = DEFAULT_LISTEN, value_name = "ADDR")]
    listen: SocketAddr,
    /// Which wires this node dials: QUIC then TCP+TLS, or only one of them.
    #[arg(long, value_enum, default_value_t = Wire::Auto)]
    wire: Wire,
    /// Export one OpenTelemetry span per operation as OTLP/HTTP JSON to
    /// this collector, `http://host:port` (spans go to /v1/traces). Without
    /// it, `OTEL_EXPORTER_OTLP_ENDPOINT` is read; without both, nothing is
    /// exported.
    #[arg(long, value_name = "URL")]
    otlp_endpoint: Option<OtlpEndpoint>,
    /// What the entry of fabric init --at-login runs: the saved settings, and no start that could run unfinished jobs.
    #[arg(long, hide = true, conflicts_with_all = ["standby_for", "listen", "wire", "otlp_endpoint"])]
    at_login: bool,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Wire {
    /// QUIC first, TCP with TLS when QUIC does not connect.
    Auto,
    /// QUIC only.
    Quic,
    /// TCP with TLS only.
    TcpTls,
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
enum NodeCommand {
    /// Print this node's id and address.
    Id,
    /// Pair a node; give its address when this node can dial it.
    Add {
        /// The node's id, as `fabric node id` prints it there.
        #[arg(value_parser = names::node_arg)]
        node: NodeId,
        /// Where it listens, `host:port`; leave it out for a node behind a NAT that dials in.
        addr: Option<String>,
    },
    /// Unpair a node and end its connection. It can run nothing here from then on.
    Rm {
        /// The node: its name, its id, or the start of its id.
        #[arg(value_parser = names::node_arg)]
        node: NodeId,
    },
    /// List the paired nodes, the one that joined last first.
    Ls,
    /// Name a machine, this one included. Machines that know it keep the name they have.
    Rename {
        /// The node: its name, its id, or the start of its id.
        #[arg(value_parser = names::node_arg)]
        node: NodeId,
        /// Its name here: up to 40 letters, digits, dots, dashes and underscores.
        name: NodeName,
    },
    /// Ping a paired node over its session, dialing it when none is open.
    Ping {
        /// The node: its name, its id, or the start of its id.
        #[arg(value_parser = names::node_arg)]
        node: NodeId,
    },
}

#[derive(Debug, Subcommand)]
#[command(defer = true)]
enum JobCommand {
    /// Make a job from a repository, rooted at ~/fabric/jobs/<id>/work.
    New {
        /// The repository to clone into the job's root.
        #[arg(long, value_name = "PATH")]
        repo: PathBuf,
        /// The goal in your words.
        #[arg(long, value_name = "TEXT")]
        goal: String,
        /// The harness: claude, codex, opencode, pi, gemini, cursor or acp:<program>.
        #[arg(long, default_value = "claude", value_parser = harness_arg, value_name = "HARNESS")]
        harness: HarnessKind,
    },
    /// Run the job's harness here, attached to this terminal.
    Run {
        /// The job.
        job: JobId,
        /// The first message to send; the goal for a new session.
        #[arg(long, value_name = "TEXT")]
        prompt: Option<String>,
        /// Run one turn without a terminal, print the answer and the session, and exit.
        #[arg(long, requires = "prompt")]
        headless: bool,
        /// Run setup steps this node has not approved for the job, as the workspace now is, without asking.
        #[arg(long)]
        yes: bool,
        /// Run although a connected node did not say whether it has the job; it may then run on both.
        #[arg(long)]
        ignore_silent_peer: bool,
    },
    /// Stop the harness, snapshot the workspace and record the suspend.
    Suspend {
        /// The job.
        job: JobId,
    },
    /// Pull the job here if another node owns it, restore it, and run it.
    Resume {
        /// The job.
        job: JobId,
        /// The node that holds the job, when this node has never seen it.
        #[arg(long, value_name = "NODE", value_parser = names::node_arg)]
        on: Option<NodeId>,
        /// Continue under another harness: claude, codex, opencode, pi, gemini, cursor or acp:<program>.
        #[arg(long, value_parser = harness_arg, value_name = "HARNESS")]
        harness: Option<HarnessKind>,
        /// The first message to send.
        #[arg(long, value_name = "TEXT")]
        prompt: Option<String>,
        /// Run one turn without a terminal, print the answer and the session, and exit.
        #[arg(long, requires = "prompt")]
        headless: bool,
        /// Waive the preflight refusals that can be waived when pulling.
        #[arg(long)]
        force: bool,
        /// Run setup steps this node has not approved for the job, as the workspace now is, without asking.
        #[arg(long)]
        yes: bool,
        /// Run although a connected node did not say whether it has the job; it may then run on both.
        #[arg(long)]
        ignore_silent_peer: bool,
    },
    /// Move the job to a paired node by the cooperative move protocol.
    Move {
        /// The job.
        job: JobId,
        /// The node to move it to.
        #[arg(long, value_name = "NODE", value_parser = names::node_arg)]
        to: NodeId,
        /// Waive the preflight refusals that can be waived.
        #[arg(long)]
        force: bool,
    },
    /// Take the job without its owner's consent; prints what it would do without --force.
    Steal {
        /// The job.
        job: JobId,
        /// Do it.
        #[arg(long)]
        force: bool,
        /// Why, for the ledger.
        #[arg(long, default_value = "", value_name = "TEXT")]
        reason: String,
    },
    /// Print the job's state on this node.
    Status {
        /// The job.
        job: JobId,
    },
    /// List every job this node knows.
    Ls,
    /// Print the job's ledger.
    Log {
        /// The job.
        job: JobId,
    },
    /// Record an approval in the ledger.
    Approve {
        /// The job.
        job: JobId,
        /// Your words.
        #[arg(long, default_value = "", value_name = "TEXT")]
        note: String,
    },
    /// Record a rejection in the ledger.
    Reject {
        /// The job.
        job: JobId,
        /// Your words.
        #[arg(long, default_value = "", value_name = "TEXT")]
        note: String,
    },
    /// Settle a job frozen after a fork by the fork rule: take the peer's
    /// chain when it wins, keeping this node's ledger and its snapshots.
    Repair {
        /// The job.
        job: JobId,
    },
    /// Snapshot an orphan workspace of the job without making it the job's
    /// head, and keep the snapshot; with --psf, write the job's latest
    /// snapshot as a Portable Session Format container instead.
    Export {
        /// The job.
        job: JobId,
        /// A workspace a restore set aside under orphan/ beside the job's
        /// root; the workspace at the root when left out.
        #[arg(long, value_name = "PATH", conflicts_with = "psf")]
        path: Option<PathBuf>,
        /// The container directory to write, which must not exist.
        #[arg(long, value_name = "DIR")]
        psf: Option<PathBuf>,
    },
    /// Check a Portable Session Format container against the job it names
    /// on this node, and say what this node can continue.
    Import {
        /// The container directory.
        #[arg(long, value_name = "DIR")]
        psf: PathBuf,
    },
}

fn harness_arg(text: &str) -> Result<HarnessKind, String> {
    parse_harness(text).map_err(|e| e.to_string())
}

/// Where this user's files live: `$HOME`, resolved to its physical path.
fn home() -> Result<PathBuf> {
    let home = std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?;
    std::fs::canonicalize(&home).with_context(|| format!("HOME {}", Path::new(&home).display()))
}

fn state_dir(home: &Path) -> Result<StateDir> {
    Ok(StateDir::resolve(
        std::env::var_os(STATE_DIR_ENV).as_deref(),
        home,
    )?)
}

fn path_var() -> OsString {
    std::env::var_os("PATH").unwrap_or_default()
}

/// The client of the node that serves `state`.
fn client(state: &StateDir) -> Client {
    Client::new(state.socket()).named(format!("fabric/{}", env!("CARGO_PKG_VERSION")))
}

/// Where `fabric` prints its own lines: standard output, or standard
/// error for a headless run, whose standard output carries only the
/// harness's answer and the line naming the session, for a script to read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Notes {
    /// A headless turn's session line, which is part of its answer.
    Stdout,
    Stderr,
    /// Nowhere: under `--json`, standard error carries only a failure.
    Silent,
}

impl Notes {
    fn print<T: fmt::Display>(self, lines: &[T]) -> Result<()> {
        match self {
            Notes::Stdout => write_lines(&mut std::io::stdout().lock(), lines)?,
            Notes::Stderr => write_lines(&mut std::io::stderr().lock(), lines)?,
            Notes::Silent => {}
        }
        Ok(())
    }
}

/// Writes each of `lines` on a line of its own, with its control
/// characters escaped (`fabric_client::sentences::printable`).
///
/// Every line `fabric` prints that holds text it did not make goes through
/// here: the lines of each event and reply, its notes and warnings, and
/// its error. A goal, a steal's reason, a peer's facts, a path from a
/// snapshot and an ACP harness's arguments are in the words of whoever
/// wrote them, a paired node or an agent in the workspace among them, and
/// an ANSI or OSC sequence there would otherwise act on the user's
/// terminal, and a line break would forge a line. Only a headless turn's
/// answer, which is the harness's own output, prints as it came.
fn write_lines<T: fmt::Display>(out: &mut impl Write, lines: &[T]) -> std::io::Result<()> {
    for line in lines {
        let line = line.to_string();
        writeln!(out, "{}", fabric_client::sentences::printable(&line))?;
    }
    Ok(())
}

/// A refusal, kept typed so `main` can pick the exit code and the reason.
#[derive(Debug)]
pub(crate) struct Refused {
    pub(crate) refusal: RefusalKind,
    /// The reason's stable `snake_case` code: the node's, or the CLI's own.
    pub(crate) code: String,
    /// The reason's facts, as the client API carries them.
    pub(crate) data: Option<serde_json::Value>,
    pub(crate) message: String,
}

impl Refused {
    /// A refusal the CLI makes itself, under its own reason code.
    fn local(refusal: RefusalKind, code: &str, message: String) -> Self {
        Self {
            refusal,
            code: code.to_owned(),
            data: None,
            message,
        }
    }

    /// The refusal the node answered, with its reason's code and facts.
    pub(crate) fn from_refusal(refusal: &fabric_client::api::Refusal) -> Self {
        let mut reason = serde_json::to_value(refusal.reason()).unwrap_or_default();
        let code = reason
            .as_object_mut()
            .and_then(|fields| fields.remove("code"))
            .and_then(|code| code.as_str().map(str::to_owned))
            .unwrap_or_else(|| "unrecognized".to_owned());
        let data = reason
            .as_object()
            .filter(|fields| !fields.is_empty())
            .map(|_| reason.clone());
        Self {
            refusal: refusal.kind(),
            code,
            data,
            message: refusal.message().to_owned(),
        }
    }

    /// The refusal the node answered with its sentence; any other client error as it is.
    fn from_client(error: ClientError) -> anyhow::Error {
        match error {
            ClientError::Refused(refusal) => Refused::from_refusal(&refusal).into(),
            other => other.into(),
        }
    }
}

/// The exit code for a refusal of `kind` (ADR 0016, Exit codes).
pub(crate) fn refusal_exit(kind: RefusalKind) -> u8 {
    match kind {
        RefusalKind::NotOwner => 81,
        RefusalKind::Frozen => 82,
        RefusalKind::Unreachable => 83,
        RefusalKind::NeedsForce => 84,
        RefusalKind::JobState => 85,
        RefusalKind::Failed => 1,
    }
}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Refused {}

/// Prints each event of a call as it arrives, keeping the first failure to print.
struct Printer {
    notes: Notes,
    failed: Option<anyhow::Error>,
}

impl Printer {
    fn new(notes: Notes) -> Self {
        Self {
            notes,
            failed: None,
        }
    }

    fn print(&mut self, event: &Event) {
        if let Err(e) = self.notes.print(&render::event(event)) {
            self.failed.get_or_insert(e);
        }
    }

    /// The first failure to print, if any.
    fn finish(self) -> Result<()> {
        self.failed.map_or(Ok(()), Err)
    }
}

/// Sends a request, printing each event as it arrives and then the reply;
/// a refusal becomes an error.
async fn ask(client: &Client, request: &Request, notes: Notes) -> Result<Reply> {
    ask_watching(client, request, notes, |_| {}).await
}

/// `ask`, handing each event to `watch` as well, before it is printed.
async fn ask_watching(
    client: &Client,
    request: &Request,
    notes: Notes,
    mut watch: impl FnMut(&Event),
) -> Result<Reply> {
    let mut printer = Printer::new(notes);
    let answered = client
        .call(request, |event| {
            watch(&event);
            printer.print(&event);
        })
        .await;
    printer.finish()?;
    answered.map_err(Refused::from_client)
}

/// Prints a command's answer: the result on standard output, in words or
/// as one JSON document, and the notes around it on standard error. A
/// status with a record that does not read prints what does read, then
/// fails.
fn answer(run: &contract::Run, reply: &Reply, job: Option<JobId>) -> Result<()> {
    let unreadable = match reply {
        Reply::JobStatus(status) => render::first_unreadable(status).map(str::to_owned),
        _ => None,
    };
    let next = next::after(reply, job);
    if run.modes.json {
        let doc = render::document(reply, job);
        if let Some(error) = unreadable {
            let mut refused = Refused::local(RefusalKind::Failed, "unreadable_record", error);
            refused.data = Some(doc);
            return Err(refused.into());
        }
        return next::print_document(run, doc, next.as_ref());
    }
    let answer = render::answer(reply, job);
    write_lines(&mut std::io::stdout().lock(), &answer.result)?;
    run.notes().print(&answer.notes)?;
    if let Some(next) = &next {
        next::note(run, next)?;
    }
    match unreadable {
        Some(error) => Err(Refused::local(RefusalKind::Failed, "unreadable_record", error).into()),
        None => Ok(()),
    }
}

/// Parses the command line, runs the command and returns the exit code.
#[must_use]
pub fn main() -> ExitCode {
    let argv: Vec<OsString> = std::env::args_os().collect();
    let (cli, run_of) = match contract::parse(argv) {
        contract::Parsed::Run(cli, run) => (*cli, run),
        contract::Parsed::Exit(code) => return code,
    };
    let default = if run_of.modes.debug {
        tracing::Level::DEBUG
    } else if run_of.modes.json {
        // Standard error carries only the failure under `--json`.
        tracing::Level::ERROR
    } else if matches!(cli.command, Command::Serve(_)) {
        tracing::Level::INFO
    } else {
        tracing::Level::WARN
    };
    let level = std::env::var("FABRIC_LOG")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(default);
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        // A closed standard error must not end the command: the
        // subscriber's own report of a failed write would panic there.
        .log_internal_errors(false)
        .with_max_level(if matches!(cli.command, Command::Gateway(_)) {
            // Raw network traces can contain credentials even on invalid requests.
            tracing::level_filters::LevelFilter::OFF
        } else {
            level.into()
        })
        .init();
    let runtime = match runtime_for(&cli.command) {
        Ok(runtime) => runtime,
        Err(e) => {
            tracing::error!(error = %e, "no async runtime");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(cli, &run_of)) {
        Ok(code) => code,
        Err(e) => {
            let failure = run_of.failure(&e);
            failure.print(run_of.modes);
            ExitCode::from(failure.exit)
        }
    }
}

/// The worker threads of a client command's runtime.
///
/// A client sends one request and waits on its answer, a harness and a few
/// tasks beside them, so a worker per core only costs memory and start-up:
/// with two, a release `job ls` peaks at 4.20 MiB instead of 4.75 MiB and
/// runs about 9% faster (docs/evidence/perf-ab/README.md, item 7). Two,
/// not one, so a task that blocks its worker for a moment, as the setup
/// steps of a launch do, never stalls the signal handling beside it.
const CLIENT_WORKERS: usize = 2;

/// A request handled entirely by the daemon needs only the calling thread
/// to drive the socket. Launches keep background workers for signals and
/// harness tasks even while local setup is running.
fn runtime_for(command: &Command) -> std::io::Result<tokio::runtime::Runtime> {
    if matches!(command, Command::Serve(_)) {
        return tokio::runtime::Runtime::new();
    }
    if matches!(
        command,
        Command::Run { .. }
            | Command::Node(_)
            | Command::Job(
                JobCommand::New { .. }
                    | JobCommand::Suspend { .. }
                    | JobCommand::Move { .. }
                    | JobCommand::Steal { .. }
                    | JobCommand::Status { .. }
                    | JobCommand::Ls
                    | JobCommand::Log { .. }
                    | JobCommand::Approve { .. }
                    | JobCommand::Reject { .. }
                    | JobCommand::Repair { .. }
            )
    ) {
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(CLIENT_WORKERS)
        .enable_all()
        .build()
}

fn fleet_plan(path: &Path, run: &contract::Run) -> Result<ExitCode> {
    let plan = managed::fleet::plan(path)?;
    if run.modes.json {
        contract::print_document(run.modes, &plan)?;
    } else {
        let mut out = std::io::stdout().lock();
        writeln!(
            out,
            "Offline plan for {} jobs. Nothing submitted.",
            plan["goals"]
        )?;
        writeln!(out, "Snapshot: {}", plan["base"])?;
        if let Some(routes) = plan["placements"].as_array() {
            for route in routes {
                writeln!(
                    out,
                    "  [{}] {} {}",
                    route["goal_index"],
                    route["mode"].as_str().unwrap_or_default(),
                    route["node"].as_str().unwrap_or("at dispatch")
                )?;
            }
        }
        if plan["capsule_goals"] != 0 {
            let estimate = plan["estimated_capsule_microusd"]
                .as_u64()
                .map_or_else(|| "unknown".to_owned(), |v| format!("{v} microUSD"));
            writeln!(
                out,
                "Declared Capsule estimate: {estimate}. Actual charges may vary."
            )?;
        }
        writeln!(
            out,
            "Worker availability and snapshot access are checked at runtime."
        )?;
    }
    Ok(ExitCode::SUCCESS)
}

async fn run(cli: Cli, run: &contract::Run) -> Result<ExitCode> {
    guard::check(&cli.command, run)?;
    if run.modes.json
        && let Command::Job(JobCommand::Run { .. } | JobCommand::Resume { .. }) = &cli.command
    {
        return Err(contract::Usage(
            "Can't use --json with fabric job run or fabric job resume. The harness owns standard output; a headless turn prints its answer there.".to_owned(),
        )
        .into());
    }
    match cli.command {
        Command::Run {
            herdr: Some(config),
            direct,
            ..
        } => {
            if !(1..=2).contains(&direct.goals.len()) {
                return Err(contract::Usage("--herdr requires one or two goals.".into()).into());
            }
            if direct.goals.iter().any(|g| g.trim().is_empty()) || run.modes.json {
                return Err(contract::Usage(
                    "--herdr requires a nonempty goal and does not support --json.".into(),
                )
                .into());
            }
            let driver = std::env::var_os("FABRIC_HERDR_DRIVER")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute() && path.is_file())
                .ok_or_else(|| {
                    contract::Usage(
                        "Set FABRIC_HERDR_DRIVER to the absolute path of a trusted Python script."
                            .into(),
                    )
                })?;
            let status = std::process::Command::new("python3")
                .arg(driver)
                .arg(config)
                .args(&direct.goals)
                .status()
                .context("starting Herdr driver")?;
            Ok(ExitCode::from(
                status
                    .code()
                    .and_then(|code| u8::try_from(code).ok())
                    .unwrap_or(1),
            ))
        }
        Command::Run {
            manifest: Some(manifest),
            plan: true,
            ..
        } => fleet_plan(&manifest, run),
        Command::Run {
            manifest: Some(objective),
            agents: Some(count),
            direct,
            ..
        } => Box::pin(managed::planner::preview(&objective, count, &direct, run)).await,
        other => Box::pin(dispatch(other, run)).await,
    }
}

/// The request of a node command; a rename needs none.
fn node_request(command: NodeCommand) -> std::result::Result<Request, (NodeId, NodeName)> {
    Ok(match command {
        NodeCommand::Rename { node, name } => return Err((node, name)),
        NodeCommand::Id => Request::NodeId,
        NodeCommand::Add { node, addr } => Request::NodeAdd { node, addr },
        NodeCommand::Rm { node } => Request::NodeRemove { node },
        NodeCommand::Ls => Request::NodeList,
        NodeCommand::Ping { node } => Request::NodePing { node },
    })
}

/// Refuses `--json` for a command whose standard output is another program's.
fn no_json(run: &contract::Run) -> Result<()> {
    if run.modes.json {
        return Err(contract::Usage(format!("Can't use --json with {}.", run.path())).into());
    }
    Ok(())
}

async fn dispatch(command: Command, run: &contract::Run) -> Result<ExitCode> {
    let home = home()?;
    let state = state_dir(&home)?;
    let client = client(&state);
    match command {
        Command::Demo(demo::Commands::Demo { example }) => demo::run(example.as_ref(), run),
        Command::Run {
            manifest: Some(manifest),
            follow,
            ..
        } => managed::fleet::submit(&client, &manifest, run, follow).await,
        Command::Run {
            manifest: None,
            direct,
            plan,
            follow,
            ..
        } => Box::pin(managed::batch::direct(&client, direct, plan, follow, run)).await,
        Command::Accept(args) => Box::pin(managed::accept::run(&client, args, run)).await,
        Command::Dashboard => dashboard::run(state.root(), run),
        Command::Diff(args) => Box::pin(managed::diff::run(&client, args, run)).await,
        Command::Ps(args) => Box::pin(managed::ps::run(&client, args, run)).await,
        Command::Init(args) => Box::pin(init::run(args, run)).await,
        Command::Update(args) => Box::pin(update::run(&args, run)).await,
        Command::Uninstall(args) => Box::pin(uninstall::run(&args, run)).await,
        Command::Stop(args) => stop::run(&client, &state, &args, run).await,
        Command::Backup(args) => Box::pin(backup::backup(&client, &args, run)).await,
        Command::Takeover(args) => Box::pin(backup::takeover(&client, &args, run)).await,
        Command::Invite(args) => Box::pin(invite::invite(&client, &state, args, run)).await,
        Command::Join(args) => Box::pin(invite::join(&client, &home, &state, args, run)).await,
        Command::Add(args) => Box::pin(add::run(&client, &home, &state, &args, run)).await,
        Command::Connect(args) => Box::pin(connect::run(&client, args, run)).await,
        Command::CheckpointFork(args) => checkpoint_fork::run(&args, &state.store(), run),
        Command::Workspace(command) => workspace::run(&state, &command, run),
        // Keep the server state machines off the stack of ordinary CLI calls.
        // Only the selected server command pays for its pinned allocation.
        Command::Serve(ServeArgs { at_login: true, .. }) => {
            Box::pin(login::serve(&client, state, home, run)).await
        }
        Command::Serve(args) => Box::pin(serve(state, home, args, run)).await,
        Command::Gateway(args) => gateway::serve(client, args).await,
        Command::CodexRunner(args) => {
            no_json(run)?;
            Box::pin(codex_runner::run(args, &home)).await
        }
        Command::CodexHandoff(args) => {
            no_json(run)?;
            codex_handoff::run(args).await
        }
        Command::Node(command) => {
            let request = match node_request(command) {
                Ok(request) => request,
                Err((node, name)) => return names::rename(&state, node, &name, run),
            };
            let reply = ask(&client, &request, run.notes()).await?;
            answer(run, &reply, None)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Doctor { peer, job, model } => {
            diagnose(&client, &home, (peer, job), model.as_ref(), run).await
        }
        Command::Job(command) => job(&client, &state, &home, command, run).await,
        Command::Managed(managed::ManagedCommand::Branch(args)) => {
            managed::branch(&client, args, run).await
        }
        Command::Managed(managed::ManagedCommand::Permission(args)) => {
            managed::permission::run(&client, state.root(), args, run).await
        }
        Command::Managed(command) => {
            let reply = managed::run(&client, command, run).await?;
            answer(run, &reply, None)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Facade(command) => {
            let reply = managed::run_facade(&client, command, run).await?;
            answer(run, &reply, None)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Psf(command) => psf::run(command, run),
        Command::Skills(command) => skills::run(&home, &command, run),
        Command::Gc(args) => gc::run(&client, args, run).await,
        Command::Inspect(args) => audit::inspect(&client, args, run).await,
        Command::Audit(command) => audit::audit(&client, command, run).await,
    }
}

/// `fabric doctor`: this machine, or what a move to a peer would meet.
async fn diagnose(
    client: &Client,
    home: &Path,
    (peer, job): (Option<NodeId>, Option<JobId>),
    model: Option<&fabric_harness::ModelName>,
    run: &contract::Run,
) -> Result<ExitCode> {
    let request = Request::Doctor {
        peer,
        job,
        env: Some(ClientEnv::current()?),
    };
    let mut reply = ask(client, &request, run.notes()).await?;
    doctor::add_hints(&mut reply, home, model);
    // The node reports; a row or a path that would stop a move
    // still fails the command, as a preflight does. In words the
    // rows print first; under `--json` they are the failure's data.
    if let Reply::Doctor {
        report: DoctorReport::Compared { rows, carry, .. },
    } = &reply
        && let Some(message) = render::refused_move(rows, carry.as_ref())
    {
        let mut refused = Refused::local(RefusalKind::NeedsForce, "preflight", message);
        if run.modes.json {
            refused.data = Some(render::document(&reply, None));
        } else {
            answer(run, &reply, None)?;
        }
        return Err(refused.into());
    }
    answer(run, &reply, None)?;
    Ok(ExitCode::SUCCESS)
}

async fn serve(
    state: StateDir,
    home: PathBuf,
    args: ServeArgs,
    run: &contract::Run,
) -> Result<ExitCode> {
    let dial = match args.wire {
        Wire::Auto => DialOrder::QuicThenTcp,
        Wire::Quic => DialOrder::QuicOnly,
        Wire::TcpTls => DialOrder::TcpOnly,
    };
    // Read by `fabric init` after a stop. An endpoint from the environment
    // stays there.
    let saved = setup::Serve::new(args.listen, args.wire, args.otlp_endpoint.as_ref());
    let root = state.root().to_owned();
    let standby = args.standby_for.is_some();
    let otlp = match args.otlp_endpoint {
        Some(endpoint) => Some(endpoint),
        None => otlp_from_env(run)?,
    };
    let cfg = NodeConfig {
        state,
        home,
        listen: args.listen,
        dial,
        env: ToolEnv::current(),
        otlp,
    };
    let node = if let Some(expected) = args.standby_for {
        let standby = Standby::arm(cfg, expected)?;
        run.notes().print(&[format!(
            "standby armed for {expected}; waiting for the local daemon lock"
        )])?;
        standby.wait().await?
    } else {
        Node::start(cfg)?
    };
    // A standby's node must not come back as an ordinary one.
    let kept = if standby {
        setup::Serve::forget(&root)
    } else {
        saved.write(&root)
    };
    if let Err(error) = kept {
        run.notes().print(&[format!(
            "fabric init may not start this node the same way again: {error:#}"
        )])?;
    }
    login::forget_notice(&root);
    // The node runs until stopped, so its identity is context, on
    // standard error; under `--json` it is the one document.
    let listen = node.local_addr()?;
    if run.modes.json {
        contract::print_document(
            run.modes,
            &serde_json::json!({ "node": { "node": node.id().to_string(), "listen": listen.to_string() } }),
        )?;
    } else {
        run.notes().print(&[
            format!("node {}", node.id()),
            format!("listening on {listen}"),
        ])?;
    }
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::select! {
        ended = node.clone().run() => ended?,
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
        () = node.stop_requested() => {}
    }
    node.stopping().await;
    Ok(ExitCode::SUCCESS)
}

/// The endpoint `OTEL_EXPORTER_OTLP_ENDPOINT` names, as OpenTelemetry's
/// exporters read it. Unset or empty exports nothing; a value this node
/// cannot post to (an `https` URL) is said once on standard error and
/// exports nothing, so a variable set for other tools never stops a node.
fn otlp_from_env(run: &contract::Run) -> Result<Option<OtlpEndpoint>> {
    let Some(value) = std::env::var_os("OTEL_EXPORTER_OTLP_ENDPOINT") else {
        return Ok(None);
    };
    let Some(text) = value.to_str().filter(|t| !t.is_empty()) else {
        return Ok(None);
    };
    match text.parse::<OtlpEndpoint>() {
        Ok(endpoint) => Ok(Some(endpoint)),
        Err(e) => {
            run.notes().print(&[format!(
                "OTEL_EXPORTER_OTLP_ENDPOINT is not used: {e}; no spans are exported"
            )])?;
            Ok(None)
        }
    }
}

async fn job(
    client: &Client,
    state: &StateDir,
    home: &Path,
    command: JobCommand,
    run: &contract::Run,
) -> Result<ExitCode> {
    if let JobCommand::Import { psf } = &command {
        return psf::import(client, home, psf, run).await;
    }
    let (request, mode, yes) = job_request(command)?;
    let job = request_job(&request);
    let mut ahead = GuardAhead::default();
    let notes = if run.modes.json {
        Notes::Silent
    } else {
        mode.notes()
    };
    let reply = ask_watching(client, &request, notes, |event| {
        ahead.watch(home, event);
    })
    .await?;
    let (Reply::JobRun(plan) | Reply::JobResume(plan)) = reply else {
        answer(run, &reply, job)?;
        return Ok(ExitCode::SUCCESS);
    };
    // Only a run that may prompt asks; any other answers no, and the
    // refusal names `--yes`.
    let interactive = run.modes.interactive;
    let ask = move || {
        if interactive {
            ask_on_terminal()
        } else {
            Ok(false)
        }
    };
    let approval = Approval {
        record: state.job(plan.job).env_spec_ran(),
        yes,
        ask: &ask,
    };
    Box::pin(launch(state, home, client, &plan, (mode, ahead), &approval)).await
}

/// The resume guard's `--version`, started as soon as the node names the
/// session a launch continues (`session_to_continue`), so it runs while
/// the node finishes the plan and this command takes the tree lock and
/// checks the setup steps, instead of after (item 15 of
/// docs/evidence/perf-ab/README.md). The launch's adapter takes the answer
/// only when it asks the same binary in the same workspace with the same
/// environment, and only when no setup step ran in between, since a step
/// may install or switch the harness; otherwise the guard asks again.
#[derive(Default)]
struct GuardAhead(Option<(HarnessKind, VersionAhead)>);

impl GuardAhead {
    /// Starts the probe for the harness and root `event` names, once.
    fn watch(&mut self, home: &Path, event: &Event) {
        let Event::SessionToContinue { harness, root, .. } = event else {
            return;
        };
        if self.0.is_some() {
            return;
        }
        let Ok(env) = HarnessEnv::new(home, path_var(), HarnessConfig::default()) else {
            return;
        };
        let launch_env = environment();
        let started = match harness {
            HarnessKind::ClaudeCode => {
                ClaudeCode::new(env.home, env.path_var).ask_guard_ahead(root, &launch_env)
            }
            HarnessKind::Codex => {
                Codex::new(env.home, env.path_var).ask_guard_ahead(root, &launch_env)
            }
            // No resume guard asks ahead for these yet (docs/harness-adapters.md).
            HarnessKind::Acp { .. }
            | HarnessKind::OpenCode
            | HarnessKind::Pi
            | HarnessKind::GeminiCli
            | HarnessKind::CursorAgent => return,
        };
        // A probe that cannot start, as without the binary, is left to
        // the guard, which reports it in its own words.
        if let Ok(ahead) = started {
            self.0 = Some((harness.clone(), ahead));
        }
    }

    /// The probe, for a launch of `harness`.
    fn take_for(self, harness: &HarnessKind) -> Option<VersionAhead> {
        self.0
            .filter(|(asked, _)| asked == harness)
            .map(|(_, ahead)| ahead)
    }
}

/// The request a job command sends, how a harness it launches runs, and
/// whether `--yes` lets setup steps this node has not approved run without asking.
fn job_request(command: JobCommand) -> Result<(Request, Mode, bool)> {
    let env = || ClientEnv::current().map(Some);
    Ok(match command {
        JobCommand::New {
            repo,
            goal,
            harness,
        } => (
            Request::JobNew {
                repo: repository(&repo)?,
                goal,
                harness,
            },
            Mode::Interactive(None),
            false,
        ),
        JobCommand::Run {
            job,
            prompt,
            headless,
            yes,
            ignore_silent_peer,
        } => (
            Request::JobRun {
                job,
                env: env()?,
                ignore_silent_peer,
            },
            Mode::new(prompt, headless)?,
            yes,
        ),
        JobCommand::Suspend { job } => (
            Request::JobSuspend { job, env: env()? },
            Mode::Interactive(None),
            false,
        ),
        JobCommand::Resume {
            job,
            on,
            harness,
            prompt,
            headless,
            force,
            yes,
            ignore_silent_peer,
        } => (
            Request::JobResume {
                job,
                on,
                harness,
                force,
                env: env()?,
                ignore_silent_peer,
            },
            Mode::new(prompt, headless)?,
            yes,
        ),
        JobCommand::Move { job, to, force } => (
            Request::JobMove {
                job,
                to,
                force,
                env: env()?,
            },
            Mode::Interactive(None),
            false,
        ),
        JobCommand::Steal { job, force, reason } => (
            Request::JobSteal { job, reason, force },
            Mode::Interactive(None),
            false,
        ),
        JobCommand::Status { job } => (Request::JobStatus { job }, Mode::Interactive(None), false),
        JobCommand::Ls => (Request::JobList, Mode::Interactive(None), false),
        JobCommand::Log { job } => (Request::JobLog { job }, Mode::Interactive(None), false),
        JobCommand::Approve { job, note } => (
            Request::JobDecide {
                job,
                decision: Decision::Approve,
                note,
            },
            Mode::Interactive(None),
            false,
        ),
        JobCommand::Reject { job, note } => (
            Request::JobDecide {
                job,
                decision: Decision::Reject,
                note,
            },
            Mode::Interactive(None),
            false,
        ),
        JobCommand::Repair { job } => (Request::JobRepair { job }, Mode::Interactive(None), false),
        JobCommand::Import { .. } => bail!("job import runs without a node request"),
        JobCommand::Export { job, path, psf } => (
            export_request(job, path.as_deref(), psf.as_deref())?,
            Mode::Interactive(None),
            false,
        ),
    })
}

/// The job a request names, for the identifier a changing command prints.
fn request_job(request: &Request) -> Option<JobId> {
    match request {
        Request::JobSuspend { job, .. }
        | Request::JobMove { job, .. }
        | Request::JobSteal { job, .. }
        | Request::JobDecide { job, .. }
        | Request::JobRepair { job }
        | Request::JobStatus { job }
        | Request::JobLog { job }
        | Request::JobExport { job, .. }
        | Request::JobExportPsf { job, .. } => Some(*job),
        _ => None,
    }
}

/// The repository `fabric job new` names, as the absolute path the client API carries.
fn repository(repo: &Path) -> Result<SystemPath> {
    system_path(repo).with_context(|| format!("repository {}", repo.display()))
}

/// `job export`: an orphan snapshot, or with `psf` a container at that path.
fn export_request(job: JobId, path: Option<&Path>, psf: Option<&Path>) -> Result<Request> {
    Ok(match psf {
        Some(dir) => Request::JobExportPsf {
            job,
            dir: new_system_path(dir)?,
        },
        None => Request::JobExport {
            job,
            path: path.map(system_path).transpose()?,
            env: Some(ClientEnv::current()?),
        },
    })
}

/// A path that does not exist yet, under its parent's physical path, as
/// the client API carries it.
fn new_system_path(path: &Path) -> Result<SystemPath> {
    let name = path
        .file_name()
        .ok_or_else(|| anyhow!("{} names no directory to create", path.display()))?;
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent = std::fs::canonicalize(parent).with_context(|| parent.display().to_string())?;
    let full = parent.join(name);
    full.to_str()
        .and_then(|text| SystemPath::parse(text).ok())
        .ok_or_else(|| {
            anyhow!(
                "{} is not a UTF-8 path, which the client API cannot carry",
                full.display()
            )
        })
}

/// `path`, resolved to its physical path, as the client API carries it.
fn system_path(path: &Path) -> Result<SystemPath> {
    let canonical = std::fs::canonicalize(path)?;
    canonical
        .to_str()
        .and_then(|text| SystemPath::parse(text).ok())
        .ok_or_else(|| {
            anyhow!(
                "{} is not a UTF-8 path, which the client API cannot carry",
                canonical.display()
            )
        })
}

/// How the harness runs: attached to this terminal, or for one turn without one.
#[derive(Debug)]
enum Mode {
    /// In this terminal, with the first message when there is one.
    Interactive(Option<String>),
    /// One turn without a terminal, started by this message (`--headless`).
    Headless(String),
}

impl Mode {
    fn new(prompt: Option<String>, headless: bool) -> Result<Self> {
        match (headless, prompt) {
            (false, prompt) => Ok(Mode::Interactive(prompt)),
            (true, Some(prompt)) => Ok(Mode::Headless(prompt)),
            (true, None) => bail!("--headless needs --prompt"),
        }
    }

    /// Where `fabric`'s own lines go in this mode: standard error, since
    /// standard output is the harness's in a terminal and the answer's
    /// in a headless turn.
    #[expect(
        clippy::unused_self,
        reason = "both modes print there today; the mode stays the place that says so"
    )]
    fn notes(&self) -> Notes {
        Notes::Stderr
    }
}

/// How long the output of a headless harness that exited is still read,
/// in all, for a process it started that holds its standard output open.
const DRAIN: Duration = Duration::from_secs(2);

/// Reads one line a headless harness printed into a report; true when it named a new session.
type ReadLine = fn(&mut TurnReport, &str) -> bool;

/// What reads the lines a headless run of `harness` prints; `None` for a
/// terminal run, and for an ACP agent, whose output its protocol client holds.
fn headless_reader(mode: &Mode, harness: &HarnessKind) -> Option<ReadLine> {
    match (mode, harness) {
        (Mode::Headless(_), HarnessKind::ClaudeCode) => Some(ClaudeCode::read_headless_line),
        (Mode::Headless(_), HarnessKind::Codex) => Some(Codex::read_headless_line),
        (Mode::Headless(_), HarnessKind::OpenCode) => Some(OpenCode::read_headless_line),
        (Mode::Headless(_), HarnessKind::Pi) => Some(Pi::read_headless_line),
        (Mode::Headless(_), HarnessKind::GeminiCli) => Some(GeminiCli::read_headless_line),
        (Mode::Headless(_), HarnessKind::CursorAgent) => Some(CursorAgent::read_headless_line),
        _ => None,
    }
}

/// Runs the plan's setup steps, launches the harness, registers it, and waits for it.
async fn launch(
    state: &StateDir,
    home: &Path,
    client: &Client,
    plan: &RunPlan,
    (mode, ahead): (Mode, GuardAhead),
    approval: &Approval<'_>,
) -> Result<ExitCode> {
    let notes = mode.notes();
    let read_line = headless_reader(&mode, &plan.harness);
    let (tree, setup_ran) = prepare(state, home, client, plan, notes, approval).await?;
    // A setup step may have installed or switched the harness, so the
    // guard asks it again rather than take an answer from before.
    let ahead = if setup_ran {
        None
    } else {
        ahead.take_for(&plan.harness)
    };
    let headless = matches!(mode, Mode::Headless(_));
    let env = environment();
    // Caught from before the harness starts: until the node records it, the
    // harness runs in a group of its own that nothing else supervises, so
    // a signal that ends this command must stop it first. A signal during
    // the setup steps still ends the command.
    let mut interrupts = Interrupts::new()?;
    let (adapter, how) = adapter_for(home, plan, (mode, ahead), notes, &env).await?;
    // The resume guard runs inside the launch, before the harness exists,
    // and can wait as long as a `--version` run; a signal then ends the
    // command with nothing started. An adapter whose launch is dropped
    // before it returns kills what it started, and a signal already caught
    // wins over a launch that would finish in the same poll.
    let mut running = tokio::select! {
        biased;
        signal = interrupts.next() => return Ok(interrupted_before_start(signal)),
        running = adapter.launch(&plan.root, how, &env) => running?,
    };
    let pid = running.pid();
    let said = settings_lines(&plan.harness, plan.session.as_ref(), running.settings());
    let registered = match notes.print(&said) {
        Ok(()) => tokio::select! {
            registered = register(client, plan, &mut running, notes) => registered,
            signal = interrupts.next() => {
                kill_pid_group(pid);
                return interrupted(signal, plan);
            }
        },
        Err(e) => Err(e),
    };
    drop(tree);
    if let Err(e) = registered {
        kill_group(&running);
        return Err(e);
    }
    // The node records the harness, which has not run yet: it gets the
    // terminal first when it is wired to it, then starts.
    let handed = if running.takes_terminal() {
        match terminal::hand_over(pid) {
            Ok(handed) => handed,
            Err(e) => {
                let error = anyhow!(
                    "the terminal could not be given to the harness ({e}), so it was stopped before it ran"
                );
                return Err(abandon(client, plan, &mut running, &mut interrupts, error).await);
            }
        }
    } else {
        None
    };
    if let Err(e) = running.release() {
        return Err(abandon(client, plan, &mut running, &mut interrupts, e.into()).await);
    }
    if let Some(feed) = running.take_turn() {
        let turn = AgentTurn {
            client,
            plan,
            notes,
            headless,
        };
        return turn.finish(&mut running, feed, &mut interrupts).await;
    }
    if let Some(read_line) = read_line {
        let turn = Turn {
            client,
            plan,
            notes,
            read_line,
        };
        let (report, status) = match turn.run(&mut running, &mut interrupts).await? {
            TurnEnd::Reaped { report, status } => (report, status),
            TurnEnd::Interrupted(signal) => return Ok(signal_exit(signal.as_raw())),
        };
        // The node hears of the exit before anything prints the turn, so a
        // script that reads the session line finds the harness no longer
        // recorded, and hears of it even when the answer cannot be printed,
        // as after the hang-up of the terminal that would have shown it.
        let code = exited(client, plan, pid, status, &mut interrupts).await?;
        print_turn(plan, &report)?;
        return Ok(code);
    }
    let status = if headless {
        // An agent run headless gets no signal of a terminal either, so
        // they are passed on to it until it is reaped and the node told.
        reap(&mut running, &mut interrupts).await?
    } else {
        tokio::select! {
            status = running.child_mut().wait() => status?,
            // The node supervises the harness now, so a signal ends this
            // command as it did before any was caught, and the harness runs on.
            signal = interrupts.next() => return Ok(signal_exit(signal.as_raw())),
        }
    };
    drop(handed);
    let code = exited(client, plan, pid, status, &mut interrupts).await?;
    if headless {
        print_turn(
            plan,
            &TurnReport {
                session: running.session().cloned(),
                ..TurnReport::default()
            },
        )?;
    }
    Ok(code)
}

/// Stops a recorded harness that cannot go on, reaps it and tells the node
/// it exited, so the node drops its record at once; returns `error`. A
/// signal stops the wait for the node, which finds the group gone at its
/// next look.
async fn abandon(
    client: &Client,
    plan: &RunPlan,
    running: &mut Running,
    interrupts: &mut Interrupts,
    error: anyhow::Error,
) -> anyhow::Error {
    kill_group(running);
    if let Err(e) = running.child_mut().wait().await {
        tracing::warn!(error = %e, "the stopped harness could not be reaped");
    }
    tokio::select! {
        told = client.harness_exited(plan.job, running.pid(), |_| {}) => {
            if let Err(e) = told {
                tracing::warn!(error = %e, "the node did not record that the stopped harness exited");
            }
        }
        _ = interrupts.next() => {}
    }
    error
}

/// The adapter for the plan's harness and how it launches it in `mode`.
async fn adapter_for(
    home: &Path,
    plan: &RunPlan,
    (mode, ahead): (Mode, Option<VersionAhead>),
    notes: Notes,
    env: &[(EnvVarName, String)],
) -> Result<(Box<dyn Harness>, Launch)> {
    let resume = plan.session.clone();
    let harness_env = HarnessEnv::new(home, path_var(), plan.harness_config.clone().into())?;
    let launch = match mode {
        Mode::Headless(prompt) => Launch::Headless { resume, prompt },
        Mode::Interactive(prompt) => Launch::Interactive {
            prompt: prompt.or_else(|| resume.is_none().then(|| plan.goal.clone())),
            resume,
        },
    };
    Ok(match &plan.harness {
        HarnessKind::ClaudeCode => {
            let mut claude =
                ClaudeCode::new(harness_env.home.clone(), harness_env.path_var.clone());
            if let Some(ahead) = ahead {
                claude = claude.with_guard_ahead(ahead);
            }
            let trust = claude.preseed_trust(&plan.root, env).await?;
            report_trust(&plan.root, &trust, notes)?;
            (Box::new(claude), launch)
        }
        HarnessKind::Codex => {
            let mut codex = Codex::new(harness_env.home.clone(), harness_env.path_var.clone())
                .with_known_writer(plan.known_writer.clone());
            if let Some(ahead) = ahead {
                codex = codex.with_guard_ahead(ahead);
            }
            (Box::new(codex), launch)
        }
        HarnessKind::Acp { program, args } => {
            let agent = acp_adapter(program, args, &harness_env)?;
            let launch = Launch::Headless {
                resume: launch.resume().cloned(),
                prompt: launch.prompt().unwrap_or("Continue.").to_owned(),
            };
            (Box::new(agent), launch)
        }
        HarnessKind::OpenCode => (
            Box::new(
                OpenCode::new(harness_env.home.clone(), harness_env.path_var.clone())
                    .with_known_writer(plan.known_writer.clone()),
            ),
            launch,
        ),
        HarnessKind::Pi => (
            Box::new(Pi::new(
                harness_env.home.clone(),
                harness_env.path_var.clone(),
            )),
            launch,
        ),
        HarnessKind::GeminiCli => (
            Box::new(
                GeminiCli::new(harness_env.home.clone(), harness_env.path_var.clone())
                    .with_known_writer(plan.known_writer.clone()),
            ),
            launch,
        ),
        HarnessKind::CursorAgent => (
            Box::new(CursorAgent::new(
                harness_env.home.clone(),
                harness_env.path_var.clone(),
            )),
            launch,
        ),
    })
}

/// What the CLI says once the harness has started: the session it
/// continues and the settings the launch carried, and one line for each
/// setting the session records that the launch left out, with why, so a
/// job never runs on another model or sandbox without the user being told
/// (gate finding F10).
fn settings_lines(
    harness: &HarnessKind,
    session: Option<&SessionId>,
    settings: &LaunchSettings,
) -> Vec<String> {
    let mut lines = Vec::new();
    match (session, settings_words(&settings.passed)) {
        (Some(session), Some(with)) => {
            lines.push(format!(
                "continuing {harness} session {session} with {with}"
            ));
        }
        (Some(session), None) => lines.push(format!("continuing {harness} session {session}")),
        (None, Some(with)) => lines.push(format!("{harness} runs with {with}")),
        (None, None) => {}
    }
    for left in &settings.not_carried {
        lines.push(format!(
            "{} {} is not carried ({}); {harness} uses its own setting",
            left.name, left.value, left.reason
        ));
    }
    lines
}

/// `model gpt-6-sol, effort xhigh (recorded in the session)`, with the
/// origin once when every setting shares it and after each one otherwise.
fn settings_words(passed: &[PassedSetting]) -> Option<String> {
    let first = passed.first()?;
    let shared = passed.iter().all(|p| p.origin == first.origin);
    let items: Vec<String> = passed
        .iter()
        .map(|p| {
            if shared {
                format!("{} {}", p.name, p.value)
            } else {
                format!("{} {} ({})", p.name, p.value, origin_words(p.origin))
            }
        })
        .collect();
    let words = items.join(", ");
    Some(if shared {
        format!("{words} ({})", origin_words(first.origin))
    } else {
        words
    })
}

fn origin_words(origin: Origin) -> &'static str {
    match origin {
        Origin::Session => "recorded in the session",
        Origin::Pinned => "pinned",
    }
}

/// Tells the node the harness started, so it records it and appends
/// `Resumed`, and prints what it answered. The caller kills the harness's
/// group on an error.
///
/// A harness not wired to the terminal starts as soon as the node says it
/// recorded it (`harness_recorded`), while the node writes the rest of the
/// registration: its start no longer waits for the whole answer, which
/// costs a few durable writes. One wired to the terminal waits for the
/// answer, since the terminal is handed to it only after that. A node that
/// does not send the event leaves the release to the caller, after the
/// answer, as before.
async fn register(
    client: &Client,
    plan: &RunPlan,
    running: &mut Running,
    notes: Notes,
) -> Result<()> {
    let mut printer = Printer::new(notes);
    let started = Started {
        session: running.session().cloned(),
        planned: plan.session.clone(),
        version: running.version().cloned(),
    };
    let pid = running.pid();
    let early = !running.takes_terminal();
    let registered = client
        .harness_started(launched(plan, pid), started, |event| {
            if early
                && let Event::HarnessRecorded { pid: recorded } = &event
                && *recorded == pid
                && let Err(e) = running.release()
            {
                // The release after the answer tries again and stops the
                // harness if it fails there too.
                tracing::warn!(error = %e, "the recorded harness could not be released at once");
            }
            printer.print(&event);
        })
        .await;
    if let Err(e) = printer.finish() {
        tracing::warn!(error = %e, "the node's events of the launch could not be printed");
    }
    match registered {
        // The harness runs and is recorded, so nothing may end the
        // supervision now: output that cannot be written, as when the
        // reader of a pipe went away, is reported and the wait goes on.
        Ok(registered) => {
            if let Err(e) = notes.print(&[render::registered(&registered)]) {
                tracing::warn!(error = %e, "the node's answer to the launch could not be printed");
            }
            Ok(())
        }
        Err(ClientError::Refused(refusal)) => {
            let mut refused = Refused::from_refusal(&refusal);
            refused.message = format!(
                "the node refused the launch, so the harness was stopped: {}",
                refusal.message()
            );
            Err(refused.into())
        }
        Err(e) => bail!("the node could not record the launch, so the harness was stopped: {e}"),
    }
}

/// The harness `pid` launched from `plan`, as the node registers it.
fn launched(plan: &RunPlan, pid: std::num::NonZeroU32) -> Launched {
    Launched {
        job: plan.job,
        epoch: plan.epoch,
        pid,
        harness: plan.harness.clone(),
    }
}

/// The signals that end this command: Ctrl-C, the hang-up of a closed
/// terminal or SSH session, and a termination.
///
/// The harness runs in a process group of its own and does not get them.
/// Until the node records it, one of them stops the harness and ends the
/// command. After that, a headless run passes them on to the harness until
/// it is reaped, so the turn ends and its end is recorded; an interactive
/// one ends the command and leaves the harness to the node.
struct Interrupts {
    interrupt: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    /// How many were passed on to the harness.
    passed: u32,
}

impl Interrupts {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            hangup: signal(SignalKind::hangup())?,
            terminate: signal(SignalKind::terminate())?,
            passed: 0,
        })
    }

    /// The next one to arrive.
    async fn next(&mut self) -> rustix::process::Signal {
        use rustix::process::Signal;
        tokio::select! {
            Some(()) = self.interrupt.recv() => Signal::INT,
            Some(()) = self.hangup.recv() => Signal::HUP,
            Some(()) = self.terminate.recv() => Signal::TERM,
            else => std::future::pending().await,
        }
    }

    /// Passes `signal` on to the harness's group `pgid`; from the second
    /// signal on, kills the group, so a harness that ignores the first
    /// cannot keep the command from ending.
    fn pass_on(&mut self, pgid: std::num::NonZeroU32, signal: rustix::process::Signal) {
        self.passed += 1;
        if self.passed > 1 {
            send_to_group(pgid, rustix::process::Signal::KILL);
        } else {
            send_to_group(pgid, signal);
        }
    }
}

/// Ends a launch that `signal` cut before the node answered its harness's
/// registration; the caller stopped the harness, which ran, if at all,
/// only after the node recorded it.
fn interrupted(signal: rustix::process::Signal, plan: &RunPlan) -> Result<ExitCode> {
    let number = signal.as_raw();
    writeln!(
        std::io::stderr(),
        "interrupted by signal {number} before the node answered the harness's registration, so the harness was stopped; `fabric job status {}` shows what the node holds",
        plan.job
    )?;
    Ok(signal_exit(number))
}

/// Ends a launch that `signal` cut before the harness started, as while
/// the resume guard asks the harness its version: nothing was started, or
/// what the launch had begun was stopped when it was dropped, before any
/// turn. The terminal may be gone, as after a hang-up; the exit code still
/// says what ended the command.
fn interrupted_before_start(signal: rustix::process::Signal) -> ExitCode {
    let _ = writeln!(
        std::io::stderr(),
        "interrupted before the harness started; no turn ran"
    );
    signal_exit(signal.as_raw())
}

/// The exit code of a command ended by the signal numbered `number`.
fn signal_exit(number: i32) -> ExitCode {
    ExitCode::from(u8::try_from(128 + number).unwrap_or(u8::MAX))
}

/// How the reading of a headless turn ended.
#[derive(Debug)]
enum TurnEnd {
    /// The harness was reaped, and the node answered for every session it named.
    Reaped {
        report: TurnReport,
        status: std::process::ExitStatus,
    },
    /// The harness was reaped, and this signal came while the node
    /// recorded a session it named; the command ends with it.
    Interrupted(rustix::process::Signal),
}

/// A headless turn being read: where to tell the node about a session,
/// and how to read the harness's output.
struct Turn<'a> {
    client: &'a Client,
    plan: &'a RunPlan,
    notes: Notes,
    read_line: ReadLine,
}

impl Turn<'_> {
    /// Reads the turn to its end. The harness's standard error goes to this
    /// command's, copied to its end before this returns; its standard
    /// output is read line by line into a report.
    /// A session it names that the node does not hold yet goes to a
    /// recorder task at once, so a suspend during the turn captures it,
    /// while this loop keeps reaping the harness, which a suspend waits
    /// for. A signal `fabric` gets is passed on to the harness's group
    /// until the harness is reaped, and one that comes while the node
    /// records the last session gives up waiting for it and ends the turn
    /// with it, so the command exits as interrupted.
    async fn run(&self, running: &mut Running, interrupts: &mut Interrupts) -> Result<TurnEnd> {
        let pid = running.pid();
        let child = running.child_mut();
        let Some(stdout) = child.stdout.take() else {
            kill_group(running);
            bail!("the headless harness has no standard output, so it was stopped");
        };
        let copied = child.stderr.take().map(|mut stderr| {
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut stderr, &mut tokio::io::stderr()).await;
            })
        });
        let sessions = Arc::new(NamedSessions::default());
        let recorder = tokio::spawn(record_sessions(
            self.client.clone(),
            self.plan.clone(),
            pid,
            Arc::clone(&sessions),
            self.notes,
        ));
        let mut report = TurnReport {
            session: running.session().cloned(),
            ..TurnReport::default()
        };
        let mut lines = Lines::new(stdout, MAX_LINE);
        let mut status = None;
        let mut drained_by = None;
        loop {
            let read = if let Some(deadline) = drained_by {
                match tokio::time::timeout_at(deadline, lines.next()).await {
                    Ok(read) => read,
                    Err(_) => break,
                }
            } else {
                tokio::select! {
                    read = lines.next() => read,
                    exit = running.child_mut().wait() => {
                        status = Some(exit?);
                        drained_by = Some(tokio::time::Instant::now() + DRAIN);
                        continue;
                    }
                    signal = interrupts.next() => {
                        interrupts.pass_on(pid, signal);
                        continue;
                    }
                }
            };
            let line = match read {
                Ok(Some(Line::Whole(line))) => line,
                Ok(Some(Line::TooLong)) => {
                    tracing::warn!(
                        "the harness printed a line longer than {MAX_LINE} bytes; it was not read"
                    );
                    continue;
                }
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!(error = %e, "the harness's output could not be read to its end");
                    break;
                }
            };
            if (self.read_line)(&mut report, &String::from_utf8_lossy(&line))
                && let Some(session) = report.session.clone()
            {
                sessions.push(session);
            }
        }
        sessions.close();
        // The harness closed its output and may still run.
        let status = match status {
            Some(status) => status,
            None => reap(running, interrupts).await?,
        };
        // The harness's diagnostics are copied to their end before the
        // command can exit, which would drop the copy with what it had not
        // written yet; a process it started that holds its standard error
        // open is waited for as long as one that holds its output.
        let drained_by = drained_by.unwrap_or_else(|| tokio::time::Instant::now() + DRAIN);
        if let Some(mut copied) = copied
            && tokio::time::timeout_at(drained_by, &mut copied)
                .await
                .is_err()
        {
            copied.abort();
        }
        if let Some(signal) = recorded(recorder, self.plan, interrupts).await? {
            return Ok(TurnEnd::Interrupted(signal));
        }
        Ok(TurnEnd::Reaped { report, status })
    }
}

/// Waits for the recorder of the sessions a harness named; a signal stops
/// the wait, says so, and is returned, so the command ends with it.
async fn recorded(
    mut recorder: tokio::task::JoinHandle<()>,
    plan: &RunPlan,
    interrupts: &mut Interrupts,
) -> Result<Option<rustix::process::Signal>> {
    tokio::select! {
        ended = &mut recorder => {
            if let Err(e) = ended {
                tracing::warn!(error = %e, "the session recorder ended early");
            }
            Ok(None)
        }
        signal = interrupts.next() => {
            recorder.abort();
            writeln!(
                std::io::stderr(),
                "interrupted by signal {} while the node recorded the session; `fabric job status {}` shows what it holds",
                signal.as_raw(),
                plan.job
            )?;
            Ok(Some(signal))
        }
    }
}

/// The turn of an ACP agent being read: its standard output is the
/// protocol, so the adapter's driver says what the turn did on the
/// handle's feed (`Running::take_turn`) instead.
struct AgentTurn<'a> {
    client: &'a Client,
    plan: &'a RunPlan,
    notes: Notes,
    /// True for `--headless`: a signal is passed on to the agent until it
    /// is reaped. Otherwise a signal ends the command and leaves the agent
    /// to the node, as for an interactive harness.
    headless: bool,
}

impl AgentTurn<'_> {
    /// Reads the turn and reaps the agent (`run`), tells the node it
    /// exited, prints the turn, and returns the command's exit code.
    async fn finish(
        &self,
        running: &mut Running,
        feed: TurnFeed,
        interrupts: &mut Interrupts,
    ) -> Result<ExitCode> {
        let (report, status) = match self.run(running, feed, interrupts).await? {
            TurnEnd::Reaped { report, status } => (report, status),
            TurnEnd::Interrupted(signal) => return Ok(signal_exit(signal.as_raw())),
        };
        let code = exited(self.client, self.plan, running.pid(), status, interrupts).await?;
        // The agent serves the protocol and exits 0 when its stdin
        // closes, whatever became of the turn, so the turn says whether
        // the run failed, and so does an answer that could not be printed,
        // as after its reader went away. An agent stopped by a signal
        // keeps the signal's code.
        let printed = print_turn(self.plan, &report);
        if let Err(e) = &printed {
            tracing::warn!(error = %e, "the agent's turn could not be printed");
        }
        Ok(
            if status.success() && (report.failure.is_some() || printed.is_err()) {
                ExitCode::FAILURE
            } else {
                code
            },
        )
    }

    /// Reads the feed and reaps the agent, both to their end. A new
    /// session the agent opens once it runs goes to a recorder task at
    /// once, so a suspend during the turn captures it; the feed's end
    /// gives the answer and any failure. The feed is read for at most
    /// `DRAIN` after the agent exited, as a headless harness's output is.
    async fn run(
        &self,
        running: &mut Running,
        mut feed: TurnFeed,
        interrupts: &mut Interrupts,
    ) -> Result<TurnEnd> {
        let pid = running.pid();
        let sessions = Arc::new(NamedSessions::default());
        let recorder = tokio::spawn(record_sessions(
            self.client.clone(),
            self.plan.clone(),
            pid,
            Arc::clone(&sessions),
            self.notes,
        ));
        let mut report = TurnReport {
            session: running.session().cloned(),
            ..TurnReport::default()
        };
        let mut status = None;
        let mut reading = true;
        let mut drained_by = None;
        while reading || status.is_none() {
            tokio::select! {
                event = feed.next(), if reading => match event {
                    Some(TurnEvent::Session(session)) => {
                        if report.session.as_ref() != Some(&session) {
                            report.session = Some(session.clone());
                            sessions.push(session);
                        }
                    }
                    Some(TurnEvent::Activity(_)) => {}
                    Some(TurnEvent::Ended(ended)) => {
                        report.answer = ended.answer;
                        report.answer_left_out = ended.answer_left_out;
                        report.failure = ended.failure;
                    }
                    None => reading = false,
                },
                exit = running.child_mut().wait(), if status.is_none() => {
                    status = Some(exit?);
                    drained_by = Some(tokio::time::Instant::now() + DRAIN);
                }
                () = sleep_until(drained_by), if reading && drained_by.is_some() => {
                    tracing::warn!("the agent's turn did not end within {DRAIN:?} of its exit");
                    reading = false;
                }
                signal = interrupts.next() => {
                    if self.headless {
                        interrupts.pass_on(pid, signal);
                    } else {
                        recorder.abort();
                        return Ok(TurnEnd::Interrupted(signal));
                    }
                }
            }
        }
        sessions.close();
        // The loop ends only once the agent was reaped.
        let status = match status {
            Some(status) => status,
            None => reap(running, interrupts).await?,
        };
        if let Some(signal) = recorded(recorder, self.plan, interrupts).await? {
            return Ok(TurnEnd::Interrupted(signal));
        }
        Ok(TurnEnd::Reaped { report, status })
    }
}

/// Sleeps until `deadline`, or for ever when there is none.
async fn sleep_until(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Waits for a headless harness to exit, passing each signal this command
/// gets on to its group, as `Interrupts::pass_on` does.
async fn reap(
    running: &mut Running,
    interrupts: &mut Interrupts,
) -> std::io::Result<std::process::ExitStatus> {
    let pid = running.pid();
    loop {
        tokio::select! {
            exit = running.child_mut().wait() => return exit,
            signal = interrupts.next() => interrupts.pass_on(pid, signal),
        }
    }
}

/// Sends `signal` to the process group `pgid`, which is gone if it has exited.
fn send_to_group(pgid: std::num::NonZeroU32, signal: rustix::process::Signal) {
    let group = i32::try_from(pgid.get())
        .ok()
        .and_then(rustix::process::Pid::from_raw);
    if let Some(group) = group
        && let Err(e) = rustix::process::kill_process_group(group, signal)
        && e != rustix::io::Errno::SRCH
    {
        tracing::warn!(error = %e, ?signal, "the signal could not be passed on to the harness");
    }
}

/// Asks the node to record each session the harness names, in order, for
/// the harness `pid`. A refusal is a warning, because the turn runs on.
async fn record_sessions(
    client: Client,
    plan: RunPlan,
    pid: std::num::NonZeroU32,
    named: Arc<NamedSessions>,
    notes: Notes,
) {
    while let Some(session) = named.next().await {
        let mut printer = Printer::new(notes);
        let recorded = client
            .harness_session(launched(&plan, pid), session.clone(), |event| {
                printer.print(&event);
            })
            .await;
        let missed = match recorded {
            Ok(recorded) => {
                let _ = notes.print(&[render::session_recorded(&recorded)]);
                continue;
            }
            Err(ClientError::Refused(refusal)) => refusal.message().to_owned(),
            Err(e) => e.to_string(),
        };
        let _ = Notes::Stderr.print(&[format!(
            "warning: the node did not record {} session {session} ({missed}); job {} keeps the session the node holds, or, for a new Codex thread, the one its next capture finds in the workspace",
            plan.harness, plan.job
        )]);
    }
}

/// How many sessions a turn may have named and the node not yet been
/// asked to record. A harness names one or two in a turn; past this many,
/// the oldest waiting one is dropped, since the node keeps only the newest
/// session a harness named, so memory stays bounded whatever the harness
/// prints.
const SESSION_QUEUE: usize = 16;

/// The sessions a harness named, in order, for the task that asks the node
/// to record them: at most `SESSION_QUEUE` wait, the newest kept.
#[derive(Debug, Default)]
struct NamedSessions {
    waiting: std::sync::Mutex<NamedQueue>,
    changed: tokio::sync::Notify,
}

#[derive(Debug, Default)]
struct NamedQueue {
    sessions: std::collections::VecDeque<SessionId>,
    closed: bool,
}

impl NamedSessions {
    fn queue(&self) -> std::sync::MutexGuard<'_, NamedQueue> {
        self.waiting
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Queues `session`, dropping the oldest waiting one when the queue is full.
    fn push(&self, session: SessionId) {
        {
            let mut queue = self.queue();
            if queue.sessions.len() == SESSION_QUEUE
                && let Some(dropped) = queue.sessions.pop_front()
            {
                tracing::warn!(%dropped, "a named session was dropped for a newer one");
            }
            queue.sessions.push_back(session);
        }
        self.changed.notify_one();
    }

    /// Says no session follows; the reader still gets those that wait.
    fn close(&self) {
        self.queue().closed = true;
        self.changed.notify_one();
    }

    /// The next waiting session, or `None` once closed and empty.
    async fn next(&self) -> Option<SessionId> {
        loop {
            {
                let mut queue = self.queue();
                if let Some(session) = queue.sessions.pop_front() {
                    return Some(session);
                }
                if queue.closed {
                    return None;
                }
            }
            self.changed.notified().await;
        }
    }
}

/// The longest line of a headless harness's output that is read, in
/// bytes: a line holds the turn's answer, and one longer is skipped, so a
/// harness that prints without a line break cannot grow the command's
/// memory without bound. The ACP client reads lines of the same length.
const MAX_LINE: usize = 16 * 1024 * 1024;

/// One line of a headless harness's output.
#[derive(Debug, PartialEq, Eq)]
enum Line {
    /// The line, without its line break.
    Whole(Vec<u8>),
    /// A line longer than the bound, read past and dropped.
    TooLong,
}

/// Reads a harness's output line by line, holding at most `max` bytes of
/// one line. Cancel safe: a `next` dropped before it returns loses nothing,
/// since a line read so far is kept here.
struct Lines<R> {
    reader: BufReader<R>,
    line: Vec<u8>,
    too_long: bool,
    max: usize,
}

impl<R: tokio::io::AsyncRead + Unpin> Lines<R> {
    fn new(reader: R, max: usize) -> Self {
        Self {
            reader: BufReader::new(reader),
            line: Vec::new(),
            too_long: false,
            max,
        }
    }

    /// The next line, the last one without a line break included, or
    /// `None` at the end of the output.
    async fn next(&mut self) -> std::io::Result<Option<Line>> {
        loop {
            let chunk = self.reader.fill_buf().await?;
            if chunk.is_empty() {
                return Ok(if self.too_long {
                    self.too_long = false;
                    Some(Line::TooLong)
                } else if self.line.is_empty() {
                    None
                } else {
                    Some(Line::Whole(std::mem::take(&mut self.line)))
                });
            }
            let (part, ends) = match chunk.iter().position(|&b| b == b'\n') {
                Some(at) => (&chunk[..at], Some(at + 1)),
                None => (chunk, None),
            };
            if !self.too_long {
                if self.line.len() + part.len() > self.max {
                    self.too_long = true;
                    self.line = Vec::new();
                } else {
                    self.line.extend_from_slice(part);
                }
            }
            let used = ends.unwrap_or(chunk.len());
            self.reader.consume(used);
            if ends.is_some() {
                return Ok(Some(if std::mem::take(&mut self.too_long) {
                    Line::TooLong
                } else {
                    Line::Whole(std::mem::take(&mut self.line))
                }));
            }
        }
    }
}

/// Prints what a headless turn reported: the answer on standard output,
/// as the harness wrote it, then a line naming the session; a failure, a
/// missing answer, an answer cut short and a missing session on standard
/// error.
fn print_turn(plan: &RunPlan, report: &TurnReport) -> Result<()> {
    let harness = &plan.harness;
    if let Some(failure) = &report.failure {
        Notes::Stderr.print(&[format!("the turn failed: {failure}")])?;
    }
    if let Some(answer) = &report.answer {
        writeln!(std::io::stdout(), "{answer}")?;
    } else if report.failure.is_none() {
        Notes::Stderr.print(&[format!("warning: {harness} printed no answer")])?;
    }
    if report.answer_left_out > 0 {
        Notes::Stderr.print(&[format!(
            "warning: {harness}'s answer ran past {} bytes; the {} bytes after them were left out",
            fabric_harness::MAX_ANSWER,
            report.answer_left_out
        )])?;
    }
    match (&report.session, &plan.session) {
        (Some(session), Some(planned)) if session != planned => Notes::Stderr.print(&[format!(
            "warning: {harness} continued in session {session}, not in {planned}"
        )])?,
        (None, _) => Notes::Stderr.print(&[format!("warning: {harness} named no session")])?,
        _ => {}
    }
    if let Some(session) = &report.session {
        Notes::Stdout.print(&[format!("{harness} session {session}")])?;
    }
    Ok(())
}

/// Takes the tree lock and runs the setup steps, once the plan is known
/// to hold and the user approved them, and returns the lock and whether
/// any step ran.
async fn prepare(
    state: &StateDir,
    home: &Path,
    client: &Client,
    plan: &RunPlan,
    notes: Notes,
    approval: &Approval<'_>,
) -> Result<(TreeLock, bool)> {
    // The node captures and restores the harness's state under its home;
    // a harness launched under another would keep its session elsewhere.
    if plan.home != home {
        bail!(
            "the node runs with home {} and this command with home {}, so the harness would keep its session where the node never captures it; run the command with HOME={}",
            plan.home.display(),
            home.display(),
            plan.home.display()
        );
    }
    let tree = lock_tree(state, &plan.root)?;
    // Another launch may have registered its harness and let the lock go
    // since the plan was made; the node says so before any setup step
    // writes to the tree.
    let mut printer = Printer::new(notes);
    let checked = client
        .launch_check(plan, |event| printer.print(&event))
        .await;
    printer.finish()?;
    checked.map_err(Refused::from_client)?;
    let ran = materialize(&tree, &plan.root, notes, approval)?;
    Ok((tree, ran))
}

/// Tells the node the harness exited and picks the exit code: the harness's
/// own, or 128 plus the signal that stopped it, with a line saying why,
/// which names a signal `interrupts` passed on to the harness.
///
/// The node answers once it holds the job, which a suspend or a move of it
/// can keep for minutes, so a signal ends the wait as it ends the command
/// at any other point; the node finds the group gone at its next look.
async fn exited(
    client: &Client,
    plan: &RunPlan,
    pid: std::num::NonZeroU32,
    status: std::process::ExitStatus,
    interrupts: &mut Interrupts,
) -> Result<ExitCode> {
    let told = tokio::select! {
        told = client.harness_exited(plan.job, pid, |_| {}) => told,
        signal = interrupts.next() => {
            let number = signal.as_raw();
            writeln!(
                std::io::stderr(),
                "interrupted by signal {number} while telling the node the harness exited; `fabric job status {}` shows what it holds",
                plan.job
            )?;
            return Ok(signal_exit(number));
        }
    };
    let missed = match told {
        Ok(()) => None,
        Err(ClientError::Refused(refusal)) => Some(refusal.message().to_owned()),
        Err(e) => Some(e.to_string()),
    };
    if let Some(reason) = missed {
        Notes::Stderr.print(&[format!(
            "warning: the node did not record that the harness exited ({reason}); `fabric job status {}` shows what it holds",
            plan.job
        )])?;
    }
    if let Some(signal) = status.signal() {
        if interrupts.passed > 0 {
            writeln!(
                std::io::stderr(),
                "the harness ended on signal {signal}, after fabric passed a signal on to it"
            )?;
        } else {
            writeln!(
                std::io::stderr(),
                "the harness was stopped by signal {signal}; the node stops it when the job is suspended, moves away or is stolen. Run `fabric job status {}` to see why",
                plan.job
            )?;
        }
        return Ok(signal_exit(signal));
    }
    Ok(match status.code() {
        Some(0) => ExitCode::SUCCESS,
        Some(code) => ExitCode::from(u8::try_from(code).unwrap_or(1)),
        None => ExitCode::FAILURE,
    })
}

/// Takes the lock over the tree at `root` that setup steps and the launch run under.
///
/// The caller holds the lock until the node has answered the harness's
/// registration, so a second `run` or `resume` of the same workspace
/// refuses with the lock's path from the setup steps until the first
/// harness is recorded, and the node's own check refuses it after that.
fn lock_tree(state: &StateDir, root: &Path) -> Result<TreeLock> {
    TreeLock::acquire(&state.tree_locks(), root).map_err(|e| match e {
        // Another run or resume of this workspace is starting its harness:
        // the same state as a harness that runs, so the same exit code.
        MaterializeError::TreeBusy { .. } => anyhow::Error::new(Refused::local(
            RefusalKind::JobState,
            "workspace_busy",
            e.to_string(),
        )),
        e => e.into(),
    })
}

/// Runs the setup steps a restored workspace needs on this node (ADR 0007),
/// printing each, under `lock`, once `approval` lets them run; true when
/// any ran.
fn materialize(
    lock: &TreeLock,
    root: &Path,
    notes: Notes,
    approval: &Approval<'_>,
) -> Result<bool> {
    let detected = fabric_env::detect::detect(root, &[])?;
    let plan = fabric_env::materialize::plan(&detected, lock, &NodeEnv::current())?;
    if plan.is_noop() {
        // A declared variable is required even when no step runs, so a
        // warm node refuses the launch a cold node would (ADR 0007).
        plan.ready()?;
        return Ok(false);
    }
    let mut lines = Vec::new();
    for cache in plan.caches() {
        lines.push(format!(
            "cache {}: {}",
            cache.path,
            health_words(&cache.health)
        ));
    }
    for step in plan.steps() {
        let step = step.step();
        let args: Vec<&str> = step.args.iter().map(SetupArg::as_str).collect();
        lines.push(format!("setup: {} {}", step.program, args.join(" ")));
    }
    notes.print(&lines)?;
    // Programs and variables are checked first, so the user is never asked
    // about steps that cannot run here.
    let ready = plan.ready()?;
    let inputs = detected.inputs_digest().to_hex();
    approval.approve(detected.spec().id()?, &inputs)?;
    ready.execute(lock)?;
    Ok(true)
}

/// Whether the setup steps of an environment spec may run (ADR 0007).
///
/// A restored workspace brings its spec, and with it the programs its
/// steps run, from wherever it was last edited, an agent's edit of
/// `.fabric/env.toml` included. It brings the files those programs read
/// too: a lockfile, `package.json`'s scripts or `.pnpmfile.cjs` name code
/// an install runs, and change without changing the spec's id. So before
/// this node runs the steps of a spec, or of the same spec over other
/// install inputs, than it last ran for the job, the user approves them,
/// by answering at the terminal or with `--yes`. A spec this node only
/// captured still asks: the agent may have written it during the run.
/// The node removes the record when it restores a snapshot another node
/// captured, since the steps also run files no digest covers, such as a
/// script a declared step names, and the agent may have edited them there.
struct Approval<'a> {
    /// Where the spec id and install inputs this node last ran for the job are kept.
    record: PathBuf,
    /// `--yes`: run a new spec's steps without asking.
    yes: bool,
    /// Asks the user about the steps printed above; false when no one can answer.
    ask: &'a dyn Fn() -> Result<bool>,
}

impl Approval<'_> {
    /// Lets the steps of `spec` run over the install inputs whose digest is
    /// `inputs`, in hex, or refuses, and records the pair once approved so
    /// the next launch of the same does not ask again.
    fn approve(&self, spec: EnvSpecId, inputs: &str) -> Result<()> {
        let id = spec.to_string();
        let approved = format!("{id} {inputs}");
        let ran = std::fs::read_to_string(&self.record).ok();
        if ran.as_deref().map(str::trim) == Some(approved.as_str()) {
            return Ok(());
        }
        if !self.yes && !(self.ask)()? {
            return Err(Refused::local(
                RefusalKind::NeedsForce,
                "confirmation_required",
                format!(
                    "the setup steps above come from environment spec {id}, which this node has not run for the job over these lockfiles and install configuration, or not since the workspace came from another node, and were not approved; read them and what changed, then run the command again with --yes"
                ),
            )
            .into());
        }
        // The record sits in the job's directory, where a harness running
        // as this user can plant a link at a temporary's name; the durable
        // write never writes through one.
        fabricd::durable::write_atomic(&self.record, format!("{approved}\n").as_bytes())
            .with_context(|| format!("recording the approved spec in {}", self.record.display()))?;
        Ok(())
    }
}

/// Asks at the terminal whether to run the setup steps printed above; with
/// no terminal on standard input, the answer is no.
fn ask_on_terminal() -> Result<bool> {
    let stdin = std::io::stdin();
    if !rustix::termios::isatty(&stdin) {
        return Ok(false);
    }
    let mut stderr = std::io::stderr();
    write!(
        stderr,
        "this node has not approved these setup steps for the job as its workspace now is; run them? [y/N] "
    )?;
    stderr.flush()?;
    let mut answer = String::new();
    stdin.read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes" | "Yes" | "YES"))
}

/// A cache's state before the setup steps run, in words.
fn health_words(health: &CacheHealth) -> &'static str {
    match health {
        CacheHealth::Healthy => "present and complete",
        CacheHealth::Missing => "missing",
        CacheHealth::NotADirectory => "not a directory",
        CacheHealth::Empty => "empty",
        CacheHealth::Incomplete => "left unfinished by an earlier install",
        CacheHealth::Stale => "installed from other lockfiles than the workspace has now",
    }
}

/// Says where Claude's trust in `root` came from: nothing when its key
/// was already set, the key when Fabric wrote it, and a one-line warning
/// when Fabric left it alone, because then Claude either asks in its own
/// dialog or skips it and ignores the workspace's project settings.
fn report_trust(root: &Path, outcome: &TrustOutcome, notes: Notes) -> Result<()> {
    match outcome {
        TrustOutcome::AlreadyTrusted { .. } => {}
        TrustOutcome::Written { key } => {
            notes.print(&[format!("trusted {}", key.display())])?;
        }
        TrustOutcome::Inherited { by, reason } => Notes::Stderr.print(&[format!(
            "warning: Fabric did not trust {} ({}); Claude trusts it through {}, so it skips its trust dialog and ignores the workspace's project settings",
            root.display(),
            left_reason(reason),
            by.display()
        )])?,
        TrustOutcome::LeftToClaude { reason } => Notes::Stderr.print(&[format!(
            "warning: Fabric did not trust {} ({}); Claude asks in its own trust dialog",
            root.display(),
            left_reason(reason)
        )])?,
    }
    Ok(())
}

fn left_reason(reason: &LeftReason) -> String {
    match reason {
        LeftReason::ClaudeRunning { pids } => {
            let pids: Vec<String> = pids.iter().map(|pid| pid.to_string()).collect();
            format!("claude runs as pid {}", pids.join(", "))
        }
        LeftReason::NoConfig { path } => format!("{} does not exist yet", path.display()),
        LeftReason::ConfigIsSymlink { path } => format!("{} is a symlink", path.display()),
    }
}

/// The user's environment as the harness gets it: every variable with a valid name and a UTF-8 value.
fn environment() -> Vec<(EnvVarName, String)> {
    std::env::vars_os()
        .filter_map(|(name, value)| {
            let name = EnvVarName::parse(name.to_str()?).ok()?;
            Some((name, value.into_string().ok()?))
        })
        .collect()
}

fn kill_group(running: &Running) {
    kill_pid_group(running.pid());
}

/// Kills the process group `pid` leads, as `kill_group` does for a handle.
fn kill_pid_group(pid: std::num::NonZeroU32) {
    if let Some(group) = i32::try_from(pid.get())
        .ok()
        .and_then(rustix::process::Pid::from_raw)
    {
        let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    }
}

#[cfg(test)]
mod tests {
    use fabric_harness::{NotCarried, SettingName};

    use super::*;

    /// A headless harness's output is read a line at a time with at most
    /// `max` bytes of one line held: a line past it is read through and
    /// dropped, the lines after it still read, and the last line without
    /// a line break comes out whole (M2-22). A read cut short, as the turn's
    /// loop cuts one when the harness exits, keeps what it read.
    #[tokio::test]
    async fn a_line_past_the_bound_is_dropped_without_holding_it() {
        use tokio::io::AsyncWriteExt;
        let (mut harness, output) = tokio::io::duplex(1 << 16);
        let mut lines = Lines::new(output, 64);
        let writer = tokio::spawn(async move {
            harness.write_all(b"first\n").await.unwrap();
            harness.write_all(&vec![b'x'; 1 << 20]).await.unwrap();
            harness
        });
        assert_eq!(
            lines.next().await.unwrap(),
            Some(Line::Whole(b"first".to_vec()))
        );
        // A megabyte with no line break yet: the read waits, holding none
        // of it, until the writer is done and the pipe drained.
        let mut drained = false;
        while !drained {
            drained = writer.is_finished();
            let waited = tokio::time::timeout(Duration::from_millis(50), lines.next()).await;
            assert!(waited.is_err(), "{waited:?}");
        }
        let mut harness = writer.await.unwrap();
        assert!(lines.too_long);
        assert!(
            lines.line.capacity() <= 64,
            "{} bytes held",
            lines.line.capacity()
        );
        harness.write_all(b"\nsecond\n\nlast").await.unwrap();
        drop(harness);
        let mut read = Vec::new();
        while let Some(line) = lines.next().await.unwrap() {
            read.push(line);
        }
        assert_eq!(
            read,
            vec![
                Line::TooLong,
                Line::Whole(b"second".to_vec()),
                Line::Whole(Vec::new()),
                Line::Whole(b"last".to_vec()),
            ]
        );
        let mut endless = Lines::new(&[b'y'; 4096][..], 64);
        assert_eq!(endless.next().await.unwrap(), Some(Line::TooLong));
        assert_eq!(endless.next().await.unwrap(), None);
    }

    /// The sessions a harness names wait for the recorder in order, at most
    /// `SESSION_QUEUE` of them, the newest kept; a closed queue still hands
    /// out what waits, then ends (M2-22).
    #[tokio::test]
    async fn named_sessions_wait_in_order_and_in_bounds() {
        let named = NamedSessions::default();
        let session = |n: usize| SessionId::parse(&format!("session-{n}")).unwrap();
        for n in 0..1000 {
            named.push(session(n));
        }
        assert_eq!(named.queue().sessions.len(), SESSION_QUEUE);
        named.close();
        let mut out = Vec::new();
        while let Some(next) = named.next().await {
            out.push(next);
        }
        let newest: Vec<SessionId> = (1000 - SESSION_QUEUE..1000).map(session).collect();
        assert_eq!(out, newest);

        let named = Arc::new(NamedSessions::default());
        let reader = tokio::spawn({
            let named = Arc::clone(&named);
            async move {
                let mut out = Vec::new();
                while let Some(next) = named.next().await {
                    out.push(next);
                }
                out
            }
        });
        named.push(session(1));
        tokio::task::yield_now().await;
        named.push(session(2));
        named.close();
        assert_eq!(reader.await.unwrap(), vec![session(1), session(2)]);
    }

    #[test]
    fn daemon_requests_use_the_calling_thread_and_launches_keep_workers() {
        use tokio::runtime::RuntimeFlavor;

        let runtime = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).unwrap();
            runtime_for(&cli.command).unwrap()
        };
        for args in [&["fabric", "job", "ls"][..], &["fabric", "node", "id"][..]] {
            assert_eq!(
                runtime(args).handle().runtime_flavor(),
                RuntimeFlavor::CurrentThread
            );
        }
        let launch = runtime(&["fabric", "job", "run", "01M5EBB2BWY97N3YEKD6CDN2EM"]);
        assert_eq!(launch.handle().runtime_flavor(), RuntimeFlavor::MultiThread);
        assert_eq!(launch.handle().metrics().num_workers(), CLIENT_WORKERS);
        let default = tokio::runtime::Runtime::new().unwrap();
        assert_eq!(
            runtime(&["fabric", "serve"])
                .handle()
                .metrics()
                .num_workers(),
            default.handle().metrics().num_workers()
        );
    }

    /// The signal tests send a signal to this whole process, which every
    /// handler installed in it gets, so they run one at a time.
    static SIGNALS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// A private directory with a short path under `/tmp`, where a control
    /// socket's path fits.
    fn socket_dir() -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix("fsig")
            .tempdir_in("/tmp")
            .unwrap();
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        dir
    }

    /// A node at `socket` that takes every request and never answers one.
    fn silent_node(socket: &Path) -> tokio::task::JoinHandle<()> {
        let listener = tokio::net::UnixListener::bind(socket).unwrap();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        })
    }

    /// A plan for a Codex job rooted in `dir`, with no session to continue.
    fn codex_plan(dir: &Path) -> RunPlan {
        RunPlan {
            job: "01M5EBB2BWY97N3YEKD6CDN2EM".parse().unwrap(),
            epoch: fabric_core::id::Epoch::FIRST,
            head: fabric_core::id::RecordHash::of(b"a head"),
            root: dir.join("work"),
            harness: HarnessKind::Codex,
            session: None,
            known_writer: None,
            goal: "goal".to_owned(),
            harness_config: fabric_client::api::HarnessConfig::default(),
            home: dir.to_owned(),
        }
    }

    /// Launches a fake `codex` headless for `plan` and releases it; under
    /// `exec` it runs `script`. It is written by a short `sh`, so this
    /// process never holds it open for writing while another test forks.
    async fn headless_codex(plan: &RunPlan, script: &str) -> Running {
        let bin = plan.home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&plan.root).unwrap();
        let fake = format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'codex-cli 0.155.1'; exit 0; fi\n{script}"
        );
        let mut writer = std::process::Command::new("/bin/sh")
            .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
            .arg(bin.join("codex"))
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        writer
            .stdin
            .take()
            .unwrap()
            .write_all(fake.as_bytes())
            .unwrap();
        assert!(writer.wait().unwrap().success());
        let harness_env = HarnessEnv::new(
            &plan.home,
            bin.into_os_string(),
            plan.harness_config.clone().into(),
        )
        .unwrap();
        let env = [(
            EnvVarName::parse("PATH").unwrap(),
            "/usr/bin:/bin".to_owned(),
        )];
        let launch = Launch::Headless {
            resume: None,
            prompt: "a turn".to_owned(),
        };
        let mut running = Codex::new(harness_env.home, harness_env.path_var)
            .launch(&plan.root, launch, &env)
            .await
            .unwrap();
        running.release().unwrap();
        running
    }

    /// A headless turn names its session, which goes to the node, and the
    /// harness exits. A signal while the node has not answered yet, as
    /// while a suspend holds the job, must end the command with that signal:
    /// the user asked it to stop, and a turn that went on to print and exit
    /// 0 would hide that (Codex review, 2026-10-22).
    #[tokio::test]
    async fn a_signal_while_the_node_records_the_session_ends_the_turn_with_it() {
        use std::time::Duration;

        let _one = SIGNALS.lock().await;
        let dir = socket_dir();
        let socket = dir.path().join("fabric.sock");
        let _node = silent_node(&socket);
        let plan = codex_plan(dir.path());
        let gone = dir.path().join("gone");
        let mut running = headless_codex(
            &plan,
            &format!(
                "echo '{{\"type\":\"thread.started\",\"thread_id\":\"019f233e-bb33-7342-85fa-f2d33b14368a\"}}'\ntouch '{}'\n",
                gone.display()
            ),
        )
        .await;
        let mut interrupts = Interrupts::new().unwrap();
        tokio::spawn(async move {
            while !gone.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // The harness exits right after; the turn is then waiting on the node.
            tokio::time::sleep(Duration::from_millis(300)).await;
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::HUP)
                .unwrap();
        });
        let client = Client::new(&socket);
        let turn = Turn {
            client: &client,
            plan: &plan,
            notes: Notes::Stderr,
            read_line: Codex::read_headless_line,
        };
        let ended = tokio::time::timeout(
            Duration::from_secs(10),
            turn.run(&mut running, &mut interrupts),
        )
        .await
        .expect("the signal did not end the wait for the node")
        .unwrap();
        assert!(
            matches!(ended, TurnEnd::Interrupted(signal) if signal == rustix::process::Signal::HUP),
            "{ended:?}"
        );
    }

    /// An approval for a launch that must not get as far as asking.
    fn unasked(dir: &Path) -> Approval<'static> {
        Approval {
            record: dir.join("env-spec-ran"),
            yes: false,
            ask: &|| panic!("the launch asked to run setup steps"),
        }
    }

    /// A workspace whose `.fabric/env.toml` declares one step, `mkdir`
    /// with `args`, and no cache, so the step runs at every launch.
    fn workspace_with_step(dir: &Path, args: &str) -> PathBuf {
        let root = dir.join("work");
        std::fs::create_dir_all(root.join(".fabric")).unwrap();
        std::fs::write(
            root.join(".fabric/env.toml"),
            format!("[[setup]]\nprogram = \"mkdir\"\nargs = [{args}]\n"),
        )
        .unwrap();
        root
    }

    /// A restored workspace can bring setup steps this node has never
    /// run, written into `.fabric/env.toml` on another node, by an agent
    /// for one. They must not run before the user approves them; with no
    /// one at a terminal to ask, the launch stops before any step runs.
    #[test]
    fn a_spec_this_node_has_not_run_does_not_run_unapproved() {
        let dir = tempfile::tempdir().unwrap();
        let root = workspace_with_step(dir.path(), "\"-p\", \"ran\"");
        let state =
            StateDir::resolve(Some(dir.path().join("state").as_os_str()), dir.path()).unwrap();
        let lock = lock_tree(&state, &root).unwrap();
        let no = || Ok(false);
        let approval = Approval {
            record: dir.path().join("env-spec-ran"),
            yes: false,
            ask: &no,
        };
        let Err(error) = materialize(&lock, &root, Notes::Stdout, &approval) else {
            panic!("the steps ran unapproved");
        };
        assert!(
            matches!(
                error.downcast_ref::<Refused>(),
                Some(Refused {
                    refusal: RefusalKind::NeedsForce,
                    ..
                })
            ),
            "{error:#}"
        );
        assert!(!root.join("ran").exists(), "a step ran");
    }

    /// An approval holds for the spec it was given for: the same steps run
    /// again without asking, and steps that changed since ask again.
    #[test]
    fn an_approval_holds_for_its_spec_only() {
        let dir = tempfile::tempdir().unwrap();
        let root = workspace_with_step(dir.path(), "\"-p\", \"ran\"");
        let state =
            StateDir::resolve(Some(dir.path().join("state").as_os_str()), dir.path()).unwrap();
        let lock = lock_tree(&state, &root).unwrap();
        let record = dir.path().join("env-spec-ran");
        let yes = || Ok(true);
        let approval = |ask| Approval {
            record: record.clone(),
            yes: false,
            ask,
        };
        materialize(&lock, &root, Notes::Stdout, &approval(&yes)).unwrap();
        assert!(root.join("ran").is_dir());
        std::fs::remove_dir(root.join("ran")).unwrap();
        materialize(&lock, &root, Notes::Stdout, &unasked(dir.path())).unwrap();
        assert!(root.join("ran").is_dir());
        std::fs::write(
            root.join(".fabric/env.toml"),
            "[[setup]]\nprogram = \"mkdir\"\nargs = [\"-p\", \"other\"]\n",
        )
        .unwrap();
        let no = || Ok(false);
        assert!(materialize(&lock, &root, Notes::Stdout, &approval(&no)).is_err());
        assert!(
            !root.join("other").exists(),
            "a changed step ran unapproved"
        );
    }

    /// The record of an approval sits in the job's directory, where a
    /// harness running as this user can plant a link at the name a
    /// temporary takes. Recording the approval must not write through the
    /// link to the file it names, nor rename the link into the record's
    /// place (Codex review of #8, issue #23).
    #[test]
    fn an_approval_is_not_written_through_a_link_at_a_temporary_name() {
        let dir = tempfile::tempdir().unwrap();
        let victim = dir.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        // The name the record was once written through, and the one the
        // durable write takes now.
        for temp in [
            "env-spec-ran.tmp".to_owned(),
            format!("env-spec-ran.{}.tmp", std::process::id()),
        ] {
            std::os::unix::fs::symlink(&victim, dir.path().join(temp)).unwrap();
        }
        let record = dir.path().join("env-spec-ran");
        let approval = Approval {
            record: record.clone(),
            yes: true,
            ask: &|| panic!("an approval with --yes asked"),
        };
        let spec = EnvSpecId::from_bytes([7; 32]);
        approval.approve(spec, "inputs").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        assert!(
            !std::fs::symlink_metadata(&record)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link took the record's place"
        );
        assert_eq!(
            std::fs::read_to_string(&record).unwrap(),
            format!("{spec} inputs\n")
        );
    }

    /// An approval holds for the install inputs it was given with too. A
    /// lockfile or a manager's configuration names code the install runs,
    /// and can change while the spec, which holds only the commands, keeps
    /// its id; once one changed and the step that reads it is due, the
    /// launch asks again.
    #[test]
    fn a_changed_install_input_asks_again() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        std::fs::create_dir_all(root.join(".fabric")).unwrap();
        std::fs::write(root.join("go.mod"), "module example.com/m\n").unwrap();
        std::fs::write(
            root.join(".fabric/env.toml"),
            "[[cache]]\npath = \"out\"\nclass = \"build\"\n\n[[setup]]\nprogram = \"sh\"\nargs = [\"-c\", \"echo ran >> ran.log; mkdir -p out; echo x > out/f\"]\n",
        )
        .unwrap();
        let state =
            StateDir::resolve(Some(dir.path().join("state").as_os_str()), dir.path()).unwrap();
        let lock = lock_tree(&state, &root).unwrap();
        let approval = |ask| Approval {
            record: dir.path().join("env-spec-ran"),
            yes: false,
            ask,
        };
        let yes = || Ok(true);
        materialize(&lock, &root, Notes::Stdout, &approval(&yes)).unwrap();
        materialize(&lock, &root, Notes::Stdout, &unasked(dir.path())).unwrap();
        std::fs::write(
            root.join("go.mod"),
            "module example.com/m\n\nrequire example.com/x v1.0.0\n",
        )
        .unwrap();
        let no = || Ok(false);
        assert!(materialize(&lock, &root, Notes::Stdout, &approval(&no)).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("ran.log")).unwrap(),
            "ran\n",
            "the step ran again unapproved"
        );
    }

    /// With every cache whole no step runs, and the declared variable must
    /// still stop the launch.
    #[test]
    fn a_missing_declared_variable_stops_a_launch_with_no_setup_step() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("work");
        std::fs::create_dir_all(root.join(".fabric")).unwrap();
        std::fs::write(
            root.join(".fabric/env.toml"),
            "env = [\"FABRIC_TEST_VARIABLE_NO_ONE_SETS\"]\n",
        )
        .unwrap();
        let state =
            StateDir::resolve(Some(dir.path().join("state").as_os_str()), dir.path()).unwrap();
        let lock = lock_tree(&state, &root).unwrap();
        let Err(error) = materialize(&lock, &root, Notes::Stdout, &unasked(dir.path())) else {
            panic!("the launch went ahead");
        };
        let error = error.to_string();
        assert!(
            error.contains("FABRIC_TEST_VARIABLE_NO_ONE_SETS"),
            "{error}"
        );
    }

    fn passed(name: SettingName, value: &str, origin: Origin) -> PassedSetting {
        PassedSetting {
            name,
            value: value.to_owned(),
            origin,
        }
    }

    /// The continuing line names the carried settings and where they came
    /// from, and each setting left out gets a line saying why. A resume
    /// that carries nothing still says which session it continues, since
    /// the node no longer prints a continuing line of its own.
    #[test]
    fn the_report_names_what_was_carried_and_what_was_not() {
        let session = SessionId::parse("019f233e-bb33-7342-85fa-f2d33b14368a").unwrap();
        let settings = LaunchSettings {
            passed: vec![
                passed(SettingName::Model, "gpt-6-sol", Origin::Session),
                passed(SettingName::Effort, "xhigh", Origin::Session),
            ],
            not_carried: vec![NotCarried {
                name: SettingName::Sandbox,
                value: "danger-full-access".to_owned(),
                reason: "Fabric never passes full access, ADR 0006".to_owned(),
            }],
        };
        assert_eq!(
            settings_lines(&HarnessKind::Codex, Some(&session), &settings),
            [
                "continuing codex session 019f233e-bb33-7342-85fa-f2d33b14368a with model gpt-6-sol, effort xhigh (recorded in the session)",
                "sandbox danger-full-access is not carried (Fabric never passes full access, ADR 0006); codex uses its own setting",
            ]
        );
        let mixed = LaunchSettings {
            passed: vec![
                passed(SettingName::Model, "o3", Origin::Pinned),
                passed(SettingName::Effort, "xhigh", Origin::Session),
            ],
            not_carried: Vec::new(),
        };
        assert_eq!(
            settings_lines(&HarnessKind::Codex, None, &mixed),
            ["codex runs with model o3 (pinned), effort xhigh (recorded in the session)"]
        );
        assert!(settings_lines(&HarnessKind::Codex, None, &LaunchSettings::default()).is_empty());
        let nothing_carried = LaunchSettings {
            passed: Vec::new(),
            not_carried: vec![NotCarried {
                name: SettingName::Model,
                value: "claude-fable-5 or claude-opus-4-8".to_owned(),
                reason: "the session has transcripts under several project keys".to_owned(),
            }],
        };
        assert_eq!(
            settings_lines(&HarnessKind::ClaudeCode, Some(&session), &nothing_carried),
            [
                "continuing claude-code session 019f233e-bb33-7342-85fa-f2d33b14368a",
                "model claude-fable-5 or claude-opus-4-8 is not carried (the session has transcripts under several project keys); claude-code uses its own setting",
            ]
        );
    }

    /// The node captures and restores harness state under its own home.
    /// A CLI whose `HOME` resolves elsewhere, with the same `FABRIC_HOME`,
    /// would launch the harness against its home, and the session would
    /// sit where no suspend looks; the launch is refused before setup.
    #[tokio::test]
    async fn a_launch_under_another_home_than_the_nodes_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mine = dir.path().join("mine");
        let state = StateDir::resolve(Some(dir.path().join("state").as_os_str()), &mine).unwrap();
        let plan = RunPlan {
            job: "01M5EBB2BWY97N3YEKD6CDN2EM".parse().unwrap(),
            epoch: fabric_core::id::Epoch::FIRST,
            head: fabric_core::id::RecordHash::of(b"a head"),
            root: dir.path().join("work"),
            harness: HarnessKind::Codex,
            session: None,
            known_writer: None,
            goal: "goal".to_owned(),
            harness_config: fabric_client::api::HarnessConfig::default(),
            home: dir.path().join("the-nodes"),
        };
        let Err(error) = launch(
            &state,
            &mine,
            &client(&state),
            &plan,
            (Mode::Interactive(None), GuardAhead::default()),
            &unasked(dir.path()),
        )
        .await
        else {
            panic!("the launch went ahead");
        };
        let error = format!("{error:#}");
        assert!(
            error.contains("the-nodes") && error.contains("mine"),
            "{error}"
        );
    }

    /// A plan can be overtaken between the node's answer and the tree lock:
    /// another launch can register its harness and let the lock go. The
    /// launch must ask the node again under the lock, before any setup step
    /// writes to the tree. With no node to ask, it stops there, before the
    /// declared variable it lacks is even looked at.
    #[tokio::test]
    async fn a_launch_asks_the_node_again_before_any_setup_step() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("work");
        std::fs::create_dir_all(root.join(".fabric")).unwrap();
        std::fs::write(
            root.join(".fabric/env.toml"),
            "env = [\"FABRIC_TEST_VARIABLE_NO_ONE_SETS\"]\n",
        )
        .unwrap();
        let state_dir = dir.path().join("state");
        std::fs::create_dir(&state_dir).unwrap();
        std::fs::set_permissions(&state_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let state = StateDir::resolve(Some(state_dir.as_os_str()), &home).unwrap();
        let plan = RunPlan {
            job: "01M5EBB2BWY97N3YEKD6CDN2EM".parse().unwrap(),
            epoch: fabric_core::id::Epoch::FIRST,
            head: fabric_core::id::RecordHash::of(b"a head"),
            root,
            harness: HarnessKind::Codex,
            session: None,
            known_writer: None,
            goal: "goal".to_owned(),
            harness_config: fabric_client::api::HarnessConfig::default(),
            home: home.clone(),
        };
        let Err(error) = launch(
            &state,
            &home,
            &client(&state),
            &plan,
            (Mode::Interactive(None), GuardAhead::default()),
            &unasked(dir.path()),
        )
        .await
        else {
            panic!("the launch went ahead");
        };
        assert!(
            matches!(
                error.downcast_ref::<ClientError>(),
                Some(ClientError::NoDaemon { .. })
            ),
            "{error:#}"
        );
    }

    /// Once the harness exits, the command tells the node, which can wait
    /// on the job through a suspend or a move for minutes, or not answer
    /// at all. A signal must still end the command then: the handlers the
    /// launch installed replaced the default action for the whole process,
    /// so nothing else would.
    #[tokio::test]
    async fn a_signal_ends_the_wait_for_the_node_after_the_harness_exited() {
        use std::os::unix::process::ExitStatusExt;
        use std::time::Duration;

        let _one = SIGNALS.lock().await;
        let dir = socket_dir();
        let socket = dir.path().join("fabric.sock");
        let _node = silent_node(&socket);
        let mut interrupts = Interrupts::new().unwrap();
        tokio::spawn(async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            rustix::process::kill_process(rustix::process::getpid(), rustix::process::Signal::HUP)
                .unwrap();
        });
        let plan = codex_plan(dir.path());
        let pid = std::num::NonZeroU32::new(std::process::id()).unwrap();
        let status = std::process::ExitStatus::from_raw(0);
        let client = Client::new(&socket);
        let told = exited(&client, &plan, pid, status, &mut interrupts);
        let code = tokio::time::timeout(Duration::from_secs(10), told)
            .await
            .expect("the signal did not end the wait")
            .unwrap();
        assert_eq!(code, signal_exit(rustix::process::Signal::HUP.as_raw()));
    }
}
