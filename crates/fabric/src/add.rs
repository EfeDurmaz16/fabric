//! `fabric add`: make a machine you reach with `ssh` one of your machines
//! (ADR 0035).
//!
//! Invariant: nothing on either machine changes before the plan was shown
//! and agreed to, and each step looks at what is there first, so a run that
//! was cut short is finished by the same command. The invite's code is
//! worth a login while it lives: it comes back over the pipe from `ssh` and
//! goes to this machine's node, and is in no argument, note or error.
use std::path::Path;
use std::process::{ExitCode, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use fabric_client::api::{ClientEnv, DoctorReport, JoinCode, PreflightRow, RefusalKind};
use fabric_client::{Client, ClientError};
use fabric_core::id::NodeId;
use fabric_net::invite::InviteCode;
use fabricd::paths::StateDir;
use fabricd::ssh::{self, Destination, Prompt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

use crate::contract::Next;
use crate::install::{self, Origin};
use crate::{Notes, Refused, contract, init, names, next, setup, uninstall, update};

const HERE: &str = env!("CARGO_PKG_VERSION");
/// How long one short command on the other machine may take.
const SHORT: Duration = Duration::from_secs(90);
const INSTALL: Duration = Duration::from_mins(10);
/// The invite is used at once, so it need not live for its 10 minutes.
const CODE_MS: u32 = 120_000;
/// The most that is read of what a command there prints.
const MAX_OUTPUT: u64 = 1 << 20;
/// What a shell's startup file prints comes before this line.
const MARK: &str = "fabric-add:";

/// The start of every script. A command over SSH gets a short `PATH`, so
/// the places programs install themselves to are added at its end. `named`
/// is what the user can type after `ssh HOST`: the name, or its full path.
const PRELUDE: &str = r#"
plain=$PATH
for d in "$HOME/.local/bin" "$HOME/.claude/local" "$HOME/.cargo/bin" "$HOME/.bun/bin" "$HOME/.npm-global/bin" "$HOME/.volta/bin" /usr/local/bin /opt/homebrew/bin; do
  case ":$PATH:" in *":$d:"*) ;; *) PATH=$PATH:$d ;; esac
done
export PATH
named() {
  at=$(command -v "$1") || return 0
  if (PATH=$plain; command -v "$1") >/dev/null 2>&1; then echo "$1"; else echo "$at"; fi
}
fabric=$(command -v fabric)
"#;

/// Only reads.
const PROBE: &str = r#"
echo "os=$(uname -s)"
echo "arch=$(uname -m)"
echo "home=$HOME"
echo "claude=$(named claude)"
echo "codex=$(named codex)"
echo "fabric=$(named fabric)"
if [ -n "$fabric" ]; then
  echo "version=$("$fabric" --version 2>/dev/null)"
  if "$fabric" invite --tunnel --help >/dev/null 2>&1; then echo "tunnel=yes"; fi
  echo "node=$("$fabric" node id --json 2>/dev/null)"
fi
"#;

const START: &str = r#"
"$fabric" init --json 2>&1
"#;

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// The machine as you name it to ssh: HOST, USER@HOST, or a Host of your ~/.ssh/config.
    #[arg(value_name = "USER@HOST")]
    destination: Destination,
    /// Do it without asking.
    #[arg(long)]
    yes: bool,
    /// Look at the machine and print what would be done. Nothing changes.
    #[arg(long, conflicts_with = "yes")]
    plan: bool,
}

fn refused(kind: RefusalKind, reason: &str, message: String) -> anyhow::Error {
    Refused::local(kind, reason, message).into()
}

/// What the other machine said.
#[derive(Debug, Default)]
struct Probe {
    os: String,
    arch: String,
    home: String,
    /// What to type after `ssh HOST` for each program; empty when it is not there.
    fabric: String,
    claude: String,
    codex: String,
    version: String,
    /// Whether that Fabric can invite through a tunnel.
    tunnel: bool,
    node: Option<There>,
}

/// The node that runs on the other machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct There {
    node: NodeId,
    port: u16,
    /// Whether a connection to its loopback reaches it.
    local: bool,
}

impl There {
    fn read(text: &str) -> Option<Self> {
        let said: Value = serde_json::from_str(text).ok()?;
        let said = &said["node"];
        let listen: std::net::SocketAddr = said["listen"].as_str()?.parse().ok()?;
        Some(Self {
            node: said["node"].as_str()?.parse().ok()?,
            port: listen.port(),
            local: listen.ip().is_unspecified() || listen.ip().to_string() == "127.0.0.1",
        })
    }
}

impl Probe {
    fn read(said: &str) -> Self {
        let mut probe = Self::default();
        for (key, value) in said.lines().filter_map(|line| line.split_once('=')) {
            let value = value.trim();
            match key {
                "os" => value.clone_into(&mut probe.os),
                "arch" => value.clone_into(&mut probe.arch),
                "home" => value.clone_into(&mut probe.home),
                "fabric" => probe.fabric = typed(value, "fabric"),
                "claude" => probe.claude = typed(value, "claude"),
                "codex" => probe.codex = typed(value, "codex"),
                "version" => value.clone_into(&mut probe.version),
                "tunnel" => probe.tunnel = value == "yes",
                "node" => probe.node = There::read(value),
                _ => {}
            }
        }
        probe
    }
}

/// `path` if it can stand in a command a person copies, else the bare name.
fn typed(path: &str, name: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "/._-".contains(c);
    if path.is_empty() || path.chars().all(plain) {
        path.to_owned()
    } else {
        name.to_owned()
    }
}

/// How far a run got, for its failure to say.
#[derive(Debug)]
struct Progress {
    step: &'static str,
    changed: Vec<String>,
}

impl Progress {
    fn explain(&self, error: anyhow::Error, to: &Destination) -> anyhow::Error {
        let error = match error.downcast::<ClientError>() {
            Ok(ClientError::Unsupported { .. } | ClientError::UnsupportedField { .. }) => refused(
                RefusalKind::Failed,
                "incompatible_node",
                "The node that runs on this machine is of an earlier Fabric. Run `fabric stop`, then `fabric init`.".into(),
            ),
            Ok(other) => Refused::from_client(other),
            Err(other) => other,
        };
        let mut refusal = match error.downcast::<Refused>() {
            Ok(refusal) if refusal.code == "confirmation_required" => return refusal.into(),
            Ok(refusal) => refusal,
            Err(other) => Refused::local(RefusalKind::Failed, "add_failed", format!("{other:#}")),
        };
        let changed = if self.changed.is_empty() {
            "Nothing was changed.".to_owned()
        } else {
            format!("Done so far: {}.", self.changed.join("; "))
        };
        refusal.message = format!(
            "Could not {}. {}. {changed} To go on from there, run `fabric add {to}`.",
            self.step,
            refusal.message.trim_end_matches('.')
        );
        refusal.data = Some(json!({
            "step": self.step, "changed": self.changed, "destination": to.to_string(),
            "detail": refusal.data,
        }));
        refusal.into()
    }
}

/// The other machine, over `ssh`.
struct Remote<'a>(&'a Destination);

/// How a command there ended: its exit code and what it printed.
struct Said {
    passed: bool,
    out: String,
    err: String,
}

impl Remote<'_> {
    /// Runs `line` there with `input` on its standard input.
    async fn run(&self, line: &str, input: &str, limit: Duration) -> Result<Said> {
        let mut child = ssh::command(self.0, line, Prompt::Never)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("Cannot run ssh")?;
        let (mut stdin, stdout, stderr) = child
            .stdin
            .take()
            .zip(child.stdout.take())
            .zip(child.stderr.take())
            .map(|((stdin, stdout), stderr)| (stdin, stdout, stderr))
            .context("ssh has no pipes")?;
        let talk = async {
            let write = async {
                // A command that ended early says why itself.
                let _ = stdin.write_all(input.as_bytes()).await;
                drop(stdin);
            };
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let (mut stdout, mut stderr) = (stdout.take(MAX_OUTPUT), stderr.take(MAX_OUTPUT));
            let ((), read_out, read_err) = tokio::join!(
                write,
                stdout.read_to_end(&mut out),
                stderr.read_to_end(&mut err)
            );
            read_out?;
            read_err?;
            anyhow::Ok((child.wait().await?, out, err))
        };
        let (status, out, err) = timeout(limit, talk).await.map_err(|_| {
            refused(
                RefusalKind::Unreachable,
                "ssh_failed",
                format!(
                    "{} did not answer within {} seconds",
                    self.0,
                    limit.as_secs()
                ),
            )
        })??;
        let err = String::from_utf8_lossy(&err).into_owned();
        // `ssh` keeps this code for its own failures.
        if status.code() == Some(255) {
            let why = ssh::reason(&err).unwrap_or_else(|| "ssh gave no reason".to_owned());
            return Err(self.no_connection(&why));
        }
        Ok(Said {
            passed: status.success(),
            out: String::from_utf8_lossy(&out).into_owned(),
            err,
        })
    }

    fn no_connection(&self, why: &str) -> anyhow::Error {
        let to = self.0;
        let help = if why.contains("Permission denied") {
            format!(
                " Fabric has to connect again without you, so a password is not enough: put a key there with ssh-copy-id {to}. If your key has a passphrase, unlock it with ssh-add first"
            )
        } else if why.contains("Host key verification failed") {
            format!(
                " Connect once yourself with ssh {to} and check the key it shows. If ssh says the key changed, find out why before you go on"
            )
        } else {
            format!(" ssh {to} has to work first")
        };
        refused(
            RefusalKind::Unreachable,
            "ssh_failed",
            format!("ssh could not connect to {to}: {why}.{help}"),
        )
    }

    /// Runs `script` with the system's `sh`, whatever the user's shell is,
    /// and returns what it printed. It is one function, so a connection cut
    /// while it is sent runs none of it.
    async fn script(&self, script: &str) -> Result<String> {
        let whole = format!("main() {{\n{PRELUDE}\necho {MARK}\n{script}\n}}\nmain </dev/null\n");
        let said = self.run("sh -s", &whole, SHORT).await?;
        let (_, out) = said
            .out
            .split_once(&format!("{MARK}\n"))
            .with_context(|| format!("sh on {} did not run what it was sent", self.0))?;
        Ok(out.to_owned())
    }

    async fn probe(&self) -> Result<Probe> {
        Ok(Probe::read(&self.script(PROBE).await?))
    }

    /// The first look. A person can answer what `ssh` asks, once.
    async fn meet(&self, run: &contract::Run) -> Result<Probe> {
        let error = match self.probe().await {
            Ok(probe) => return Ok(probe),
            Err(error) => error,
        };
        let asks = error
            .downcast_ref::<Refused>()
            .is_some_and(|refusal| ssh::is_refusal(&refusal.message));
        if !asks || !run.modes.interactive {
            return Err(error);
        }
        run.notes()
            .print(&[format!("ssh asks before it connects to {}:", self.0)])?;
        let status = ssh::command(self.0, "true", Prompt::Terminal)
            .status()
            .await?;
        if !status.success() {
            return Err(error);
        }
        self.probe().await
    }
}

/// The one JSON document in what a command there printed.
fn document(said: &str) -> Option<Value> {
    said.lines()
        .filter(|line| line.starts_with('{'))
        .find_map(|line| serde_json::from_str(line).ok())
}

/// Why Fabric there refused, in its own words.
fn their_refusal(answer: Option<&Value>, to: &Destination) -> anyhow::Error {
    let message = answer.and_then(|answer| answer["message"].as_str());
    let message: String = message
        .unwrap_or("it did not say why")
        .chars()
        .filter(|c| !c.is_control() && *c != '`')
        .take(600)
        .collect();
    refused(
        RefusalKind::Failed,
        "remote_refused",
        format!("Fabric on {to} says: {message}"),
    )
}

/// The installer of this version, which carries the digests it checks.
fn installer() -> Result<String> {
    if let Origin::Other(other) = install::origin(&crate::home()?)?
        && other.by != "homebrew"
    {
        return Err(refused(
            RefusalKind::Failed,
            "unreleased_build",
            format!(
                "Fabric is not installed there, and this Fabric {HERE} was built from source, so there is no release to install that is sure to match it. Build the same revision for that machine and put it there as ~/.local/bin/fabric"
            ),
        ));
    }
    let url = "https://raw.githubusercontent.com/EfeDurmaz16/fabric/main/install.sh";
    let script = String::from_utf8(update::curl::<&str>(url, &[])?)
        .context("the installer does not read")?;
    if !script
        .lines()
        .any(|line| line == format!("release=v{HERE}"))
    {
        return Err(refused(
            RefusalKind::Failed,
            "version_mismatch",
            format!(
                "The installer installs another release than this machine's {HERE}. Run `fabric update` here first"
            ),
        ));
    }
    Ok(script)
}

fn plan(to: &Destination, there: &Probe) -> Vec<String> {
    let mut lines = vec![
        format!(
            "{to} runs {} on {}. Its home is {}.",
            there.os, there.arch, there.home
        ),
        "This does:".to_owned(),
    ];
    if there.fabric.is_empty() {
        lines.push(format!(
            "  install Fabric {HERE} there in ~/.local/bin, and add that directory to PATH in your shell's startup file there"
        ));
    }
    if there.node.is_none() {
        lines.push("  start a Fabric node there, which listens on that machine only".to_owned());
    }
    lines.push(format!(
        "  keep an SSH connection from this machine's node to {to}, and open no port to the network on either machine"
    ));
    lines.push("  pair the two machines, so that each can run work on the other".to_owned());
    lines.push("It copies no agent login, key or password.".to_owned());
    lines
}

/// Refuses a Fabric there that cannot take part.
fn usable(to: &Destination, there: &Probe) -> Result<()> {
    if !there.fabric.is_empty() && !there.tunnel {
        let version = names_version(&there.version);
        return Err(refused(
            RefusalKind::Failed,
            "version_mismatch",
            format!(
                "Fabric {version}on {to} is too old for this. Update it with ssh -t {to} {} update. If that finds nothing newer, put the same build there as here, which is {HERE}",
                there.fabric
            ),
        ));
    }
    if there.node.is_some_and(|node| !node.local) {
        return Err(refused(
            RefusalKind::Failed,
            "not_on_loopback",
            format!(
                "The node on {to} listens on one network address only, which an SSH connection to its loopback does not reach. Pair it at that address with `fabric invite`, or start it there with fabric serve --listen 127.0.0.1:PORT"
            ),
        ));
    }
    Ok(())
}

fn names_version(version: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || ".-+".contains(c);
    if version.is_empty() || !version.chars().all(plain) {
        String::new()
    } else {
        format!("{version} ")
    }
}

async fn install_there(remote: &Remote<'_>, script: &str) -> Result<()> {
    let said = remote
        .run("sh -s -- --non-interactive", script, INSTALL)
        .await?;
    if said.passed {
        return Ok(());
    }
    let why = ssh::reason(&said.err).unwrap_or_else(|| "it gave no reason".to_owned());
    Err(refused(
        RefusalKind::Failed,
        "install_failed",
        format!("The installer on {} failed: {why}", remote.0),
    ))
}

/// Starts the node there and finds it again over a new connection, which
/// shows that it outlives the one that started it.
async fn start_there(remote: &Remote<'_>) -> Result<There> {
    let answer = document(&remote.script(START).await?);
    if let Some(node) = remote.probe().await?.node {
        return Ok(node);
    }
    let to = remote.0;
    // One without a usable agent has started all the same.
    let started = answer
        .as_ref()
        .is_some_and(|answer| answer["started"] == true || answer["data"]["started"] == true);
    if started {
        return Err(refused(
            RefusalKind::Failed,
            "node_did_not_stay",
            format!(
                "The node started on {to} and was gone when that SSH session had ended. The system there may end a user's programs at logout (KillUserProcesses in systemd's logind.conf). On that machine run sudo loginctl enable-linger, then fabric init --at-login, then systemctl --user start fabric-node"
            ),
        ));
    }
    Err(their_refusal(answer.as_ref(), to))
}

/// The code of an invite made there for `addr`, checked to be for `node`.
async fn invited(remote: &Remote<'_>, node: NodeId, addr: &str) -> Result<JoinCode> {
    let said = remote
        .script(&format!(
            "\"$fabric\" invite --addr {addr} --tunnel --ttl-ms {CODE_MS} --json 2>&1"
        ))
        .await?;
    let answer = document(&said);
    let Some(text) = answer.as_ref().and_then(|answer| answer["code"].as_str()) else {
        return Err(their_refusal(answer.as_ref(), remote.0));
    };
    let code = InviteCode::parse(text)
        .map_err(|error| refused(RefusalKind::Failed, "invite_refused", error.to_string()))?;
    if code.node() != node || code.addrs().len() != 1 || code.addrs()[0].to_string() != addr {
        return Err(refused(
            RefusalKind::Failed,
            "invite_refused",
            "The invite is not for the node Fabric found there".into(),
        ));
    }
    Ok(JoinCode::new(text.to_owned()))
}

/// An agent on the other machine.
struct Agent {
    name: &'static str,
    product: &'static str,
    /// `None` when the node cannot tell.
    signed_in: Option<bool>,
    /// The command that signs in; `None` when the agent is not there.
    command: Option<String>,
}

fn agents(rows: &[PreflightRow], to: &Destination, there: &Probe) -> [Agent; 2] {
    let fact = |name: String| {
        let row = rows.iter().find(|row| row.fact == name)?;
        row.peer.as_deref().map(str::trim)
    };
    let agent = |name, product, program: &str, how: &str| {
        let signed_in = match fact(format!("{name}.login")) {
            Some("yes") => Some(true),
            Some("no") => Some(false),
            _ => None,
        };
        let installed = fact(format!("{name}.version")).is_some_and(|v| !v.is_empty());
        let program = if program.is_empty() { name } else { program };
        Agent {
            name,
            product,
            signed_in,
            command: installed.then(|| format!("ssh -t {to} {program}{how}")),
        }
    };
    [
        agent("claude", "Claude Code", &there.claude, ""),
        // Its ordinary sign-in opens a browser on the machine it runs on.
        agent("codex", "Codex", &there.codex, " login --device-auth"),
    ]
}

impl Agent {
    fn line(&self) -> String {
        let product = self.product;
        match (&self.command, self.signed_in) {
            (None, _) => format!("{product} is not installed there."),
            (Some(_), Some(true)) => format!("{product} is signed in there."),
            (Some(command), Some(false)) => {
                format!("{product} is not signed in there. To sign in, run: {command}")
            }
            (Some(command), None) => format!(
                "Fabric cannot tell whether {product} is signed in there. To check, run: {command}"
            ),
        }
    }

    fn document(&self) -> Value {
        let command = self.command.as_ref();
        json!({
            "name": self.name, "installed": command.is_some(), "signed_in": self.signed_in,
            "sign_in": command.filter(|_| self.signed_in != Some(true)),
        })
    }
}

/// Whether `node` is already reached through `to`, and answers.
async fn connected(client: &Client, node: NodeId, to: &Destination) -> bool {
    let Ok(list) = client.node_list(|_| {}).await else {
        return false;
    };
    let to = to.to_string();
    let known = list.peers.iter().any(|peer| {
        peer.node == node
            && peer
                .tunnel
                .as_ref()
                .is_some_and(|one| one.destination == to)
    });
    known && client.node_ping(node, |_| {}).await.is_ok()
}

fn not_itself(client_node: NodeId, there: NodeId, to: &Destination) -> Result<()> {
    if client_node == there {
        return Err(refused(
            RefusalKind::Failed,
            "same_machine",
            format!("{to} leads back to this machine, or to a copy of its Fabric home"),
        ));
    }
    Ok(())
}

pub(crate) async fn run(
    client: &Client,
    home: &Path,
    state: &StateDir,
    args: &Args,
    run: &contract::Run,
) -> Result<ExitCode> {
    let mut progress = Progress {
        step: "look at the machine",
        changed: Vec::new(),
    };
    add(client, home, state, args, run, &mut progress)
        .await
        .map_err(|error| progress.explain(error, &args.destination))
}

async fn add(
    client: &Client,
    home: &Path,
    state: &StateDir,
    args: &Args,
    run: &contract::Run,
    progress: &mut Progress,
) -> Result<ExitCode> {
    let to = &args.destination;
    let remote = Remote(to);
    let mut there = remote.meet(run).await?;
    usable(to, &there)?;
    if let Some(node) = there.node {
        if let Ok(local) = client.node_id(|_| {}).await {
            not_itself(local.node, node.node, to)?;
        }
        if !args.plan && connected(client, node.node, to).await {
            return finish(client, run, to, &there, node.node, progress).await;
        }
    }
    let lines = plan(to, &there);
    if args.plan {
        if run.modes.json {
            let doc = json!({
                "destination": to.to_string(), "plan": lines, "os": there.os, "arch": there.arch,
                "install": there.fabric.is_empty(), "start": there.node.is_none(),
            });
            contract::print_document(run.modes, &doc)?;
        } else {
            Notes::Stdout.print(&lines)?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    // Found out before the question, since the answer may be that it cannot be done.
    let script = there.fabric.is_empty().then(installer).transpose()?;
    run.notes().print(&lines)?;
    if !args.yes && !agreed(run, to, &lines)? {
        Notes::Stderr.print(&["Nothing was changed."])?;
        return Ok(ExitCode::from(1));
    }

    if let Some(script) = script {
        progress.step = "install Fabric there";
        run.notes()
            .print(&[format!("Installing Fabric {HERE} on {to}.")])?;
        install_there(&remote, &script).await?;
        progress.changed.push(format!("installed Fabric on {to}"));
        there = remote.probe().await?;
        usable(to, &there)?;
    }
    let node = if let Some(node) = there.node {
        node
    } else {
        progress.step = "start the node there";
        let node = start_there(&remote).await?;
        progress.changed.push(format!("started the node on {to}"));
        node
    };
    progress.step = "start the node on this machine";
    let (local, pid) = init::local_node(client, home, state, false).await?;
    if pid.is_some() {
        progress.changed.push("started this machine's node".into());
    }
    not_itself(local.node, node.node, to)?;

    progress.step = "keep an SSH connection to it";
    let tunnel = client
        .node_tunnel(to.to_string(), node.port, |_| {})
        .await
        .map_err(node_has_no_key)?;
    progress.step = "pair the two machines";
    let code = invited(&remote, node.node, &tunnel.addr).await?;
    client.node_join(code, |_| {}).await?;
    progress.changed.push("paired the two machines".into());
    progress.step = "reach it over the new connection";
    client.node_ping(node.node, |_| {}).await?;
    if let Ok(ready) = init::ready_agents(client, None, pid.is_some()).await? {
        setup::save_agent(state.root(), init::chosen(state, &ready))?;
    }
    finish(client, run, to, &there, node.node, progress).await
}

/// `ssh` worked from this terminal a moment ago, so a login refused to the
/// node means that the node was started with another SSH agent, or none.
fn node_has_no_key(error: ClientError) -> anyhow::Error {
    let error = Refused::from_client(error);
    match error.downcast::<Refused>() {
        Ok(mut refusal) if ssh::is_refusal(&refusal.message) => {
            refusal.message += ". The node uses the SSH agent of the terminal that started it. Run `fabric stop`, then `fabric init` in this one";
            refusal.into()
        }
        Ok(refusal) => refusal.into(),
        Err(other) => other,
    }
}

/// Asks for a yes, where someone can give it.
fn agreed(run: &contract::Run, to: &Destination, lines: &[String]) -> Result<bool> {
    if !run.modes.interactive {
        let mut refusal = Refused::local(
            RefusalKind::NeedsForce,
            "confirmation_required",
            format!("Nothing was changed. fabric add needs a yes before it changes {to}."),
        );
        refusal.data = Some(json!({ "plan": lines }));
        return Err(refusal.into());
    }
    uninstall::confirm("Do this? [y/N]", &["y", "Y", "yes", "Yes", "YES"])
}

/// Says what the machine is called and which agent can work there.
async fn finish(
    client: &Client,
    run: &contract::Run,
    to: &Destination,
    there: &Probe,
    node: NodeId,
    progress: &mut Progress,
) -> Result<ExitCode> {
    progress.step = "read which agents it has";
    let report = client
        .doctor(Some(node), None, Some(ClientEnv::current()?), |_| {})
        .await?;
    let DoctorReport::Compared { rows, .. } = report else {
        anyhow::bail!("the node did not compare the two machines");
    };
    let agents = agents(&rows, to, there);
    let peers = client.node_list(|_| {}).await?.peers;
    let name = peers
        .into_iter()
        .find(|peer| peer.node == node)
        .and_then(|peer| peer.name);
    let mut notes = Vec::new();
    if agents.iter().all(|agent| agent.command.is_none()) {
        notes.push(format!(
            "No agent can work there yet. Install Claude Code or Codex there: ssh {to}"
        ));
    }
    if there.os == "Darwin" && agents[0].command.is_some() && agents[0].signed_in != Some(true) {
        notes.push("On a Mac, Claude Code keeps its login in the Keychain, which a node started over SSH may not read. If it is signed in there, run fabric stop and fabric init in a terminal on that Mac.".to_owned());
    }
    notes.push(format!(
        "When {to} restarts, Fabric does not start there by itself. Run fabric add {to} again, or see fabric init --at-login."
    ));
    let sign_in = agents
        .iter()
        .find(|agent| agent.signed_in == Some(false) && agent.command.is_some());
    let follow = sign_in.and_then(|agent| {
        Some(Next::text(
            &format!("To sign in to {} there, run", agent.product),
            agent.command.as_ref()?,
            Some("The user signs in; Fabric copies no login.".into()),
        ))
    });
    let follow = follow.unwrap_or_else(next::preview_goal);
    if run.modes.json {
        let info = json!({
            "node": node.to_string(), "name": name, "destination": to.to_string(),
            "connected": true, "changed": progress.changed,
            "agents": agents.iter().map(Agent::document).collect::<Vec<_>>(), "notes": notes,
        });
        next::print_document(run, info, Some(&follow))?;
        return Ok(ExitCode::SUCCESS);
    }
    let who = names::label(name.as_deref(), node);
    let mut lines = vec![if progress.changed.is_empty() {
        format!("{who} is already one of your machines, connected through ssh {to}.")
    } else {
        format!("{who} is now one of your machines, connected through ssh {to}.")
    }];
    lines.extend(agents.iter().map(Agent::line));
    lines.extend(notes);
    Notes::Stdout.print(&lines)?;
    next::note(run, &follow)?;
    Ok(ExitCode::SUCCESS)
}
