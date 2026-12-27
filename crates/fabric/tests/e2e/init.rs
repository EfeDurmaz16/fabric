//! First use: `fabric init` finds the installed agent, and works again after
//! a stop or after an agent is installed later.
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire, alive, finish, text};

/// A user with an empty Fabric home. Stops the node `init` left behind.
pub struct User {
    pub env: Arc<Env>,
    pub state: PathBuf,
}

impl User {
    pub fn new() -> Fallible<Self> {
        Ok(Self::on(&Env::new()?, "user"))
    }

    /// The user's machine called `name`, beside others in one `env`.
    pub fn on(env: &Arc<Env>, name: &str) -> Self {
        Self {
            env: Arc::clone(env),
            state: env.root.join(name),
        }
    }

    pub fn fabric(&self, args: &[&str]) -> Fallible<(bool, String)> {
        self.fabric_with(args, &[])
    }

    /// Runs `fabric` with more in its environment, which a node it starts keeps.
    pub fn fabric_with(&self, args: &[&str], vars: &[(&str, &str)]) -> Fallible<(bool, String)> {
        let mut command = self.env.command(self.env.fabric(), &self.state);
        command
            .args(args)
            .envs(vars.iter().copied())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let output = finish(command.spawn()?, Duration::from_mins(1))?;
        Ok((output.status.success(), text(&output)))
    }

    pub fn ok(&self, args: &[&str]) -> Fallible<Value> {
        let (passed, said) = self.fabric(args)?;
        if !passed {
            return Err(format!("fabric {} failed:\n{said}", args.join(" ")).into());
        }
        answer(&said)
    }

    pub fn refused(&self, args: &[&str]) -> Fallible<String> {
        let (passed, said) = self.fabric(args)?;
        if passed {
            return Err(format!("fabric {} succeeded:\n{said}", args.join(" ")).into());
        }
        Ok(said)
    }

    /// Ends the node as a reboot does: no goodbye.
    pub fn reboot(&self) -> Fallible {
        let Some(pid) = self.pid() else {
            return Ok(());
        };
        if let Some(process) = rustix::process::Pid::from_raw(pid) {
            let _ = rustix::process::kill_process(process, rustix::process::Signal::KILL);
        }
        let started = Instant::now();
        while alive(pid) {
            if started.elapsed() > Duration::from_secs(10) {
                return Err("the node did not stop".into());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Ok(())
    }

    pub fn pid(&self) -> Option<i32> {
        let saved = fs::read(self.state.join("serve.json")).ok()?;
        let saved: Value = serde_json::from_slice(&saved).ok()?;
        i32::try_from(saved["pid"].as_i64()?).ok()
    }
}

impl Drop for User {
    fn drop(&mut self) {
        let _ = self.reboot();
    }
}

#[test]
fn init_picks_the_agent_that_is_installed_and_run_uses_it() -> Fallible {
    let user = User::new()?;
    user.env.install_fake_claude()?;
    let ready = user.ok(&["init", "--json"])?;
    assert_eq!(ready["harness"], "claude", "{ready}");
    assert_eq!(ready["agents"], serde_json::json!(["claude"]), "{ready}");

    let repo = user.env.repo.display().to_string();
    let goal = ["run", "--repo", &repo, "--goal", "say hello", "--json"];
    user.ok(&[&goal[..], &["--follow"]].concat())?;
    let listed = user.ok(&["ps", "--json"])?;
    assert_eq!(listed["outcomes"][0]["harness"], "claude-code", "{listed}");

    // Its work is done, so a reboot leaves nothing to ask about.
    user.reboot()?;
    let again = user.ok(&["init", "--json"])?;
    assert_eq!(again["started"], true, "{again}");
    Ok(())
}

#[test]
fn init_starts_a_stopped_node_with_the_settings_it_had() -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    node.start(None)?;
    node.kill()?;
    // From here on the node belongs to `init`, and to this guard.
    let user = User {
        env: Arc::clone(&env),
        state: node.state().to_owned(),
    };
    let again = user.ok(&["init", "--json"])?;
    assert_eq!(again["started"], true, "{again}");
    assert_eq!(again["listen"], node.addr(), "{again}");
    let saved: Value = serde_json::from_slice(&fs::read(node.state().join("serve.json"))?)?;
    assert_eq!(saved["wire"], "tcp-tls", "{saved}");
    Ok(())
}

#[test]
fn init_asks_before_a_restart_that_can_run_jobs() -> Fallible {
    let user = User::new()?;
    user.env.install_fake_claude()?;
    user.ok(&["init", "--json"])?;
    let repo = user.env.repo.display().to_string();
    // No Codex is installed, so this job waits.
    user.ok(&[
        "run",
        "--repo",
        &repo,
        "--harness",
        "codex",
        "--goal",
        "wait",
        "--json",
    ])?;
    user.reboot()?;
    let said = user.refused(&["init"])?;
    assert!(said.contains("1 unfinished job"), "{said}");
    assert!(said.contains("fabric init --resume"), "{said}");
    assert!(user.refused(&["node", "id"])?.contains("No Fabric node"));
    let resumed = user.ok(&["init", "--resume", "--json"])?;
    assert_eq!(resumed["started"], true, "{resumed}");
    Ok(())
}

#[test]
fn init_sees_an_agent_installed_after_the_node_started() -> Fallible {
    let user = User::new()?;
    let said = user.refused(&["init"])?;
    assert!(said.contains("Claude Code or Codex"), "{said}");

    // Claude Code's own installer puts it here, a directory this shell and
    // so the node did not have on the PATH.
    user.env.install_fake_claude()?;
    let bin = user.env.home.join(".local/bin");
    fs::create_dir_all(&bin)?;
    fs::rename(user.env.bin().join("claude"), bin.join("claude"))?;
    let ready = user.ok(&["init", "--json"])?;
    assert_eq!(ready["started"], false, "{ready}");
    assert_eq!(ready["harness"], "claude", "{ready}");
    Ok(())
}

#[test]
fn a_command_without_a_node_points_at_init() -> Fallible {
    let user = User::new()?;
    let repo = user.env.repo.display().to_string();
    let said = user.refused(&["run", "--repo", &repo, "--goal", "say hello"])?;
    assert!(said.contains("Start one:\n    fabric init"), "{said}");
    Ok(())
}
