//! Direct submissions survive CLI exit and keep conflicting edits independent.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use fabric_core::id::ChunkId;

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire, finish, git};

#[test]
fn direct_batch_reconnects_and_compares_without_publishing() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    env.install(
        "codex",
        r#"#!/bin/sh
if [ "$1" = exec ]; then
    # Real codex exec refuses a file snapshot without this flag, and
    # needs workspace writes to produce the requested edits.
    test ! -e .git || exit 41
    test "$2" = --skip-git-repo-check || exit 42
    edit=no
    selected=no
    for arg do
        last=$arg
        if [ "$arg" = 'sandbox_mode="workspace-write"' ]; then edit=yes; fi
        if [ "$arg" = 'model="example-model"' ]; then selected=yes; fi
    done
    test "$selected" = yes || exit 44
    test "$edit" = yes || exit 43
    printf '%s\n' "$last" > hello.txt
fi
exec fixture-codex "$@"
"#,
    )?;
    node.daemon_env("FAKE_CODEX_BURST_DELAY", "0.3".into());
    node.start(None)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    let input = project.join("hello.txt");
    fs::write(&input, "original\n")?;
    let mut args = vec![
        "run",
        "--repo",
        project.to_str().ok_or("path")?,
        "--include",
        "hello.txt",
        "--goal",
        "first",
        "--goal",
        "second",
        "--model",
        "example-model",
        "--operation-key",
        "pilot",
        "--json",
    ];
    args.push("--plan");
    let preview = answer(&node.ok(&args)?)?;
    args.pop();
    assert_eq!(preview["submitted"], false);
    assert_eq!(preview["model"], "example-model");
    assert_eq!(
        answer(&node.ok(&["ps", "--json"])?)?["jobs"],
        serde_json::json!([])
    );
    let admission = answer(&node.ok(&args)?)?;
    assert_eq!(admission["batch"], preview["batch"]);
    let batch = admission["batch"].as_str().ok_or("missing batch")?;
    let prefix = &batch[..12];
    let result = answer(&node.ok(&["ps", prefix, "--watch", "--json"])?)?;
    assert_eq!(result["batch"], batch);
    assert_eq!(result["succeeded"], 2, "{result}");
    assert_eq!(result["jobs"], admission["jobs"]);
    assert_eq!(admission, answer(&node.ok(&args)?)?);
    let diff = answer(&node.ok(&["diff", batch, "--json"])?)?;
    assert_eq!(diff, answer(&node.ok(&["diff", prefix, "--json"])?)?);
    assert_eq!(diff["overlaps"], serde_json::json!(["hello.txt"]), "{diff}");
    for (i, expected) in ["first", "second"].iter().enumerate() {
        let row = &diff["alternatives"][i];
        assert_eq!(row["job"], admission["jobs"][i]);
        assert!(row["changes"].to_string().contains(expected), "{diff}");
    }
    assert_eq!(fs::read_to_string(&input)?, "original\n");
    let mut different = args.clone();
    let i = different
        .iter()
        .position(|arg| *arg == "--model")
        .ok_or("model")?;
    different[i + 1] = "a-different-model";
    node.fails(&different)?;
    fs::write(input, "changed\n")?;
    node.fails(&args)?;
    assert_eq!(
        answer(&node.ok(&["ps", "--json"])?)?["jobs"]
            .as_array()
            .ok_or("jobs")?
            .len(),
        2
    );
    Ok(())
}

fn commit(project: &Path) -> Fallible {
    git(project, &["add", "-A", "."])?;
    git(project, &["commit", "-q", "-m", "next"])
}

/// The base of a run that made it again is another snapshot, so an equal one
/// shows that nothing was imported. Whatever stands in the way of that ends in
/// an ordinary import, and the run says nothing about it.
#[test]
fn a_commit_that_was_seen_is_not_imported_again() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    env.install_fake_codex()?;
    node.start(None)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    git(&project, &["init", "-q", "-b", "main"])?;
    for name in ["kept", "edited", "deleted"] {
        fs::write(project.join(name), format!("{name}\n"))?;
    }
    commit(&project)?;
    let path = project.to_str().ok_or("path")?;
    let args = |goal| ["run", "--repo", path, "--goal", goal, "--json"];
    let run = |goal| answer(&node.ok(&args(goal))?);
    let succeeds = |run: &serde_json::Value| -> Fallible {
        let batch = run["batch"].as_str().ok_or("batch")?;
        let ended = answer(&node.ok(&["ps", batch, "--watch", "--json"])?)?;
        assert_eq!(ended["succeeded"], 1, "{ended}");
        Ok(())
    };
    let first = run("first")?;
    let second = run("second")?;
    assert_eq!(second["base"], first["base"]);

    fs::write(project.join("edited"), "after\n")?;
    fs::remove_file(project.join("deleted"))?;
    commit(&project)?;
    let changed = run("third")?;
    assert_ne!(changed["base"], first["base"]);
    let fourth = run("fourth")?;
    assert_eq!(fourth["base"], changed["base"]);
    // The last capture of a job would store the object removed below again.
    for run in [&first, &second, &changed, &fourth] {
        succeeds(run)?;
    }
    let work = env.work(changed["jobs"][0].as_str().ok_or("job")?);
    assert_eq!(fs::read_to_string(work.join("kept"))?, "kept\n");
    assert_eq!(fs::read_to_string(work.join("edited"))?, "after\n");
    assert!(!work.join("deleted").exists());

    // An object the snapshot needs is gone. The import writes it again.
    let id = ChunkId::of(b"kept\n").to_string();
    let object = node.state().join("store/objects").join(&id[..2]).join(&id);
    fs::remove_file(&object)?;
    let healed = run("fifth")?;
    assert_ne!(healed["base"], changed["base"]);
    assert!(object.is_file());

    // Two runs at once, of a commit neither has seen.
    fs::write(project.join("edited"), "again\n")?;
    commit(&project)?;
    let both = [node.spawn(&args("sixth"))?, node.spawn(&args("seventh"))?];
    for child in both {
        let output = finish(child, Duration::from_mins(1))?;
        assert!(output.status.success(), "{output:?}");
    }
    let last = run("eighth")?;
    assert_eq!(run("ninth")?["base"], last["base"]);

    // What was learned cannot be written, as on a full disk.
    let sources = node.state().join("sources");
    fs::set_permissions(&sources, fs::Permissions::from_mode(0o500))?;
    fs::write(project.join("edited"), "at last\n")?;
    commit(&project)?;
    let output = finish(node.spawn(&args("tenth"))?, Duration::from_mins(1))?;
    fs::set_permissions(&sources, fs::Permissions::from_mode(0o700))?;
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");

    // A scope takes each goal's files out of the whole selection.
    let scope = project.join(".git/fabric-scope.json");
    fs::write(&scope, r#"{"goals":[["kept"]]}"#)?;
    fs::set_permissions(&scope, fs::Permissions::from_mode(0o600))?;
    let scoped = run("eleventh")?;
    succeeds(&scoped)?;
    let work = env.work(scoped["jobs"][0].as_str().ok_or("job")?);
    assert_eq!(fs::read_to_string(work.join("kept"))?, "kept\n");
    assert!(!work.join("edited").exists());
    Ok(())
}

#[test]
fn model_selection_is_validated_and_part_of_the_default_batch() -> Fallible {
    let env = Env::new()?;
    let node = Node::new(&env, "owner", Wire::TcpTls)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    fs::write(project.join("hello.txt"), "original\n")?;
    let args = [
        "run",
        "--repo",
        project.to_str().ok_or("path")?,
        "--include",
        "hello.txt",
        "--goal",
        "test",
        "--plan",
        "--json",
    ];
    let preview = |more: &[&str]| answer(&node.ok(&[&args[..], more].concat())?);
    let default = preview(&[])?;
    let first = preview(&["--model", "model-a"])?;
    let second = preview(&["--model", "model-b"])?;
    assert_ne!(first["batch"], second["batch"]);
    assert_ne!(first["batch"], default["batch"]);
    assert_eq!(first["batch"], preview(&["--model", "model-a"])?["batch"]);
    node.fails(&[&args[..], &["--model", "bad name"]].concat())?;
    node.fails(&[&args[..], &["--model", "model-a", "--harness", "claude"]].concat())?;
    Ok(())
}

/// The fake harness cannot finish until the live CLI has shown the first
/// tool. An exit-time replay cannot satisfy this handshake.
#[test]
fn local_follow_shows_first_activity_while_the_harness_is_live() -> Fallible {
    use std::io::{BufRead, BufReader};
    use std::time::Duration;

    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    env.install(
        "codex",
        r#"#!/bin/sh
case "$1" in
  --version) echo 'codex-cli 0.155.1' ;;
  login) exit 0 ;;
  exec)
    echo '{"type":"thread.started","thread_id":"test-thread"}'
    echo '{"type":"item.started","item":{"type":"command_execution","command":"PRIVATE_TOOL"}}'
    echo '{"type":"item.completed","item":{"type":"agent_message","text":"PRIVATE_MESSAGE"}}'
    for i in $(seq 1 200); do
      if [ -f "$HOME/release" ]; then exit 0; fi
      sleep 0.1
    done
    exit 71 ;;
esac
"#,
    )?;
    node.daemon_env("FABRIC_LOG", "info".into());
    node.daemon_env("FABRIC_ACTIVITY_STREAM", "1".into());
    node.start(None)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    fs::write(project.join("hello.txt"), "original\n")?;
    let mut cli = node.spawn(&[
        "run",
        "--repo",
        project.to_str().ok_or("project")?,
        "--include",
        "hello.txt",
        "--goal",
        "PRIVATE_GOAL",
        "--follow",
    ])?;
    let stderr = cli.stderr.take().ok_or("stderr")?;
    let release = env.home.join("release");
    let reader = std::thread::spawn(move || -> std::io::Result<String> {
        let mut notes = String::new();
        for line in BufReader::new(stderr).lines() {
            let line = line?;
            if line.contains("first activity: tool started") {
                fs::write(&release, "")?;
            }
            notes.push_str(&line);
            notes.push('\n');
        }
        Ok(notes)
    });
    let output = crate::world::finish(cli, Duration::from_secs(30))?;
    let notes = reader.join().map_err(|_| "reading notes")??;
    assert!(output.status.success(), "{notes}");
    assert_eq!(notes.matches("first activity:").count(), 1);
    assert!(!notes.contains("PRIVATE"));
    let log = node.log();
    let events: Vec<_> = log
        .lines()
        .filter(|l| l.contains("managed first activity"))
        .collect();
    assert_eq!(events.len(), 1);
    assert!(events[0].contains("activity=ToolStarted"));
    assert!(!events[0].contains("PRIVATE"));
    let batch = notes
        .lines()
        .find_map(|line| line.strip_prefix("Batch "))
        .ok_or("batch")?;
    let replay = answer(&node.ok(&["ps", batch, "--watch", "--json"])?)?;
    assert_eq!(
        replay["outcomes"][0]["first_activity"]["kind"],
        "tool_started"
    );
    assert!(!replay.to_string().contains("PRIVATE"));
    let outcome = &replay["outcomes"][0];
    check_activity_filter(&node, outcome)
}

fn check_activity_filter(node: &Node, outcome: &serde_json::Value) -> Fallible {
    let filtered = std::process::Command::new("python3")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../scripts/fleet_events.py"
        ))
        .args([
            "--follow",
            outcome["job"].as_str().ok_or("job")?,
            outcome["attempt"].as_str().ok_or("attempt")?,
            "1",
        ])
        .stdin(fs::File::open(node.state().join("daemon.log"))?)
        .output()?;
    assert!(filtered.status.success());
    let projected = serde_json::Deserializer::from_slice(&filtered.stdout)
        .into_iter::<serde_json::Value>()
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0]["kind"], "tool_started");
    assert_eq!(projected[1]["kind"], "agent_message");
    assert_eq!(projected[1]["sequence"], 2);
    assert!(!String::from_utf8(filtered.stdout)?.contains("PRIVATE"));
    assert_eq!(
        projected[0]["launch_elapsed_ms"],
        outcome["first_activity"]["launch_elapsed_ms"]
    );
    Ok(())
}
