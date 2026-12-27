//! What a coding agent meets when it uses the `fabric` command itself.
use std::fs;

use crate::placement::answer;
use crate::world::{Env, Fallible, Node, Wire};

/// An agent a job runs can read Fabric's state and cannot start more jobs,
/// through the environment a real launch gives it.
#[test]
fn an_agent_in_a_job_reads_the_fleet_and_starts_no_job() -> Fallible {
    let env = Env::new()?;
    let mut node = Node::new(&env, "owner", Wire::TcpTls)?;
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    let fabric = env.fabric().display().to_string();
    env.install(
        "codex",
        &format!(
            r#"#!/bin/sh
if [ "$1" = exec ]; then
    '{fabric}' ps --json > "$HOME/ps.json" 2>&1
    '{fabric}' run --repo . --include hello.txt --goal again --json > "$HOME/run.json" 2>&1
fi
exec fixture-codex "$@"
"#
        ),
    )?;
    node.start(None)?;
    let project = env.root.join("source");
    fs::create_dir(&project)?;
    fs::write(project.join("hello.txt"), "original\n")?;
    let repo = project.to_str().ok_or("path")?;
    let submit = [
        "run",
        "--repo",
        repo,
        "--include",
        "hello.txt",
        "--goal",
        "first",
        "--json",
    ];
    let batch = answer(&node.ok(&submit)?)?["batch"].clone();
    node.ok(&["ps", batch.as_str().ok_or("batch")?, "--watch", "--json"])?;

    let read = answer(&fs::read_to_string(env.home.join("ps.json"))?)?;
    assert_eq!(read["jobs"].as_array().ok_or("jobs")?.len(), 1, "{read}");
    let refused = answer(&fs::read_to_string(env.home.join("run.json"))?)?;
    assert_eq!(refused["reason"], "inside_job", "{refused}");
    let jobs = answer(&node.ok(&["ps", "--json"])?)?["jobs"].clone();
    assert_eq!(jobs.as_array().ok_or("jobs")?.len(), 1, "{jobs}");
    Ok(())
}
