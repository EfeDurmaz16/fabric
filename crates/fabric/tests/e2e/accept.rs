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
    if [ "$last" = add ]; then
        mkdir sub && printf 'new\000file' > 'sub/a b'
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
    accept(&["--job", second], false)?;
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
