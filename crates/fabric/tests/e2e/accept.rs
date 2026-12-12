//! Real daemon selection plus Git worktree mutation with a fixture agent.
use std::fs;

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

fn checkout(env: &Env, node: &Node) -> Fallible {
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    let input = project.join("hello.txt");
    fs::write(&input, "original\n")?;
    let state = node.state();
    let git = |args: &[&str]| -> Fallible<Vec<u8>> {
        let output = env
            .command("git", state)
            .current_dir(&project)
            .args(["-c", "user.name=Test", "-c", "user.email=test@example.com"])
            .args(args)
            .output()?;
        assert!(output.status.success(), "{output:?}");
        Ok(output.stdout)
    };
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
    assert_eq!(fs::read(index)?, clean_index);
    assert!(git(&["diff", "--cached", "--name-only"])?.is_empty());
    Ok(())
}
