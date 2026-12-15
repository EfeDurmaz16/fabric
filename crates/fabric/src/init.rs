//! Start a fresh loopback node or inspect the one already running.
use std::io::{ErrorKind, Write};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use fabric_client::api::{DoctorReport, Fact, NodeIdentity, RefusalKind};
use fabric_client::{Client, ClientError};
use serde_json::json;
use tokio::time::{sleep, timeout};

use crate::{Refused, client, contract, home, state_dir};

#[derive(clap::Args, Debug)]
pub(crate) struct Args {
    /// Check the local harness installation and login without printing credentials.
    #[arg(long, default_value = "codex", value_parser = ["codex", "claude"])]
    harness: String,
    /// Check an existing daemon without starting one.
    #[arg(long)]
    check: bool,
    /// Validate a pinned Linux worker image spec without starting a node.
    #[arg(long, value_name = "FILE", conflicts_with_all = ["check", "harness"])]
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

fn launch(home: &Path) -> Result<Child> {
    // Do not pin the repository as the daemon's working directory or keep
    // the terminal and the caller's pipes open. The daemon owns its lock.
    Command::new(std::env::current_exe()?)
        .args(["serve", "--listen", "127.0.0.1:0"])
        .current_dir(home)
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("start local Fabric node")
}

async fn ready(client: &Client, child: &mut Child) -> Result<NodeIdentity> {
    loop {
        if let Ok(identity) = client.node_id(|_| {}).await {
            return Ok(identity);
        }
        if let Some(status) = child.try_wait()? {
            bail!(
                "Local node exited ({status}). Run fabric serve --listen 127.0.0.1:0 to see startup diagnostics."
            );
        }
        sleep(Duration::from_millis(50)).await;
    }
}

fn missing(facts: &[Fact], harness: &str) -> Option<(&'static str, String)> {
    let get = |name: &str| {
        facts
            .iter()
            .find(|f| f.name == name)
            .map(|f| f.value.as_str())
    };
    if get(&format!("{harness}.version")).is_none_or(|v| v.trim().is_empty()) {
        return Some((
            "harness_missing",
            format!(
                "Install {harness} on the daemon PATH, then retry fabric init --harness {harness}."
            ),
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
            format!("Run {login} as the daemon user, then retry fabric init --harness {harness}."),
        ));
    }
    None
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
        let mut out = std::io::stdout().lock();
        writeln!(
            out,
            "Worker image fingerprint {}",
            report["fingerprint"]
                .as_str()
                .context("missing fingerprint")?
        )?;
        if let Some(directory) = output {
            writeln!(out, "Docker context written to {}", directory.display())?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

pub(crate) async fn run(args: Args, run: &contract::Run) -> Result<ExitCode> {
    if let Some(spec) = &args.image_spec {
        return image(spec, args.image_output.as_deref(), run);
    }
    let home = home()?;
    let state = state_dir(&home)?;
    let client = client(&state);
    let (identity, pid) = match client.node_id(|_| {}).await {
        Ok(identity) => (identity, None),
        Err(ClientError::NoDaemon { source, .. })
            if !args.check
                && matches!(
                    source.kind(),
                    ErrorKind::NotFound | ErrorKind::ConnectionRefused
                ) =>
        {
            // Starting a stopped authority can resume pending paid work.
            // Only bootstrap a new one. Never rewrite an operator's config.
            ensure!(
                fresh(state.root())?,
                "Existing Fabric state found. Start the node with its original fabric serve settings, then rerun fabric init."
            );
            let mut child = launch(&home)?;
            let identity = timeout(Duration::from_secs(15), ready(&client, &mut child))
                .await
                .with_context(|| format!("Timed out waiting for the local node (PID {}). Check fabric node id before retrying.", child.id()))??;
            let pid = child.try_wait()?.is_none().then(|| child.id());
            (identity, pid)
        }
        Err(error) => return Err(Refused::from_client(error)),
    };
    let node = identity.node.to_string();
    let listen = identity.listen.to_string();
    let harness = args.harness.as_str();
    let mut info = json!({"node":node, "listen":listen, "started":pid.is_some(), "pid":pid, "harness":harness});
    // Ask about the actual daemon environment. Passing ClientEnv would
    // replace the tools a previously running worker resolves.
    let DoctorReport::Facts { facts } = client
        .doctor(None, None, None, |_| {})
        .await
        .map_err(Refused::from_client)?
    else {
        bail!("Expected local doctor facts");
    };
    let action = pid.map_or_else(
        || "Using running node".to_owned(),
        |pid| format!("Started node (PID {pid})"),
    );
    if let Some((reason, fix)) = missing(&facts, harness) {
        let mut refusal = Refused::local(
            RefusalKind::Failed,
            reason,
            format!("{action} at {listen}. {fix}"),
        );
        refusal.data = Some(info);
        return Err(refusal.into());
    }
    info["ready"] = true.into();
    if run.modes.json {
        contract::print_document(run.modes, &info)?;
    } else {
        writeln!(
            std::io::stdout().lock(),
            "{action} at {listen}\nNode: {node}\n{harness} is installed and signed in."
        )?;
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
    fn setup_does_not_start_a_stopped_authority() -> Result<()> {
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
