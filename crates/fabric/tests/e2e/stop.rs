//! `fabric stop` ends this machine's node and nothing else, and does not cut
//! off running work without being told to.
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::init::User;
use crate::world::{Fallible, alive};

fn wait_until(what: &str, mut done: impl FnMut() -> bool) -> Fallible {
    let started = Instant::now();
    while !done() {
        if started.elapsed() > Duration::from_secs(20) {
            return Err(format!("{what} did not happen").into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

/// The pids of the agents the node recorded under `runs/records`.
fn agents(state: &Path) -> Vec<i32> {
    let dirs = |path: &Path| {
        fs::read_dir(path)
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| entry.path())
            .collect::<Vec<_>>()
    };
    dirs(&state.join("runs/records"))
        .iter()
        .flat_map(|attempt| dirs(attempt))
        .filter_map(|task| {
            let record: Value = serde_json::from_slice(&fs::read(task).ok()?).ok()?;
            i32::try_from(record["pid"].as_i64()?).ok()
        })
        .collect()
}

#[test]
fn stop_ends_this_node_and_can_be_repeated() -> Fallible {
    let user = User::new()?;
    user.env.install_fake_claude()?;
    let nothing = user.ok(&["stop", "--json"])?;
    assert_eq!(nothing["stopped"], false, "{nothing}");
    user.ok(&["init", "--json"])?;
    let pid = user.pid().ok_or("no pid saved")?;
    let stopped = user.ok(&["stop", "--json"])?;
    assert_eq!(stopped["stopped"], true, "{stopped}");
    // The node gives up its home a moment before its process is gone.
    wait_until("the end of the node's process", || !alive(pid))?;
    assert!(user.refused(&["node", "id"])?.contains("No Fabric node"));
    let (passed, said) = user.fabric(&["stop"])?;
    assert!(passed && said.contains("No node runs"), "{said}");
    let again = user.ok(&["init", "--json"])?;
    assert_eq!(again["started"], true, "{again}");
    Ok(())
}

/// The saved pid can belong to another program by now.
#[test]
fn stop_leaves_a_reused_pid_alone() -> Fallible {
    let user = User::new()?;
    user.env.install_fake_claude()?;
    user.ok(&["init", "--json"])?;
    user.reboot()?;
    let mut other = Command::new("sleep")
        .arg("600")
        .stdin(Stdio::null())
        .spawn()?;
    let file = user.state.join("serve.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&file)?)?;
    saved["pid"] = other.id().into();
    fs::write(&file, serde_json::to_vec(&saved)?)?;
    let stopped = user.fabric(&["stop", "--force", "--json"]);
    let running = other.try_wait()?.is_none();
    other.kill()?;
    other.wait()?;
    assert!(running, "stop ended another program");
    assert!(stopped?.0);
    Ok(())
}

#[test]
fn stop_names_running_jobs_and_ends_them_only_when_told() -> Fallible {
    let user = User::new()?;
    user.env.install_fake_claude()?;
    let (passed, said) = user.fabric_with(&["init", "--json"], &[("FAKE_CLAUDE_HOLD", "1")])?;
    assert!(passed, "{said}");
    let repo = user.env.repo.display().to_string();
    user.ok(&["run", "--repo", &repo, "--goal", "wait", "--json"])?;
    wait_until("the agent start", || {
        agents(&user.state).iter().any(|pid| alive(*pid))
    })?;
    let agents = agents(&user.state);

    let said = user.refused(&["stop"])?;
    assert!(said.contains("1 job runs"), "{said}");
    assert!(said.contains("fabric stop --force"), "{said}");
    user.ok(&["node", "id", "--json"])?;
    assert!(agents.iter().all(|pid| alive(*pid)));

    let stopped = user.ok(&["stop", "--force", "--json"])?;
    assert_eq!(stopped["unfinished"], 1, "{stopped}");
    wait_until("the end of every agent", || {
        !agents.iter().any(|pid| alive(*pid))
    })?;
    assert!(user.refused(&["init"])?.contains("1 unfinished job"));
    Ok(())
}
