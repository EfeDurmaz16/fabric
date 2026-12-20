//! A real placement on two disposable nodes, using the local ACP stand-in.
use std::fs;
use std::io::Write;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;

struct Worker {
    child: Child,
    home: PathBuf,
    exe: PathBuf,
    path: String,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[derive(serde::Deserialize)]
struct Identity {
    node: String,
    listen: String,
}

impl Worker {
    fn command(exe: &Path, home: &Path, path: &str) -> Command {
        let mut cmd = Command::new(exe);
        cmd.current_dir(home)
            .env_clear()
            .env("HOME", home)
            .env("FABRIC_HOME", home.join("state"))
            .env("PATH", path)
            .stdin(Stdio::null())
            .arg("--json");
        cmd
    }

    fn start(root: &Path, exe: &Path, name: &str, secret: &str) -> Result<Self> {
        let home = root.join(name);
        let state = home.join("state");
        fs::create_dir_all(&state)?;
        fs::create_dir(home.join(".demo"))?;
        fs::write(
            state.join("harness.toml"),
            "[acp.placement-demo]\nstate_dir = \".demo\"\n",
        )?;
        let path = format!("{}:/usr/bin:/bin", root.display());
        let child = Self::command(exe, &home, &path)
            .env(format!("FABRIC_SECRET_{secret}"), "fixture")
            .args(["serve", "--listen", "127.0.0.1:0", "--wire", "tcp-tls"])
            .stdout(fs::File::create(home.join("node.json"))?)
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            child,
            exe: exe.to_owned(),
            path,
            home,
        })
    }

    fn identity(&mut self) -> Result<Identity> {
        let deadline = Instant::now() + Duration::from_secs(15);
        let path = self.home.join("node.json");
        loop {
            ensure!(
                self.child.try_wait()?.is_none(),
                "Demo worker exited during startup"
            );
            match serde_json::from_slice::<Value>(&fs::read(&path)?) {
                Ok(info) => return Ok(serde_json::from_value(info["node"].clone())?),
                Err(e) if e.is_eof() => {}
                Err(e) => return Err(e.into()),
            }
            ensure!(Instant::now() < deadline, "Demo worker did not start");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn cli(&self, args: &[&str]) -> Result<Value> {
        let output = Self::command(&self.exe, &self.home, &self.path)
            .args(args)
            .output()?;
        ensure!(
            output.status.success(),
            "Demo command {} failed: {}{}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(serde_json::from_slice(&output.stdout)?)
    }

    fn completed(&self, job: &str) -> Result<Value> {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let result = self.cli(&["managed", "inspect", job])?;
            let record = &result["job"];
            let status = record["job"]["attempts"]
                .as_array()
                .and_then(|a| a.last())
                .and_then(|a| a["status"].as_str());
            match status {
                Some("succeeded") => {
                    return record["placements"]
                        .as_array()
                        .and_then(|p| p.last())
                        .cloned()
                        .context("Missing placement");
                }
                Some("failed" | "cancelled") => bail!("Demo job did not succeed"),
                _ => (),
            }
            ensure!(Instant::now() < deadline, "Demo job timed out");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

pub(crate) fn run() -> Result<()> {
    let root = tempfile::Builder::new()
        .prefix("fp-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")?;
    let exe = std::env::current_exe()?;
    symlink(&exe, root.path().join("placement-demo"))?;
    let mut tests = Worker::start(root.path(), &exe, "tests", "TEST_SERVICE")?;
    let mut build = Worker::start(root.path(), &exe, "build", "BUILD_CACHE")?;
    let a = tests.identity()?;
    let b = build.identity()?;
    tests.cli(&["node", "add", &b.node, &b.listen])?;
    build.cli(&["node", "add", &a.node])?;
    writeln!(
        std::io::stdout().lock(),
        "Two local workers ready: tests and build."
    )?;

    let created = tests.cli(&[
        "managed",
        "create",
        "--empty",
        "--goal",
        "Check the build",
        "--harness",
        "acp:placement-demo",
        "--secret",
        "BUILD_CACHE",
        "--operation-key",
        "first",
    ])?;
    let job = created["operation"]["job"]["job"]
        .as_str()
        .context("Missing demo job ID")?;
    let placement = tests.completed(job)?;
    let excluded = placement["candidates"]
        .as_array()
        .and_then(|candidates| candidates.iter().find(|c| c["node"] == a.node))
        .context("Missing tests worker")?;
    let reasons = excluded["verdict"]["excluded"]["reasons"]
        .as_array()
        .context("Missing placement reason")?;
    ensure!(
        placement["chosen"] == b.node
            && reasons.iter().any(|r| r["secret"]["name"] == "BUILD_CACHE"),
        "Unexpected placement"
    );
    writeln!(
        std::io::stdout().lock(),
        "Job succeeded on build. Worker tests could not resolve BUILD_CACHE."
    )?;
    Ok(())
}
