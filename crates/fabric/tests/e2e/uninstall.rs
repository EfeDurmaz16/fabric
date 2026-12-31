//! `fabric uninstall` removes what the installer put on the machine and
//! nothing else, and not while anything works there.
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::process::Stdio;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::update::Machine;
use crate::world::{Fallible, Node, Wire, alive, finish, text};
use crate::{AGENT, new_job};

const LINE: &str = "export PATH=\"$HOME/.local/bin:$PATH\" # Added by the Fabric installer\n";

#[test]
fn uninstall_takes_only_what_the_installer_put_there() -> Fallible {
    let machine = Machine::new()?;
    let home = &machine.env.home;
    fs::DirBuilder::new().mode(0o700).create(&machine.state)?;
    fs::write(machine.state.join("node.key"), "key")?;
    fs::write(machine.bin.join("claude"), "")?;
    // The user's own dashboard, over the installed one.
    fs::write(machine.bin.join("fabric-dashboard"), "mine")?;
    let zshrc = home.join(".zshrc");
    let mine = "alias a=b\nexport PATH=\"$HOME/.local/bin:$PATH\"\n\nlast";
    fs::write(&zshrc, mine.replacen('\n', &format!("\n{LINE}"), 1))?;
    fs::set_permissions(&zshrc, fs::Permissions::from_mode(0o600))?;
    fs::write(home.join("dotfiles"), LINE)?;
    std::os::unix::fs::symlink("dotfiles", home.join(".bashrc"))?;

    machine.ok(&["skills", "add"])?;
    let skill = |of: &str| home.join(of).join("skills/fabric/SKILL.md");
    let edited = skill(".agents");
    fs::write(&edited, "mine")?;

    let before = fs::read(&zshrc)?;
    let asked = machine.refused(&["uninstall", "--non-interactive"])?;
    for part in [
        "fabric uninstall --non-interactive --yes",
        "the PATH line in",
        "changed since",
        "which is a symlink",
        "identity key",
        "claude",
    ] {
        assert!(asked.contains(part), "no {part:?} in:\n{asked}");
    }
    assert_eq!(fs::read(&zshrc)?, before);
    assert!(machine.bin.join("fabric").exists());

    let said = machine.ok(&["uninstall", "--yes", "--json"])?;
    let done: Value = crate::placement::answer(&said)?;
    assert_eq!(done["outcome"], "removed", "{done}");
    assert_eq!(done["state_deleted"], false, "{done}");
    assert!(!machine.bin.join("fabric").exists());
    assert!(!machine.receipt.exists());
    assert!(!skill(".claude").exists());
    assert_eq!(fs::read_to_string(&edited)?, "mine");
    assert_eq!(fs::read_to_string(&zshrc)?, mine);
    assert_eq!(fs::metadata(&zshrc)?.permissions().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(home.join("dotfiles"))?, LINE);
    assert_eq!(
        fs::read_to_string(machine.bin.join("fabric-dashboard"))?,
        "mine"
    );
    assert!(machine.bin.join("claude").exists());
    assert!(machine.state.join("node.key").exists());
    Ok(())
}

/// Runs its arguments in a new terminal and types a line for each `?` or
/// `:` prompt, from the lines on standard input.
pub const TERMINAL: &str = r#"
import os, pty, sys
answers = sys.stdin.read().splitlines()
pid, tty = pty.fork()
if pid == 0:
    os.execv(sys.argv[1], sys.argv[1:])
said, asked = b"", 0
while True:
    try:
        part = os.read(tty, 4096)
    except OSError:
        break
    if not part:
        break
    said += part
    prompts = said.count(b"[y/N]") + said.count(b"type delete:")
    while asked < prompts:
        os.write(tty, answers[asked].encode() + b"\n")
        asked += 1
print(said.decode())
sys.exit(os.waitstatus_to_exitcode(os.waitpid(pid, 0)[1]))
"#;

#[test]
fn uninstall_asks_in_a_terminal_and_twice_for_the_state() -> Fallible {
    let machine = Machine::new()?;
    fs::DirBuilder::new().mode(0o700).create(&machine.state)?;
    fs::write(machine.state.join("node.key"), "key")?;
    let fabric = machine.bin.join("fabric");
    let answer = |typed: &str| -> Fallible<(bool, String)> {
        let mut child = machine
            .env
            .command("python3", &machine.state)
            .args(["-c", TERMINAL])
            .arg(&fabric)
            .args(["uninstall", "--delete-state"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        child
            .stdin
            .take()
            .ok_or("no pipe")?
            .write_all(typed.as_bytes())?;
        let output = finish(child, Duration::from_mins(1))?;
        Ok((output.status.success(), text(&output)))
    };
    for no in ["\n", "y\ny\n"] {
        let (passed, said) = answer(no)?;
        assert!(!passed && said.contains("Nothing was removed."), "{said}");
        assert!(fabric.exists() && machine.state.exists());
    }
    let (passed, said) = answer("y\ndelete\n")?;
    assert!(passed, "{said}");
    assert!(!fabric.exists() && !machine.state.exists());
    Ok(())
}

#[test]
fn uninstall_waits_for_the_node_and_for_an_agent_it_left() -> Fallible {
    let mut machine = Machine::new()?;
    let mut node = Node::new(&machine.env, "owner", Wire::TcpTls)?;
    node.start(None)?;
    node.state().clone_into(&mut machine.state);
    let job = new_job(&machine.env, &node, AGENT)?;
    let (mut cli, agent) = node.run_lingering(&job)?;

    let said = machine.refused(&["uninstall", "--yes", "--delete-state"])?;
    assert!(said.contains("run fabric stop,"), "{said}");
    node.kill()?;
    let said = machine.refused(&["uninstall", "--yes", "--delete-state"])?;
    assert!(said.contains(&format!("kill {agent},")), "{said}");
    assert!(alive(agent));

    let process = rustix::process::Pid::from_raw(agent).ok_or("no pid")?;
    rustix::process::kill_process_group(process, rustix::process::Signal::KILL)?;
    cli.wait()?;
    let started = Instant::now();
    while alive(agent) {
        if started.elapsed() > Duration::from_secs(10) {
            return Err("the agent did not end".into());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    machine.ok(&["uninstall", "--yes", "--delete-state"])?;
    assert!(!machine.state.exists());
    assert!(!machine.bin.join("fabric").exists());
    // The files of the job are the user's.
    assert!(machine.env.work(&job).is_dir());
    Ok(())
}

#[test]
fn delete_state_refuses_what_may_not_be_only_fabrics() -> Fallible {
    let mut machine = Machine::new()?;
    let ask = ["uninstall", "--yes", "--delete-state"];
    // Any directory, such as one FABRIC_HOME names by mistake.
    fs::DirBuilder::new().mode(0o700).create(&machine.state)?;
    fs::write(machine.state.join("thesis"), "")?;
    assert!(machine.refused(&ask)?.contains("does not delete it"));
    fs::write(machine.state.join("node.key"), "key")?;
    let work = machine.state.join("jobs/one/work");
    fs::create_dir_all(&work)?;
    assert!(machine.refused(&ask)?.contains("files a job worked on"));
    machine.state.clone_from(&machine.env.home);
    fs::write(machine.state.join("node.key"), "key")?;
    fs::set_permissions(&machine.state, fs::Permissions::from_mode(0o700))?;
    assert!(machine.refused(&ask)?.contains("does not delete it"));
    assert!(work.is_dir());
    assert!(machine.bin.join("fabric").exists());
    Ok(())
}
