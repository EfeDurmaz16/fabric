//! Real daemon selection plus Git worktree mutation with a fixture agent.
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire};

#[test]
fn approve_only_the_previewed_jobs_and_clean_checkout() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    setup(&env)?;
    node.start(None)?;
    checkout(&env, &node)
}

fn setup(env: &Env) -> Fallible {
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    env.install(
        "codex",
        r#"#!/bin/sh
if [ "$1" = exec ]; then
    for arg do last=$arg; done
    if [ "$last" = fail ]; then
        exit 1
    elif [ "$last" = noop ]; then
        :
    elif [ "${last#slot}" != "$last" ]; then
        printf '%s' "$last" > "$last"
    elif [ "$last" = add ]; then
        mkdir sub && printf 'new\000file' > 'sub/a b'
    elif [ "$last" = kinds ]; then
        chmod +x tool && rm gone && : > empty && printf tail >> large
    elif [ "$last" = sharpen ]; then
        echo sharp > tool
    else
        printf '%s\n' "$last" > hello.txt
    fi
fi
exec fixture-codex "$@"
"#,
    )?;
    Ok(())
}

fn git(env: &Env, state: &Path, project: &Path, args: &[&str]) -> Fallible<Vec<u8>> {
    let output = env
        .command("git", state)
        .current_dir(project)
        .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
        .args(args)
        .output()?;
    assert!(output.status.success(), "{output:?}");
    Ok(output.stdout)
}

fn checkout(env: &Env, node: &Node) -> Fallible {
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    let input = project.join("hello.txt");
    fs::write(&input, "original\n")?;
    let state = node.state();
    let git = |args: &[&str]| git(env, state, &project, args);
    git(&["init", "-q"])?;
    git(&["add", "hello.txt"])?;
    git(&["commit", "-qm", "base"])?;
    let admission = answer(&node.ok(&[
        "run",
        "--repo",
        project.to_str().ok_or("project")?,
        "--goal",
        "first",
        "--goal",
        "second",
        "--goal",
        "add",
        "--json",
    ])?)?;
    let batch = admission["batch"].as_str().ok_or("missing batch")?;
    let result = answer(&node.ok(&["ps", batch, "--watch", "--json"])?)?;
    assert_eq!(result["succeeded"], 3, "{result}");
    let first = admission["jobs"][0].as_str().ok_or("first")?;
    let second = admission["jobs"][1].as_str().ok_or("second")?;
    let add = admission["jobs"][2].as_str().ok_or("add")?;
    let index = project.join(".git/index");
    let original_index = fs::read(&index)?;
    let accept_in =
        |dir: &std::path::Path, job: &str, more: &[&str], success: bool| -> Fallible<String> {
            let output = env
                .command(env.fabric(), state)
                .env("API_TOKEN", "private")
                .current_dir(dir)
                .args(["accept", batch, "--job", job, "--json"])
                .args(more)
                .output()?;
            assert_eq!(output.status.success(), success, "{output:?}");
            Ok(String::from_utf8(output.stdout)?)
        };
    let accept = |more: &[&str], success| accept_in(&project, first, more, success);
    accept(&["--job", second, "--no-merge"], false)?;
    let preview = answer(&accept(&["--job", add], true)?)?;
    assert!(preview["verification"].is_null());
    assert_eq!(preview["applied"], false);
    assert_eq!(
        preview["files"],
        serde_json::json!(["hello.txt", "sub/a b"])
    );
    let digest = preview["digest"].as_str().ok_or("missing digest")?;
    let apply = ["--job", add, "--apply", digest];
    assert_eq!(preview["project"], "source");
    assert_eq!(
        preview["head"],
        String::from_utf8(git(&["rev-parse", "HEAD"])?)?.trim()
    );
    let patch = preview["patch"].as_str().ok_or("missing patch")?;
    assert!(patch.contains("GIT binary patch") && patch.contains("+first"));
    let reordered = answer(&accept_in(&project, add, &["--job", first], true)?)?;
    assert_eq!(reordered["digest"], digest);
    assert_eq!(fs::read(&index)?, original_index);
    let clone = env.root.join("clone");
    git(&["clone", "-q", ".", clone.to_str().ok_or("clone")?])?;
    accept_in(&clone, first, &apply, false)?;
    assert_eq!(fs::read_to_string(clone.join("hello.txt"))?, "original\n");
    accept(&["--apply", digest], false)?;
    let dirt = project.join("untracked");
    fs::write(&dirt, "local")?;
    accept(&apply, false)?;
    fs::remove_file(dirt)?;
    git(&["commit", "--allow-empty", "-qm", "new head"])?;
    accept(&apply, false)?;
    assert_eq!(fs::read_to_string(&input)?, "original\n");
    assert!(!project.join("sub").exists());
    let clean_index = fs::read(&index)?;
    let fresh = answer(&accept(&["--job", add], true)?)?;
    let current = fresh["digest"].as_str().ok_or("missing digest")?;
    assert_ne!(digest, current);
    let result = answer(&accept(&["--job", add, "--apply", current], true)?)?;
    assert_eq!(result["applied"], true);
    assert_eq!(fs::read_to_string(&input)?, "first\n");
    assert_eq!(fs::read(project.join("sub/a b"))?, b"new\0file");
    assert_eq!(fs::read(&index)?, clean_index);
    assert!(git(&["diff", "--cached", "--name-only"])?.is_empty());
    git(&["restore", "hello.txt"])?;
    fs::remove_dir_all(project.join("sub"))?;
    let clean_index = fs::read(&index)?;
    verify_pair(&project, state, first, add, current, |job, args, ok| {
        accept_in(&project, job, args, ok)
    })?;
    assert_eq!(fs::read(index)?, clean_index);
    Ok(())
}

fn verify_pair(
    project: &Path,
    state: &Path,
    first: &str,
    add: &str,
    legacy: &str,
    accept: impl Fn(&str, &[&str], bool) -> Fallible<String>,
) -> Fallible {
    let script = project.join(".git/fabric-verify");
    // A text change and a binary addition pass separately but fail together.
    fs::write(
        &script,
        r#"test ! -f 'sub/a b' || test "$(cat hello.txt)" = original"#,
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o600))?;
    for job in [first, add] {
        let preview = answer(&accept(job, &[], true)?)?;
        let digest = preview["digest"].as_str().ok_or("preview digest")?;
        let checked = answer(&accept(job, &["--verify", digest], true)?)?;
        assert_eq!(checked["verification"]["status"], "passed");
    }
    let pair = |extra: &[&str], ok| accept(first, &[&["--job", add][..], extra].concat(), ok);
    let preview = answer(&pair(&[], true)?)?;
    let pending = preview["digest"].as_str().ok_or("pending digest")?;
    assert_eq!(preview["verification"]["status"], "pending");
    assert_ne!(pending, legacy);
    pair(&["--apply", legacy], false)?;
    pair(&["--verify", pending], false)?;
    pair(&["--apply", pending], false)?;
    assert_eq!(fs::read_to_string(project.join("hello.txt"))?, "original\n");
    assert!(!project.join("sub").exists());

    let check = r#"
test "$PATH" = /usr/bin:/bin
test "$HOME" = "$TMPDIR"
test -z "$API_TOKEN$FABRIC_HOME$FAKE_STATE_DIR"
test ! -e .git
test "$(cat hello.txt)" = first
printf 'new\000file' | cmp - 'sub/a b'
echo hidden-output
touch build-artifact
"#;
    fs::write(&script, check)?;
    pair(&["--verify", pending], false)?;
    let fresh = answer(&pair(&[], true)?)?;
    let pending = fresh["digest"].as_str().ok_or("new digest")?;
    let checked = answer(&pair(&["--verify", pending], true)?)?;
    let passed = checked["digest"].as_str().ok_or("checked digest")?;
    assert_ne!(pending, passed);
    assert_eq!(fresh["patch"], checked["patch"]);
    assert_eq!(checked["verification"]["status"], "passed");
    assert_eq!(checked["applied"], false);
    assert_eq!(fs::read_to_string(project.join("hello.txt"))?, "original\n");
    assert!(!project.join("build-artifact").exists());
    assert!(!project.join("sub").exists());
    accept(first, &["--apply", passed], false)?;
    pair(&["--apply", pending], false)?;
    // Simulate another caller holding the selection during a retry.
    let lock = fs::File::options()
        .write(true)
        .open(state.join(format!("verified-{pending}.lock")))?;
    lock.try_lock()?;
    pair(&["--verify", pending], false)?;
    pair(&["--apply", passed], false)?;
    drop(lock);
    fs::write(&script, "true")?;
    pair(&["--apply", passed], false)?;
    fs::write(&script, check)?;
    // A newly installed policy also invalidates a previously verified
    // unscoped batch. Its third job would otherwise add an unapproved file.
    let policy = project.join(".git/fabric-scope.json");
    fs::write(
        &policy,
        r#"{"goals":[["hello.txt"],["hello.txt"],["hello.txt"]]}"#,
    )?;
    fs::set_permissions(&policy, fs::Permissions::from_mode(0o600))?;
    pair(&["--apply", passed], false)?;
    assert!(!project.join("sub").exists());
    fs::remove_file(policy)?;
    let applied = answer(&pair(&["--apply", passed], true)?)?;
    assert_eq!(applied["verification"]["status"], "passed");
    assert_eq!(applied["digest"], passed);
    assert_eq!(applied["applied"], true);
    assert_eq!(fs::read_to_string(project.join("hello.txt"))?, "first\n");
    assert_eq!(fs::read(project.join("sub/a b"))?, b"new\0file");
    Ok(())
}

#[test]
fn all_verifies_ten_outputs_before_exact_approval_and_never_skips_a_job() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    setup(&env)?;
    node.daemon_env("FAKE_CODEX_BURST_DELAY", "0".into());
    node.start(None)?;
    let repo = env.repo.to_str().ok_or("repo")?;
    let accept = |batch: &str, args: &[&str], ok: bool| -> Fallible<String> {
        let output = env
            .command(env.fabric(), node.state())
            .current_dir(&env.repo)
            .args(["accept", batch, "--all"])
            .args(args)
            .output()?;
        assert_eq!(output.status.success(), ok, "{output:?}");
        Ok(String::from_utf8(if ok {
            output.stdout
        } else {
            output.stderr
        })?)
    };
    for (other, reason) in [
        ("second", "conflicting job edits"),
        ("noop", "has no edits"),
        ("fail", "has no verified output"),
    ] {
        let result = answer(&node.ok(&[
            "run", "--repo", repo, "--goal", "first", "--goal", other, "--json",
        ])?)?;
        let batch = result["batch"].as_str().ok_or("batch")?;
        let watch = node.run(&["ps", batch, "--watch"])?;
        assert_eq!(watch.status.success(), other != "fail", "{watch:?}");
        let refusal = accept(batch, &["--no-merge"], false)?;
        assert!(refusal.contains(reason), "{refusal}");
        assert!(!env.repo.join("hello.txt").exists());
    }

    let script = env.repo.join(".git/fabric-verify");
    fs::write(
        &script,
        r#"for i in 0 1 2 3 4 5 6 7 8 9; do test "$(cat slot$i)" = slot$i; done"#,
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o600))?;
    let slots = (0..10).map(|i| format!("slot{i}")).collect::<Vec<_>>();
    let mut args = vec!["run", "--repo", repo, "--json"];
    for goal in &slots {
        args.extend(["--goal", goal]);
    }
    let result = answer(&node.ok(&args)?)?;
    let batch = result["batch"].as_str().ok_or("batch")?;
    let watch = answer(&node.ok(&["ps", batch, "--watch", "--json"])?)?;
    assert_eq!(watch["succeeded"], 10, "{watch}");
    let first = result["jobs"][0].as_str().ok_or("first")?;
    accept(batch, &["--job", first], false)?;
    let preview = answer(&accept(batch, &["--json"], true)?)?;
    assert_eq!(preview["jobs"], result["jobs"]);
    assert_eq!(preview["files"], serde_json::json!(slots));
    let pending = preview["digest"].as_str().ok_or("pending")?;
    let verified = answer(&accept(batch, &["--verify", pending, "--json"], true)?)?;
    assert_eq!(verified["verification"]["status"], "passed");
    let passed = verified["digest"].as_str().ok_or("passed")?;
    accept(batch, &["--apply", pending], false)?;
    assert!(git(&env, node.state(), &env.repo, &["status", "--porcelain"])?.is_empty());
    let applied = answer(&accept(batch, &["--apply", passed, "--json"], true)?)?;
    assert_eq!(applied["applied"], true);
    for name in slots {
        assert_eq!(fs::read_to_string(env.repo.join(&name))?, name);
    }
    Ok(())
}

// The preview shows only the changed files and the check lays out the whole
// trees. The digest of one approves the other only if both found the same.
#[test]
fn a_preview_of_changed_files_agrees_with_a_check_of_the_whole_trees() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    setup(&env)?;
    node.start(None)?;
    // The store keeps a file above 8 MiB in several objects.
    let large = "0123456789abcde\n".repeat(600_000);
    for (name, text) in [("tool", "tool\n"), ("gone", "gone\n"), ("large", &large)] {
        fs::write(env.repo.join(name), text)?;
    }
    let git = |args: &[&str]| git(&env, node.state(), &env.repo, args);
    git(&["add", "."])?;
    git(&["commit", "-qm", "kinds"])?;
    let script = env.repo.join(".git/fabric-verify");
    fs::write(
        &script,
        "test -x tool && test ! -e gone && test -e src/greet.txt",
    )?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o600))?;
    let repo = env.repo.to_str().ok_or("repo")?;
    let run = |goal: &str| -> Fallible<String> {
        let result = answer(&node.ok(&["run", "--repo", repo, "--goal", goal, "--json"])?)?;
        let batch = result["batch"].as_str().ok_or("batch")?;
        let watch = answer(&node.ok(&["ps", batch, "--watch", "--json"])?)?;
        assert_eq!(watch["succeeded"], 1, "{watch}");
        Ok(batch.to_owned())
    };
    let accept = |args: &[&str]| {
        env.command(env.fabric(), node.state())
            .current_dir(&env.repo)
            .args(["accept", "--all", "--json"])
            .args(args)
            .output()
    };
    let accepted = |args: &[&str]| -> Fallible<serde_json::Value> {
        let output = accept(args)?;
        assert!(output.status.success(), "{output:?}");
        answer(&String::from_utf8(output.stdout)?)
    };
    let digest = |answer: &serde_json::Value| -> Fallible<String> {
        Ok(answer["digest"].as_str().ok_or("digest")?.to_owned())
    };
    let batch = run("kinds")?;
    // Whole trees would go into this directory.
    fs::set_permissions(node.state(), fs::Permissions::from_mode(0o500))?;
    let preview = accepted(&[&batch]);
    fs::set_permissions(node.state(), fs::Permissions::from_mode(0o700))?;
    let preview = preview?;
    let files = serde_json::json!(["empty", "gone", "large", "tool"]);
    assert_eq!(preview["files"], files);
    let checked = accepted(&[&batch, "--verify", &digest(&preview)?])?;
    assert_eq!(checked["patch_digest"], preview["patch_digest"]);

    // An edit that Git was told not to report, in a file that no job changed.
    let approved = digest(&checked)?;
    let index = |flag| git(&["update-index", flag, "README.md"]);
    index("--assume-unchanged")?;
    fs::write(env.repo.join("README.md"), "HELLO\n")?;
    let refused = accept(&[&batch, "--apply", &approved])?;
    assert!(!refused.status.success(), "{refused:?}");
    let why = String::from_utf8(refused.stderr)? + &String::from_utf8(refused.stdout)?;
    assert!(
        why.contains("checkout differs from the batch source"),
        "{why}"
    );
    assert!(env.repo.join("gone").exists());
    fs::write(env.repo.join("README.md"), "hello\n")?;
    index("--no-assume-unchanged")?;

    accepted(&[&batch, "--apply", &approved])?;
    let mode = |name: &str| -> Fallible<u32> {
        Ok(fs::metadata(env.repo.join(name))?.permissions().mode() & 0o100)
    };
    assert_eq!((mode("tool")?, mode("large")?), (0o100, 0));
    assert_eq!(fs::read(env.repo.join("tool"))?, b"tool\n");
    assert_eq!(fs::read(env.repo.join("empty"))?, b"");
    assert!(!env.repo.join("gone").exists());
    // A failed comparison must not print both files.
    let same = fs::read_to_string(env.repo.join("large"))? == large + "tail";
    assert!(same, "the large file differs");

    // A goal's scope names every file its job saw, also one it left alone.
    git(&["add", "."])?;
    git(&["commit", "-qm", "accepted"])?;
    let scope = env.repo.join(".git/fabric-scope.json");
    fs::write(&scope, r#"{"goals":[["README.md","tool"]]}"#)?;
    fs::set_permissions(&scope, fs::Permissions::from_mode(0o600))?;
    let preview = accepted(&[&run("sharpen")?])?;
    assert_eq!(preview["files"], serde_json::json!(["tool"]));
    Ok(())
}
