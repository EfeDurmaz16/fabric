//! Start a fresh loopback node or inspect the one already running.
use std::ffi::OsString;
use std::io::{ErrorKind, Write};
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use fabric_client::api::{DoctorReport, Fact, NodeIdentity, RefusalKind};
use fabric_client::{Client, ClientError};
use fabricd::paths::StateDir;
use serde_json::json;
use tokio::time::{sleep, timeout};

use crate::login::{self, Toggle};
use crate::setup::{self, AGENTS, Serve};
use crate::{Notes, Refused, client, contract, home, next, state_dir};

#[derive(clap::Args, Debug)]
pub(crate) struct Args {
    /// Set up this agent and use it for new jobs. Without it, init finds the installed ones.
    #[arg(long, value_parser = AGENTS)]
    harness: Option<String>,
    /// Start a stopped node even when it has unfinished jobs, which can use your model account.
    #[arg(long, conflicts_with = "check")]
    resume: bool,
    /// Check an existing daemon without starting one.
    #[arg(long)]
    pub(crate) check: bool,
    /// Also start the node each time you log in, or stop doing that with `off`.
    #[arg(long, value_enum, value_name = "on|off", num_args = 0..=1, default_missing_value = "on", hide_possible_values = true, conflicts_with = "check")]
    at_login: Option<Toggle>,
    /// Validate a pinned Linux worker image spec without starting a node.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["check", "harness", "resume", "at_login"])]
    image_spec: Option<PathBuf>,
    /// Write a new Docker build context. No image is built or published.
    #[arg(long, value_name = "DIR", requires = "image_spec")]
    image_output: Option<PathBuf>,
}

fn fresh(root: &Path) -> Result<bool> {
    match std::fs::read_dir(root) {
        Ok(mut entries) => Ok(entries.next().transpose()?.is_none()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Where agents install themselves for one user. The node looks here last,
/// so an agent installed later is found without a restart.
const USER_BINS: [&str; 5] = [
    ".local/bin",
    ".claude/local",
    ".bun/bin",
    ".npm-global/bin",
    ".volta/bin",
];

pub(crate) fn node_path(home: &Path) -> Result<OsString> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path).collect();
    for dir in USER_BINS.map(|dir| home.join(dir)) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    Ok(std::env::join_paths(dirs)?)
}

fn launch(home: &Path, args: &[String]) -> Result<Child> {
    // Do not pin the repository as the daemon's working directory or keep
    // the terminal and the caller's pipes open. The daemon owns its lock.
    Command::new(std::env::current_exe()?)
        .args(args)
        .current_dir(home)
        .env("PATH", node_path(home)?)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("start local Fabric node")
}

/// How to start the node here: as it last ran, or on loopback the first time.
fn start_args(state: &StateDir, resume: bool) -> Result<Vec<String>> {
    if fresh(state.root())? {
        return Ok(["serve", "--listen", "127.0.0.1:0"]
            .map(str::to_owned)
            .into());
    }
    let saved = Serve::read(state.root())?.context(
        "An earlier Fabric set this node up and did not save its settings. Start it once with its original fabric serve settings. After that, fabric init can start it.",
    )?;
    if !resume {
        refuse_unfinished(state)?;
    }
    Ok(saved.args())
}

/// Refuses a start that can run waiting jobs, because those cost money.
pub(crate) fn refuse_unfinished(state: &StateDir) -> Result<()> {
    let unfinished = fabricd::unfinished_jobs(state)
            .context("Cannot tell whether this node has unfinished jobs. To start it anyway, run fabric init --resume")?;
    if unfinished > 0 {
        let jobs = if unfinished == 1 { "job" } else { "jobs" };
        let mut refusal = Refused::local(
            RefusalKind::Failed,
            "unfinished_jobs",
            format!(
                "This node stopped with {unfinished} unfinished {jobs}. Starting it can run that work and use your model account. To go on, run fabric init --resume."
            ),
        );
        refusal.data = Some(json!({ "unfinished": unfinished }));
        return Err(refusal.into());
    }
    Ok(())
}

/// The port the node was told to use, when another program holds it.
pub(crate) fn taken_port(args: &[String]) -> Option<u16> {
    let at = args.iter().position(|arg| arg == "--listen")?;
    let listen: SocketAddr = args.get(at + 1)?.parse().ok()?;
    let error = std::net::TcpListener::bind(listen).err()?;
    (error.kind() == ErrorKind::AddrInUse).then_some(listen.port())
}

pub(crate) fn port_taken(port: u16) -> String {
    format!(
        "Another program on this machine uses port {port}, where this node listens for its paired machines. Stop that program and run fabric init again. To move the node, start it with fabric serve --listen 0.0.0.0:PORT, then run fabric invite and join again from each machine."
    )
}

async fn ready(client: &Client, child: &mut Child, args: &[String]) -> Result<NodeIdentity> {
    loop {
        if let Ok(identity) = client.node_id(|_| {}).await {
            return Ok(identity);
        }
        if let Some(status) = child.try_wait()? {
            if let Some(port) = taken_port(args) {
                bail!(port_taken(port));
            }
            bail!(
                "Local node exited ({status}). Run fabric {} to see why.",
                args.join(" ")
            );
        }
        sleep(Duration::from_millis(50)).await;
    }
}

fn product(harness: &str) -> &'static str {
    if harness == "claude" {
        "Claude Code"
    } else {
        "Codex"
    }
}

fn missing(facts: &[Fact], harness: &str) -> Option<(&'static str, String)> {
    let get = |name: &str| {
        facts
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.value.as_str())
    };
    let name = product(harness);
    if get(&format!("{harness}.version")).is_none_or(|v| v.trim().is_empty()) {
        return Some((
            "harness_missing",
            format!("Install {name}, then run fabric init again."),
        ));
    }
    if get(&format!("{harness}.login")) != Some("yes") {
        let login = if harness == "claude" {
            "claude auth login"
        } else {
            "codex login"
        };
        return Some((
            "login_required",
            format!("Sign in to {name} with {login}, then run fabric init again."),
        ));
    }
    None
}

/// The wanted agents that are ready, or why none is.
fn agents(
    facts: &[Fact],
    wanted: Option<&str>,
) -> Result<Vec<&'static str>, (&'static str, String)> {
    let checked: Vec<_> = AGENTS
        .into_iter()
        .filter(|name| wanted.is_none_or(|wanted| wanted == *name))
        .map(|name| (name, missing(facts, name)))
        .collect();
    let ready: Vec<_> = checked
        .iter()
        .filter(|(_, problem)| problem.is_none())
        .map(|(name, _)| *name)
        .collect();
    if !ready.is_empty() {
        return Ok(ready);
    }
    // One that only needs a login is closer to ready than one to install.
    let mut problems: Vec<_> = checked
        .into_iter()
        .filter_map(|(_, problem)| problem)
        .collect();
    if let Some(at) = problems
        .iter()
        .position(|(reason, _)| *reason == "login_required")
    {
        return Err(problems.swap_remove(at));
    }
    match problems.pop() {
        Some(problem) if wanted.is_some() => Err(problem),
        _ => Err((
            "harness_missing",
            "Install Claude Code or Codex, then run fabric init again.".to_owned(),
        )),
    }
}

/// Whether this shell finds an agent the running node did not.
fn shell_finds(wanted: Option<&str>) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|dir| dir.is_absolute())
        .flat_map(|dir| {
            AGENTS
                .into_iter()
                .filter(move |name| wanted.is_none_or(|wanted| wanted == *name))
                .map(move |name| dir.join(name))
        })
        .find(|file| {
            file.metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

fn image(spec: &Path, output: Option<&Path>, run: &contract::Run) -> Result<ExitCode> {
    // Use the recipe shipped with this binary. Never import code from the workspace.
    let mut child = Command::new("python3");
    child
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .args([
            "-I",
            "-B",
            "-c",
            include_str!("../../../scripts/fleet_image.py"),
        ]);
    if let Some(directory) = output {
        child.arg("--output").arg(directory);
    }
    let result = child
        .arg("--")
        .arg(spec)
        .stdin(Stdio::null())
        .output()
        .context("run Python 3 to validate the worker image")?;
    if !result.status.success() {
        let stderr = String::from_utf8_lossy(&result.stderr);
        let diagnostic: String = stderr
            .lines()
            .last()
            .unwrap_or("invalid input")
            .chars()
            .filter(|ch| !ch.is_control())
            .take(160)
            .collect();
        bail!("Worker image preparation failed. {diagnostic}");
    }
    let report: serde_json::Value = serde_json::from_slice(&result.stdout)?;
    if run.modes.json {
        contract::print_document(run.modes, &report)?;
    } else {
        crate::Notes::Stdout.print(&[report["fingerprint"]
            .as_str()
            .context("missing fingerprint")?])?;
        if let Some(directory) = output {
            crate::Notes::Stderr
                .print(&[format!("Docker context written to {}", directory.display())])?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// The node of this machine, started if none runs, and the process this call started.
pub(crate) async fn local_node(
    client: &Client,
    home: &Path,
    state: &StateDir,
    resume: bool,
) -> Result<(NodeIdentity, Option<u32>)> {
    match client.node_id(|_| {}).await {
        Ok(identity) => Ok((identity, None)),
        Err(ClientError::NoDaemon { source, .. })
            if matches!(
                source.kind(),
                ErrorKind::NotFound | ErrorKind::ConnectionRefused
            ) =>
        {
            let serve = start_args(state, resume)?;
            let mut child = launch(home, &serve)?;
            let identity = timeout(Duration::from_secs(15), ready(client, &mut child, &serve))
                .await
                .with_context(|| format!("Timed out waiting for the local node (PID {}). Check fabric node id before retrying.", child.id()))??;
            let pid = child.try_wait()?.is_none().then(|| child.id());
            Ok((identity, pid))
        }
        Err(error) => Err(Refused::from_client(error)),
    }
}

/// The wanted agents that are ready on the running node, or why none is.
pub(crate) async fn ready_agents(
    client: &Client,
    wanted: Option<&str>,
    started: bool,
) -> Result<Result<Vec<&'static str>, (&'static str, String)>> {
    // Ask about the actual daemon environment. Passing ClientEnv would
    // replace the tools a previously running worker resolves.
    let DoctorReport::Facts { facts } = client
        .doctor(None, None, None, |_| {})
        .await
        .map_err(Refused::from_client)?
    else {
        bail!("Expected local doctor facts");
    };
    let mut found = agents(&facts, wanted);
    if let Err((reason, fix)) = &mut found
        && *reason == "harness_missing"
        && !started
        && let Some(found) = shell_finds(wanted)
    {
        *fix = format!(
            "This shell finds {}, but the node started without that directory. Run fabric stop, then fabric init.",
            found.display()
        );
    }
    Ok(found)
}

/// The agent new jobs use: an earlier choice while that agent still works.
pub(crate) fn chosen(state: &StateDir, ready: &[&'static str]) -> &'static str {
    let kept = setup::agent(state.root());
    ready
        .iter()
        .copied()
        .find(|name| *name == kept)
        .unwrap_or(ready[0])
}

/// Says which agents are ready and which one new jobs use.
pub(crate) fn agents_line(ready: &[&'static str], harness: &str) -> String {
    let which = match ready {
        [one] => format!("{} is", product(one)),
        _ => "Codex and Claude Code are".to_owned(),
    };
    format!(
        "{which} installed and signed in. New jobs use {}.",
        product(harness)
    )
}

pub(crate) async fn run(args: Args, run: &contract::Run) -> Result<ExitCode> {
    if let Some(spec) = &args.image_spec {
        return image(spec, args.image_output.as_deref(), run);
    }
    let home = home()?;
    let state = state_dir(&home)?;
    // Turning it off is no reason to start a node.
    if args.at_login == Some(Toggle::Off) {
        let said = login::turn(&home, &state, Toggle::Off)?;
        if run.modes.json {
            contract::print_document(run.modes, &json!({ "at_login": null }))?;
        } else {
            Notes::Stdout.print(&said)?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    let client = client(&state);
    let (identity, pid) = if args.check {
        let running = client.node_id(|_| {}).await;
        (running.map_err(Refused::from_client)?, None)
    } else {
        local_node(&client, &home, &state, args.resume).await?
    };
    let node = identity.node.to_string();
    let listen = identity.listen.to_string();
    let wanted = args.harness.as_deref();
    let mut info = json!({"node":node, "name":identity.name, "listen":listen, "started":pid.is_some(), "pid":pid, "harness":wanted});
    let action = pid.map_or_else(
        || "Using running node".to_owned(),
        |pid| format!("Started node (PID {pid})"),
    );
    let ready = match ready_agents(&client, wanted, pid.is_some()).await? {
        Ok(ready) => ready,
        Err((reason, fix)) => {
            let mut refusal = Refused::local(
                RefusalKind::Failed,
                reason,
                format!("{action} at {listen}. {fix}"),
            );
            refusal.data = Some(info);
            return Err(refusal.into());
        }
    };
    let harness = chosen(&state, &ready);
    if !args.check {
        setup::save_agent(state.root(), harness)?;
    }
    info["harness"] = harness.into();
    info["agents"] = json!(ready);
    info["ready"] = true.into();
    let notes = match args.at_login {
        Some(to) => login::turn(&home, &state, to)?,
        None => login::broken(state.root()).into_iter().collect(),
    };
    info["at_login"] = json!(login::entry(state.root()));
    if run.modes.json {
        info["notes"] = json!(notes);
        next::print_document(run, info, Some(&next::preview_goal()))?;
    } else {
        writeln!(
            std::io::stdout().lock(),
            "{action} at {listen}\nNode: {node}{}\n{}",
            identity
                .name
                .map(|name| format!(" ({name})"))
                .unwrap_or_default(),
            agents_line(&ready, harness)
        )?;
        Notes::Stdout.print(&notes)?;
        next::note(run, &next::preview_goal())?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_tools_and_logins_give_distinct_safe_instructions() {
        let version = Fact {
            name: "codex.version".into(),
            value: "private version text".into(),
        };
        let mut facts = vec![version];
        assert_eq!(missing(&facts, "claude").unwrap().0, "harness_missing");
        let (reason, message) = missing(&facts, "codex").unwrap();
        assert_eq!(reason, "login_required");
        assert!(message.contains("codex login"));
        assert!(!message.contains("private"));
        facts.push(Fact {
            name: "codex.login".into(),
            value: "no".into(),
        });
        assert!(missing(&facts, "codex").is_some());
        facts[1].value = "yes".into();
        assert!(missing(&facts, "codex").is_none());
    }

    #[test]
    fn a_home_with_settings_and_no_saved_start_is_not_new() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let state = dir.path().join("state");
        assert!(fresh(&state)?);
        std::fs::create_dir(&state)?;
        assert!(fresh(&state)?);
        let existing = state.join("authority.toml");
        std::fs::write(&existing, "unchanged")?;
        assert!(!fresh(&state)?);
        assert_eq!(std::fs::read_to_string(existing)?, "unchanged");
        Ok(())
    }
}
