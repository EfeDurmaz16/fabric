//! `fabric add` with two real nodes. `ssh` is a fake that runs what it is
//! sent under another home here (`fixtures/fake_ssh.rs`), so nothing leaves
//! the machine. The other machine's `fabric` keeps what `fabric invite`
//! prints in `said`, so a test can look for the code everywhere else.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::init::User;
use crate::invite::{holds, string};
use crate::placement::answer;
use crate::uninstall::TERMINAL;
use crate::update::Machine;
use crate::world::{Fallible, WARM_GUARD, alive, finish, text, write_executable};

const HERE: &str = env!("CARGO_PKG_VERSION");
const BOX: &str = "me@box.example";

/// A laptop with an installed Fabric, and a server it can `ssh` into.
struct Lab {
    laptop: Machine,
    server: User,
    ssh: PathBuf,
}

impl Lab {
    fn new() -> Fallible<Self> {
        let laptop = Machine::new()?;
        let env = &laptop.env;
        env.install_fake_claude()?;
        let ssh = env.root.join("ssh");
        let home = ssh.join("home");
        fs::create_dir_all(home.join(".local/bin"))?;
        env.install(
            "ssh",
            &format!(
                "#!/bin/sh\n{WARM_GUARD}FAKE_SSH='{}' exec '{}' \"$@\"\n",
                ssh.display(),
                env!("CARGO_BIN_EXE_fabric-fake-ssh")
            ),
        )?;
        write_executable(
            &ssh.join("fabric"),
            format!(
                "#!/bin/sh\n{WARM_GUARD}real='{}'\n[ \"$1\" != invite ] || {{ \"$real\" \"$@\" | tee -a \"$FAKE_SSH/said\"; exit; }}\nexec \"$real\" \"$@\"\n",
                env.fabric().display()
            )
            .as_bytes(),
        )?;
        // Installed, and signed out.
        write_executable(
            &home.join(".local/bin/claude"),
            format!("#!/bin/sh\n{WARM_GUARD}[ \"$1\" = --version ] || exit 1\necho '2.1.294 (Claude Code)'\n").as_bytes(),
        )?;
        let server = User {
            env: Arc::clone(env),
            state: home.join(".fabric"),
        };
        Ok(Self {
            laptop,
            server,
            ssh,
        })
    }

    /// Puts Fabric on the server, as its user would.
    fn with_fabric() -> Fallible<Self> {
        let lab = Self::new()?;
        let there = lab.ssh.join("home/.local/bin/fabric");
        fs::copy(lab.ssh.join("fabric"), there)?;
        Ok(lab)
    }

    /// The installer this release would publish.
    fn publish(&self) -> Fallible {
        fs::write(
            self.ssh.join("install.sh"),
            format!(
                "release=v{HERE}\n[ \"$1\" = --non-interactive ] || exit 1\ncp \"$FAKE_SSH/fabric\" \"$HOME/.local/bin/fabric\"\n"
            ),
        )?;
        let at = self.ssh.display();
        self.laptop.env.install(
            "curl",
            &format!(
                "#!/bin/sh\n{WARM_GUARD}echo \"$*\" >>'{at}/curl.log'\ncat '{at}/install.sh'\n"
            ),
        )
    }

    fn fabric(&self, args: &[&str]) -> Fallible<(Option<i32>, String)> {
        let mut command = self
            .laptop
            .env
            .command(self.laptop.bin.join("fabric"), &self.laptop.state);
        command
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let output = finish(command.spawn()?, Duration::from_mins(2))?;
        Ok((output.status.code(), text(&output)))
    }

    fn ok(&self, args: &[&str]) -> Fallible<Value> {
        let (code, said) = self.fabric(args)?;
        if code != Some(0) {
            return Err(format!("fabric {} failed:\n{said}", args.join(" ")).into());
        }
        answer(&said)
    }

    /// The failure of `args`, which end with `exit`.
    fn fails(&self, args: &[&str], exit: i32) -> Fallible<Value> {
        let (code, said) = self.fabric(args)?;
        if code != Some(exit) {
            return Err(format!("fabric {} ended {code:?}:\n{said}", args.join(" ")).into());
        }
        answer(&said)
    }

    /// Each run of `ssh`, as its arguments.
    fn runs(&self) -> Vec<Vec<String>> {
        let log = fs::read_to_string(self.ssh.join("log")).unwrap_or_default();
        log.lines()
            .filter_map(|line| serde_json::from_str(line).ok())
            .collect()
    }

    fn tunnels(&self) -> Fallible<Value> {
        let saved = fs::read(self.laptop.state.join("tunnels"))?;
        Ok(serde_json::from_slice(&saved)?)
    }

    /// The process of the one tunnel.
    fn tunnel_pid(&self) -> Fallible<i32> {
        let saved = self.tunnels()?;
        let pid = saved[0]["ssh"]["pid"].as_i64();
        Ok(i32::try_from(pid.ok_or("no ssh runs")?)?)
    }

    fn peer(&self) -> Fallible<Value> {
        Ok(self.ok(&["node", "ls", "--json"])?["peers"][0].clone())
    }
}

impl Drop for Lab {
    fn drop(&mut self) {
        let _ = self.fabric(&["stop", "--force"]);
    }
}

fn kill(pid: i32) -> Fallible {
    let process = rustix::process::Pid::from_raw(pid).ok_or("no pid")?;
    rustix::process::kill_process(process, rustix::process::Signal::KILL)?;
    Ok(())
}

fn until(what: &str, mut done: impl FnMut() -> Fallible<bool>) -> Fallible {
    let started = Instant::now();
    while !done()? {
        if started.elapsed() > Duration::from_secs(20) {
            return Err(format!("{what} did not happen").into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}

fn listen(state: &Path) -> Fallible<String> {
    let saved = fs::read(state.join("serve.json"))?;
    string(&serde_json::from_slice(&saved)?, "listen")
}

#[test]
fn a_server_joins_over_ssh_and_its_code_is_in_no_argument_or_file() -> Fallible {
    let lab = Lab::with_fabric()?;
    let (code, said) = lab.fabric(&["add", BOX, "--yes", "--json"])?;
    assert_eq!(code, Some(0), "{said}");
    let added = answer(&said)?;
    assert_eq!(added["destination"], BOX, "{added}");
    let claude = &added["agents"][0];
    assert_eq!(claude["signed_in"], false, "{added}");
    let program = lab.ssh.join("home/.local/bin/claude");
    assert_eq!(
        claude["sign_in"],
        format!("ssh -t {BOX} {}", program.display()),
        "{added}"
    );
    // Work can go both ways, and neither machine opened a port, or will.
    let laptop = string(&lab.ok(&["node", "id", "--json"])?["node"], "node")?;
    lab.server.ok(&["node", "ping", &laptop, "--json"])?;
    for state in [&lab.laptop.state, &lab.server.state] {
        assert!(listen(state)?.starts_with("127.0.0.1:"));
    }
    let server = lab.server.ok(&["node", "id", "--json"])?;
    let now = string(&server["node"], "listen")?;
    assert_eq!(now, listen(&lab.server.state)?);
    lab.server.refused(&["invite"])?;
    let peer = lab.peer()?;
    assert_eq!(peer["tunnel"], json!({ "destination": BOX }), "{peer}");

    let spied = fs::read_to_string(lab.ssh.join("said"))?;
    let code = spied
        .lines()
        .find_map(|line| string(&serde_json::from_str(line).ok()?, "code").ok())
        .ok_or("no code was made")?;
    assert!(!said.contains(&code));
    fs::remove_file(lab.ssh.join("said"))?;
    assert!(!holds(&lab.laptop.env.root, code.as_bytes())?);
    for run in lab.runs() {
        let line = run.join(" ");
        assert!(!line.contains("HostKey") && !line.contains("KnownHosts"));
        assert!(run.iter().any(|arg| arg == "-oBatchMode=yes"), "{line}");
        assert_eq!(
            run[run.iter().position(|arg| arg == "--").ok_or("no --")? + 1],
            BOX
        );
    }

    // Again changes nothing. Removing it ends the connection for good.
    let again = lab.ok(&["add", BOX, "--json"])?;
    assert_eq!(again["changed"], json!([]), "{again}");
    let ssh = lab.tunnel_pid()?;
    let removed = lab.ok(&["node", "rm", &string(&added, "node")?, "--json"])?;
    assert_eq!(removed["node"]["tunnel"], BOX, "{removed}");
    assert!(!alive(ssh));
    assert_eq!(lab.tunnels()?, json!([]));
    Ok(())
}

#[test]
fn a_connection_that_dies_comes_back_and_ends_with_the_node() -> Fallible {
    let lab = Lab::with_fabric()?;
    let node = string(&lab.ok(&["add", BOX, "--yes", "--json"])?, "node")?;
    let first = lab.tunnel_pid()?;
    kill(first)?;
    // Nobody asks for it.
    until("a new connection", || {
        Ok(lab.tunnel_pid().is_ok_and(|pid| pid != first) && lab.peer()?["connected"] == true)
    })?;

    // While ssh is turned away, the reason is told and not a guess.
    fs::write(
        lab.ssh.join("refuse"),
        "me@box: Permission denied (publickey).",
    )?;
    kill(lab.tunnel_pid()?)?;
    until("the reason", || {
        let down = lab.peer()?["tunnel"]["down"].clone();
        Ok(down
            .as_str()
            .is_some_and(|why| why.contains("Permission denied")))
    })?;
    let failed = lab.fails(&["node", "ping", &node, "--json"], 83)?;
    assert!(
        string(&failed, "message")?.contains("Permission denied"),
        "{failed}"
    );
    fs::remove_file(lab.ssh.join("refuse"))?;
    lab.ok(&["node", "ping", &node, "--json"])?;

    // A node that was killed leaves its ssh, and the next one ends it. The
    // server comes back at the port it had.
    let orphan = lab.tunnel_pid()?;
    let saved: Value = serde_json::from_slice(&fs::read(lab.laptop.state.join("serve.json"))?)?;
    kill(i32::try_from(saved["pid"].as_i64().ok_or("no pid")?)?)?;
    lab.server.reboot()?;
    assert!(alive(orphan));
    lab.server.ok(&["init", "--json"]).ok();
    lab.ok(&["init", "--json"])?;
    assert!(!alive(orphan));
    lab.ok(&["node", "ping", &node, "--json"])?;

    let last = lab.tunnel_pid()?;
    let stopped = lab.ok(&["stop", "--json"])?;
    assert_eq!(stopped["ssh_machines"], json!([BOX]), "{stopped}");
    assert!(!alive(last));
    Ok(())
}

/// The server is the backup, and only the tunnel leads there. The start ends
/// the `ssh` of the run before and opens a new one, which takes a second. The
/// laptop asks after that.
#[test]
fn a_backup_behind_a_tunnel_is_asked_once_the_tunnel_is_open() -> Fallible {
    let lab = Lab::with_fabric()?;
    let node = string(&lab.ok(&["add", BOX, "--yes", "--json"])?, "node")?;
    lab.ok(&["backup", &node, "--json"])?;
    until("the first copy", || {
        let said = lab.ok(&["backup", "--json"])?;
        Ok(said["backup"]["backup"]["copied_at_ms"].is_u64())
    })?;
    let saved: Value = serde_json::from_slice(&fs::read(lab.laptop.state.join("serve.json"))?)?;
    kill(i32::try_from(saved["pid"].as_i64().ok_or("no pid")?)?)?;
    let taken = lab.server.ok(&["takeover", "--yes", "--json"])?;
    assert_eq!(taken["takeover"]["how"], "lost", "{taken}");

    fs::write(lab.ssh.join("slow-tunnel"), "")?;
    let log = lab.laptop.env.root.join("serve.log");
    let said = fs::File::create(&log)?;
    let mut serve = lab
        .laptop
        .env
        .command(lab.laptop.bin.join("fabric"), &lab.laptop.state)
        .args(["serve", "--listen", &string(&saved, "listen")?])
        .stdout(Stdio::null())
        .stderr(said)
        .spawn()?;
    until("the start", || {
        Ok(fs::read_to_string(&log)?.contains("node started"))
    })?;
    let project = lab.laptop.env.root.join("project");
    fs::create_dir(&project)?;
    fs::write(project.join("hello.txt"), "hello\n")?;
    let project = project.to_str().ok_or("project")?;
    let run = ["run", "--repo", project, "--include", "hello.txt"];
    let run = lab.fabric(&[&run[..], &["--goal", "too late", "--json"]].concat());
    lab.ok(&["stop", "--force", "--json"])?;
    serve.wait()?;
    let (code, said) = run?;
    assert!(code != Some(0) && said.contains(&node), "{code:?}: {said}");
    let log = fs::read_to_string(log)?;
    // A dial before that tries QUIC, which no tunnel carries.
    assert!(!log.contains("falling back"), "{log}");
    assert!(!log.contains("the backup does not answer"), "{log}");
    Ok(())
}

#[test]
fn a_run_cut_short_is_finished_by_the_same_command() -> Fallible {
    let lab = Lab::new()?;
    lab.publish()?;
    fs::write(lab.ssh.join("refuse-tunnel"), "Connection reset by peer")?;
    let cut = lab.fails(&["add", BOX, "--yes", "--json"], 83)?;
    assert_eq!(cut["reason"], "ssh_failed", "{cut}");
    assert_eq!(cut["data"]["step"], "keep an SSH connection to it", "{cut}");
    let changed = cut["data"]["changed"].as_array().ok_or("no list")?;
    assert_eq!(changed.len(), 3, "{cut}");
    assert_eq!(
        cut["next"][0]["argv"],
        json!(["fabric", "add", BOX]),
        "{cut}"
    );
    assert_eq!(lab.tunnels()?, json!([]));

    fs::remove_file(lab.ssh.join("refuse-tunnel"))?;
    let server = lab.server.pid();
    let done = lab.ok(&["add", BOX, "--yes", "--json"])?;
    assert_eq!(
        done["changed"],
        json!(["paired the two machines"]),
        "{done}"
    );
    assert_eq!(lab.server.pid(), server);
    let fetched = fs::read_to_string(lab.ssh.join("curl.log"))?;
    assert_eq!(fetched.lines().count(), 1, "{fetched}");
    Ok(())
}

#[test]
fn a_wrong_destination_runs_nothing() -> Fallible {
    let lab = Lab::with_fabric()?;
    for bad in [
        "-oProxyCommand=touch /tmp/x",
        "me@-oProxyCommand=x",
        "box;id",
        "box:22",
    ] {
        let failed = lab.fails(&["add", "--yes", "--json", "--", bad], 2)?;
        assert_eq!(failed["reason"], "invalid_arguments", "{failed}");
    }
    assert!(lab.runs().is_empty());

    fs::write(
        lab.ssh.join("refuse"),
        "ssh: Could not resolve hostname box.example: nodename nor servname provided",
    )?;
    let failed = lab.fails(&["add", BOX, "--yes", "--json"], 83)?;
    assert_eq!(failed["reason"], "ssh_failed", "{failed}");
    let message = string(&failed, "message")?;
    assert!(message.contains("Could not resolve hostname"), "{failed}");
    assert!(message.contains("Nothing was changed."), "{failed}");
    assert!(!lab.laptop.state.exists() && !lab.server.state.exists());
    Ok(())
}

#[test]
fn without_a_yes_neither_machine_changes() -> Fallible {
    let lab = Lab::new()?;
    lab.publish()?;
    let planned = lab.ok(&["add", BOX, "--plan", "--json"])?;
    assert_eq!(planned["install"], true, "{planned}");
    assert_eq!(planned["start"], true, "{planned}");
    let asked = lab.fails(&["add", BOX, "--json"], 84)?;
    assert_eq!(asked["reason"], "confirmation_required", "{asked}");
    assert_eq!(asked["data"]["plan"], planned["plan"], "{asked}");
    assert_eq!(
        asked["next"][0]["argv"],
        json!(["fabric", "add", BOX, "--json", "--yes"]),
        "{asked}"
    );

    let env = &lab.laptop.env;
    let mut child = env
        .command("python3", &lab.laptop.state)
        .args(["-c", TERMINAL])
        .arg(lab.laptop.bin.join("fabric"))
        .args(["add", BOX])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    std::io::Write::write_all(&mut child.stdin.take().ok_or("no pipe")?, b"n\n")?;
    let output = finish(child, Duration::from_mins(1))?;
    let said = text(&output);
    assert!(!output.status.success(), "{said}");
    assert!(said.contains("Nothing was changed."), "{said}");

    assert!(!lab.laptop.state.exists() && !lab.server.state.exists());
    assert!(!lab.ssh.join("home/.local/bin/fabric").exists());
    Ok(())
}
