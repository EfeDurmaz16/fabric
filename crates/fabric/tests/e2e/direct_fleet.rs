//! Direct submissions survive CLI exit and keep conflicting edits independent.
use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::time::Duration;

use fabric_core::id::ChunkId;

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire, finish, git};

#[test]
fn direct_admission_checks_the_staged_files_before_submitting() -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    node.start(None)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    let input = project.join("hello.txt");
    fs::write(&input, "reviewed")?;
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
        "--no-restart",
        "--json",
        "--plan",
    ];
    let preview = answer(&node.ok(&args)?)?;
    let id = preview["batch"].as_str().ok_or("missing batch")?;
    args.pop();
    args.extend(["--expect-batch", id]);
    fs::write(&input, "unreviewed")?;
    let error = node.fails(&args)?;
    assert!(error.contains("batch changed since preview"), "{error}");
    assert_eq!(
        answer(&node.ok(&["ps", "--json"])?)?["jobs"],
        serde_json::json!([])
    );
    fs::write(input, "reviewed")?;
    let admission = answer(&node.ok(&args)?)?;
    assert_eq!(admission["batch"], id);
    node.ok(&["ps", id, "--watch", "--json"])?;
    Ok(())
}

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

/// A repository whose files a fleet edits, and its node.
struct Sender {
    env: Arc<Env>,
    node: Node,
    project: PathBuf,
}

impl Sender {
    /// The agent writes its goal to `made`.
    fn new() -> Fallible<Self> {
        let env = Env::new()?;
        let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
        env.install_fake_codex()?;
        fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
        env.install(
            "codex",
            "#!/bin/sh\nif [ \"$1\" = exec ]; then for arg do last=$arg; done; echo \"$last\" > made; fi\nexec fixture-codex \"$@\"\n",
        )?;
        // Without it the agent waits 5 s for a session file no fleet job has.
        node.daemon_env("FAKE_CODEX_BURST_DELAY", "0".into());
        node.start(None)?;
        let project = env.root.join("source");
        fs::create_dir(&project)?;
        git(&project, &["init", "-q", "-b", "main"])?;
        fs::write(project.join("kept"), "kept\n")?;
        let new = Self { env, node, project };
        new.commit("before\n")?;
        Ok(new)
    }

    fn commit(&self, edited: &str) -> Fallible {
        fs::write(self.project.join("edited"), edited)?;
        git(&self.project, &["add", "-A", "."])?;
        git(&self.project, &["commit", "-q", "-m", "next"])
    }

    fn send(&self, project: &Path, goals: &[&str]) -> Fallible<Child> {
        let mut args = vec!["run", "--repo", project.to_str().ok_or("path")?, "--json"];
        args.extend(goals.iter().flat_map(|goal| ["--goal", goal]));
        self.node.spawn(&args)
    }

    /// Runs the goals to their end and returns the base of the batch, its ID
    /// and its first job. The run must not say anything beside its answer.
    fn run(&self, project: &Path, goals: &[&str]) -> Fallible<[String; 3]> {
        let output = finish(self.send(project, goals)?, Duration::from_mins(1))?;
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        let run = answer(&String::from_utf8(output.stdout)?)?;
        let text = |value: &serde_json::Value| value.as_str().map(str::to_owned).ok_or("text");
        let [base, batch, job] = [
            text(&run["base"])?,
            text(&run["batch"])?,
            text(&run["jobs"][0])?,
        ];
        let ended = answer(&self.node.ok(&["ps", &batch, "--watch", "--json"])?)?;
        assert_eq!(ended["succeeded"], goals.len(), "{ended}");
        let work = self.env.work(&job);
        assert_eq!(fs::read_to_string(work.join("kept"))?, "kept\n");
        Ok([base, batch, job])
    }

    fn accept(&self, args: &[&str]) -> Fallible<serde_json::Value> {
        let output = self
            .env
            .command(self.env.fabric(), self.node.state())
            .current_dir(&self.project)
            .args([&["accept", "--json"], args].concat())
            .output()?;
        assert!(output.status.success(), "{output:?}");
        answer(&String::from_utf8(output.stdout)?)
    }
}

/// Every import makes another snapshot, so an equal base shows that nothing
/// was imported.
#[test]
fn a_commit_that_was_sent_is_not_imported_again() -> Fallible {
    let sender = Sender::new()?;
    let project = sender.project.as_path();
    let [first, ..] = sender.run(project, &["first"])?;
    let [base, batch, job] = sender.run(project, &["second"])?;
    assert_eq!(base, first);

    // Its result can be compared and accepted as any other.
    let diff = sender.node.ok(&["diff", &batch, "--json"])?;
    assert!(diff.contains("second") && diff.contains("made"), "{diff}");
    let accept = [batch.as_str(), "--job", &job];
    let preview = sender.accept(&accept)?;
    let digest = preview["digest"].as_str().ok_or("digest")?;
    sender.accept(&[&accept[..], &["--apply", digest]].concat())?;
    assert_eq!(fs::read_to_string(project.join("made"))?, "second\n");
    assert_eq!(fs::read_to_string(project.join("edited"))?, "before\n");
    fs::remove_file(project.join("made"))?;

    // Clean up what ended work left, and send the same files from another repository.
    sender.node.ok(&["gc", "--yes"])?;
    let clone = sender.env.root.join("clone");
    git(
        project,
        &["clone", "-q", ".", clone.to_str().ok_or("path")?],
    )?;
    assert_eq!(sender.run(&clone, &["third"])?[0], first);

    sender.commit("after\n")?;
    let [changed, _, job] = sender.run(project, &["fourth"])?;
    assert_ne!(changed, first);
    assert_eq!(
        fs::read_to_string(sender.env.work(&job).join("edited"))?,
        "after\n"
    );
    assert_eq!(sender.run(&clone, &["fifth"])?[0], first);

    // Two runs at once, of a commit that neither has seen.
    sender.commit("again\n")?;
    let both = [
        sender.send(project, &["sixth"])?,
        sender.send(project, &["seventh"])?,
    ];
    for child in both {
        let output = finish(child, Duration::from_mins(1))?;
        assert!(output.status.success(), "{output:?}");
    }
    let [last, ..] = sender.run(project, &["eighth"])?;
    assert_eq!(sender.run(project, &["ninth"])?[0], last);

    // A scope takes each goal's files out of the copy.
    let scope = project.join(".git/fabric-scope.json");
    fs::write(&scope, r#"{"goals":[["kept"]]}"#)?;
    fs::set_permissions(&scope, fs::Permissions::from_mode(0o600))?;
    let [.., job] = sender.run(project, &["tenth"])?;
    assert!(!sender.env.work(&job).join("edited").exists());
    Ok(())
}

/// Whatever is wrong with the remembered snapshot ends in an ordinary import,
/// and the run says nothing about it.
#[test]
fn a_snapshot_that_cannot_be_used_is_imported_again() -> Fallible {
    let mut sender = Sender::new()?;
    let project = sender.project.clone();
    let [first, ..] = sender.run(&project, &["first"])?;

    // An object is gone.
    let id = ChunkId::of(b"kept\n").to_string();
    let store = sender.node.state().join("store");
    let object = store.join("objects").join(&id[..2]).join(&id);
    fs::remove_file(&object)?;
    let [healed, ..] = sender.run(&project, &["second", "third"])?;
    assert_ne!(healed, first);
    assert!(object.is_file());
    assert_eq!(sender.run(&project, &["fourth"])?[0], healed);

    // The store is gone, and a run ended before its first job was admitted.
    // The same command finds its batch, which names a snapshot that is no more.
    let scope = project.join(".git/fabric-scope.json");
    fs::write(&scope, r#"{"goals":[["kept"]]}"#)?;
    fs::set_permissions(&scope, fs::Permissions::from_mode(0o600))?;
    sender.run(&project, &["scoped"])?;
    sender.node.kill()?;
    fs::remove_dir_all(&store)?;
    fs::remove_dir_all(sender.node.state().join("managed"))?;
    for file in fs::read_dir(sender.node.state().join("batches"))? {
        let file = file?.path();
        if let Ok(mut index) = serde_json::from_slice::<serde_json::Value>(&fs::read(&file)?) {
            index["jobs"] = serde_json::json!([]);
            fs::write(&file, index.to_string())?;
        }
    }
    sender.node.start(None)?;
    let refused = finish(sender.send(&project, &["scoped"])?, Duration::from_mins(1))?;
    assert!(!refused.status.success(), "{refused:?}");
    let reason = String::from_utf8(refused.stderr)?;
    assert!(reason.contains("does not hold snapshot"), "{reason}");
    fs::remove_file(&scope)?;
    let [refilled, ..] = sender.run(&project, &["fourth"])?;
    assert_ne!(refilled, healed);
    assert_eq!(sender.run(&project, &["fifth"])?[0], refilled);

    // The node is of another version, which may not look for the snapshot.
    let socket = sender.node.state().join("fabric.sock");
    let real = sender.node.state().join("real.sock");
    fs::rename(&socket, &real)?;
    let listener = UnixListener::bind(&socket)?;
    std::thread::spawn(move || {
        for client in listener.incoming().flatten() {
            let _ = relay(client, &real);
        }
    });
    let [older, ..] = sender.run(&project, &["sixth"])?;
    assert_ne!(older, refilled);

    // The snapshot cannot be remembered, as on a full disk.
    let sources = sender.node.state().join("sources");
    let mut slots = fs::read_dir(&sources)?.collect::<Result<Vec<_>, _>>()?;
    slots.retain(|slot| slot.path().is_file());
    let mode = |mode| fs::Permissions::from_mode(mode);
    for slot in &slots {
        fs::set_permissions(slot.path(), mode(0o400))?;
    }
    fs::set_permissions(&sources, mode(0o500))?;
    sender.commit("after\n")?;
    sender.run(&project, &["seventh"])?;
    fs::set_permissions(&sources, mode(0o700))?;
    Ok(())
}

/// Git no longer has a file that did not change, so a run that copied it would fail.
#[test]
fn another_commit_sends_only_the_files_that_changed() -> Fallible {
    let sender = Sender::new()?;
    let project = sender.project.as_path();
    sender.run(project, &["first"])?;
    let blob = |name: &str| -> Fallible<PathBuf> {
        let output = std::process::Command::new("git")
            .current_dir(project)
            .args(["rev-parse", &format!("HEAD:{name}")])
            .output()?;
        let id = String::from_utf8(output.stdout)?;
        let (shard, rest) = id.trim().split_at(2);
        Ok(project.join(".git/objects").join(shard).join(rest))
    };
    let (kept, aside) = (blob("kept")?, project.join(".git/aside"));
    let run_without_kept = |goal| -> Fallible<[String; 3]> {
        fs::rename(&kept, &aside)?;
        let ran = sender.run(project, &[goal]);
        fs::rename(&aside, &kept)?;
        ran
    };
    sender.commit("after\n")?;
    let [base, _, job] = run_without_kept("second")?;
    let edited = |job: &str| fs::read_to_string(sender.env.work(job).join("edited"));
    assert_eq!(edited(&job)?, "after\n");
    // The next one builds on it, and it is remembered as any other.
    sender.commit("again\n")?;
    let [next, _, job] = run_without_kept("third")?;
    assert_ne!(next, base);
    assert_eq!(edited(&job)?, "again\n");
    assert_eq!(sender.run(project, &["fourth"])?[0], next);

    // The node lost a file that is not copied, and then takes every file.
    let id = ChunkId::of(b"kept\n").to_string();
    let objects = sender.node.state().join("store/objects");
    let object = objects.join(&id[..2]).join(&id);
    fs::remove_file(&object)?;
    sender.commit("healed\n")?;
    let [.., job] = sender.run(project, &["fifth"])?;
    assert_eq!(edited(&job)?, "healed\n");
    assert!(object.is_file());

    // A scope takes each goal's files out of the whole copy.
    sender.commit("scoped\n")?;
    let scope = project.join(".git/fabric-scope.json");
    fs::write(&scope, r#"{"goals":[["kept"]]}"#)?;
    fs::set_permissions(&scope, fs::Permissions::from_mode(0o600))?;
    let [.., job] = sender.run(project, &["sixth"])?;
    assert!(!sender.env.work(&job).join("edited").exists());
    Ok(())
}

/// Passes one connection on, with the node's version changed.
fn relay(mut client: UnixStream, node: &Path) -> std::io::Result<()> {
    let mut node = UnixStream::connect(node)?;
    let (mut asks, mut node_in) = (client.try_clone()?, node.try_clone()?);
    // The node must see that the client left, or it waits 30 s for a request.
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut asks, &mut node_in);
        node_in.shutdown(Shutdown::Write)
    });
    let mut len = [0; 4];
    node.read_exact(&mut len)?;
    let mut hello = vec![0; u32::from_le_bytes(len) as usize];
    node.read_exact(&mut hello)?;
    let version = format!("\"node_version\":\"{}\"", env!("CARGO_PKG_VERSION"));
    let hello = String::from_utf8(hello).map_err(std::io::Error::other)?;
    let digits = env!("CARGO_PKG_VERSION").replace(|c: char| c.is_ascii_digit(), "9");
    assert!(hello.contains(&version), "{hello}");
    client.write_all(&len)?;
    client.write_all(
        hello
            .replace(&version, &format!("\"node_version\":\"{digits}\""))
            .as_bytes(),
    )?;
    std::io::copy(&mut node, &mut client)?;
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

/// The first job changes no file and is compared from the snapshots. The
/// link of the second needs the preview on a Mac, and alone each job takes
/// the single comparison; each way names the folder.
#[test]
fn a_diff_names_the_folder_a_finished_job_left_out() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    env.install(
        "codex",
        r#"#!/bin/sh
if [ "$1" = exec ]; then
    for arg do last=$arg; done
    case $last in
        install*) mkdir -p node_modules/dep; echo x > node_modules/dep/index.js ;;
    esac
    case $last in *link) ln -s package.json link ;; esac
fi
exec fixture-codex "$@"
"#,
    )?;
    node.start(None)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    for (name, text) in [
        (".gitignore", "node_modules/\n"),
        ("package.json", "{\"name\":\"app\",\"version\":\"1.0.0\"}\n"),
        ("package-lock.json", "{}\n"),
    ] {
        fs::write(project.join(name), text)?;
    }
    let submit = |goals: &[&str]| -> Fallible<serde_json::Value> {
        let mut args = vec!["run", "--repo", project.to_str().ok_or("path")?];
        for name in [".gitignore", "package.json", "package-lock.json"] {
            args.extend(["--include", name]);
        }
        for goal in goals {
            args.extend(["--goal", goal]);
        }
        args.push("--json");
        let made = answer(&node.ok(&args)?)?;
        let batch = made["batch"].as_str().ok_or("batch")?;
        let ended = answer(&node.ok(&["ps", batch, "--watch", "--json"])?)?;
        assert_eq!(ended["succeeded"], goals.len(), "{ended}");
        let text = node.ok(&["diff", batch])?;
        let named =
            text.matches("  left out, not deleted: \"node_modules\" (an install makes it again)\n");
        let installs = goals.iter().filter(|goal| goal.starts_with("install"));
        assert_eq!(named.count(), installs.count(), "{text}");
        answer(&node.ok(&["diff", batch, "--json"])?)
    };
    let named = serde_json::json!({
        "total": 1, "folders": [{ "path": "node_modules", "reason": "setup" }]
    });
    for goals in [
        &["install", "nothing"][..],
        &["install and link", "install"],
        &["install alone"],
        &["install alone and link"],
    ] {
        let diff = submit(goals)?;
        for (goal, row) in goals
            .iter()
            .zip(diff["alternatives"].as_array().ok_or("rows")?)
        {
            let expected = goal.starts_with("install").then_some(&named);
            assert_eq!(row.get("left_out"), expected, "{diff}");
            let changed = row["changes"].as_array().ok_or("changes")?;
            assert_eq!(changed.is_empty(), !goal.ends_with("link"), "{diff}");
        }
    }
    Ok(())
}
