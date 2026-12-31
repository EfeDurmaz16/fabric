//! `fabric init --at-login`: the entry that starts the node at login, in a
//! temporary home. Nothing here talks to launchd or systemd; the tests run
//! what the entry names, with only the environment it gives.
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::init::User;
use crate::world::{Fallible, finish};

/// What the operating system would run at login.
struct Entry {
    file: PathBuf,
    args: Vec<String>,
    vars: Vec<(String, String)>,
}

#[cfg(target_os = "macos")]
fn read(file: &Path) -> Fallible<Entry> {
    let plutil = |args: &[&str]| -> Fallible<Vec<u8>> {
        let output = Command::new("/usr/bin/plutil")
            .args(args)
            .arg(file)
            .output()?;
        if !output.status.success() {
            return Err(String::from_utf8_lossy(&output.stdout).into());
        }
        Ok(output.stdout)
    };
    plutil(&["-lint"])?;
    let entry: Value = serde_json::from_slice(&plutil(&["-convert", "json", "-o", "-"])?)?;
    assert_eq!(entry["RunAtLoad"], true, "{entry}");
    // Kept alive, it would undo `fabric stop` and loop on a failure.
    assert!(entry.get("KeepAlive").is_none(), "{entry}");
    Ok(Entry {
        file: file.to_owned(),
        args: serde_json::from_value(entry["ProgramArguments"].clone())?,
        vars: serde_json::from_value::<std::collections::BTreeMap<_, _>>(
            entry["EnvironmentVariables"].clone(),
        )?
        .into_iter()
        .collect(),
    })
}

/// The values of the tests hold nothing that systemd's quoting changes.
#[cfg(not(target_os = "macos"))]
fn read(file: &Path) -> Fallible<Entry> {
    let text = fs::read_to_string(file)?;
    assert!(text.contains("Restart=no"), "{text}");
    let quoted = |line: &str| -> Vec<String> {
        line.split('"')
            .skip(1)
            .step_by(2)
            .map(str::to_owned)
            .collect()
    };
    let mut entry = Entry {
        file: file.to_owned(),
        args: Vec::new(),
        vars: Vec::new(),
    };
    for line in text.lines() {
        if line.starts_with("ExecStart=") {
            // Only the program is quoted.
            entry.args = quoted(line);
            let rest = line.rsplit('"').next().unwrap_or_default();
            entry
                .args
                .extend(rest.split_whitespace().map(str::to_owned));
        } else if line.starts_with("Environment=") {
            for pair in quoted(line) {
                let (name, value) = pair.split_once('=').ok_or("no value")?;
                entry.vars.push((name.to_owned(), value.to_owned()));
            }
        }
    }
    Ok(entry)
}

/// Whether this machine can start anything at login. A container has no
/// systemd, and `init` says so.
fn supported(user: &User) -> Fallible<bool> {
    if cfg!(target_os = "macos") || Path::new("/run/systemd/system").is_dir() {
        return Ok(true);
    }
    let said = user.refused(&["init", "--at-login"])?;
    assert!(said.contains("systemd"), "{said}");
    Ok(false)
}

fn entry_of(ready: &Value) -> Fallible<Entry> {
    read(Path::new(
        ready["at_login"].as_str().ok_or("no login entry")?,
    ))
}

impl Entry {
    /// Runs it as a login does.
    fn log_in(&self, user: &User) -> Fallible<Child> {
        let (program, args) = self.args.split_first().ok_or("no program")?;
        Ok(Command::new(program)
            .args(args)
            .env_clear()
            .env("HOME", &user.env.home)
            .envs(self.vars.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?)
    }
}

#[test]
fn a_login_starts_the_node_as_the_user_left_it_until_turned_off() -> Fallible {
    let user = User::new()?;
    user.env.install_fake_claude()?;
    // The user's shell finds this Fabric through a link that an upgrade moves.
    let link = user.env.bin().join("fabric");
    std::os::unix::fs::symlink(user.env.fabric(), &link)?;
    if !supported(&user)? {
        return Ok(());
    }
    let plain = user.ok(&["init", "--json"])?;
    assert_eq!(plain["at_login"], Value::Null, "{plain}");
    let ready = user.ok(&["init", "--at-login", "--json"])?;
    let entry = entry_of(&ready)?;
    assert!(entry.file.starts_with(&user.env.home), "{:?}", entry.file);
    assert_eq!(entry.args[0], link.display().to_string());

    let (passed, said) = user.fabric(&["stop"])?;
    assert!(passed && said.contains("next login"), "{said}");
    let node = entry.log_in(&user)?;
    let started = Instant::now();
    while user.refused(&["node", "id"]).is_ok() {
        assert!(started.elapsed() < Duration::from_secs(20), "no node");
        std::thread::sleep(Duration::from_millis(50));
    }
    // A second login, while that node runs, changes nothing.
    assert!(
        finish(entry.log_in(&user)?, Duration::from_secs(20))?
            .status
            .success()
    );
    // The node finds the agent that only the user's shell knew.
    let found = user.ok(&["init", "--check", "--json"])?;
    assert_eq!(found["agents"], serde_json::json!(["claude"]), "{found}");
    user.ok(&["stop", "--json"])?;
    assert!(finish(node, Duration::from_secs(20))?.status.success());

    let off = user.ok(&["init", "--at-login", "off", "--json"])?;
    assert_eq!(off["at_login"], Value::Null, "{off}");
    assert!(!entry.file.exists());
    assert!(user.refused(&["node", "id"])?.contains("No Fabric node"));
    user.ok(&["init", "--at-login", "off", "--json"])?;
    Ok(())
}

#[test]
fn a_login_does_not_start_unfinished_jobs() -> Fallible {
    let user = User::new()?;
    user.env.install_fake_claude()?;
    if !supported(&user)? {
        return Ok(());
    }
    let entry = entry_of(&user.ok(&["init", "--at-login", "--json"])?)?;
    let repo = user.env.repo.display().to_string();
    // No Codex is installed, so this job waits.
    let run = ["run", "--repo", &repo, "--harness", "codex"];
    user.ok(&[&run[..], &["--goal", "wait", "--json"]].concat())?;
    user.ok(&["stop", "--json"])?;
    let ended = finish(entry.log_in(&user)?, Duration::from_secs(20))?;
    assert!(ended.status.success(), "a refusal is no failure to retry");
    let said = user.refused(&["node", "id"])?;
    assert!(said.contains("did not start at the last login"), "{said}");
    assert!(said.contains("1 unfinished job"), "{said}");
    assert!(said.contains("fabric init --resume"), "{said}");

    // Once it runs again there is nothing left to say.
    user.ok(&["init", "--resume", "--json"])?;
    user.ok(&["stop", "--json"])?;
    assert!(!user.refused(&["node", "id"])?.contains("last login"));
    Ok(())
}

#[test]
fn a_login_entry_whose_program_is_gone_is_named() -> Fallible {
    let user = User::new()?;
    user.env.install_fake_claude()?;
    if !supported(&user)? {
        return Ok(());
    }
    let old = user.env.root.join("old-fabric");
    fs::copy(user.env.fabric(), &old)?;
    let mut command = user.env.command(&old, &user.state);
    command
        .args(["init", "--at-login"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    assert!(
        finish(command.spawn()?, Duration::from_mins(1))?
            .status
            .success()
    );
    fs::remove_file(&old)?;
    let gone = OsString::from(&old).to_string_lossy().into_owned();
    for said in [user.fabric(&["init"])?.1, {
        user.ok(&["stop", "--json"])?;
        user.refused(&["node", "id"])?
    }] {
        assert!(said.contains(&gone), "{said}");
        assert!(said.contains("fabric init --at-login"), "{said}");
    }
    user.ok(&["init", "--at-login", "--json"])?;
    assert!(!user.fabric(&["init"])?.1.contains(&gone));
    Ok(())
}
