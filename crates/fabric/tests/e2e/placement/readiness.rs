//! An installed agent that cannot run a turn: signed out, or out of quota.
//! The machine stops attracting jobs, and a job from a fixed source that
//! met the limit runs once on another machine.
use std::fs;

use serde_json::Value;

use super::{answer, candidate, eligible, exclusions, submit};
use crate::world::{Env, Fallible, Node, Wire, pair};

/// A stand-in Codex. A node's `signed-out` file ends its login, a `limited`
/// file its quota. The first turn in the whole test meets the limit too
/// when `limit-first` is in the home. Each turn is one line of `turns`.
const CODEX: &str = r#"#!/bin/sh
case "$1" in
  --version) echo 'codex-cli 0.155.1' ;;
  login) [ ! -f "$FABRIC_HOME/signed-out" ] ;;
  exec)
    echo "$FABRIC_HOME" >> "$HOME/turns"
    echo '{"type":"thread.started","thread_id":"test-thread"}'
    if rm "$HOME/limit-first" 2>/dev/null; then touch "$FABRIC_HOME/limited"; fi
    if [ -f "$FABRIC_HOME/limited" ]; then
      echo '{"type":"turn.failed","error":{"message":"You’ve hit your usage limit. Try again at 3:45 PM."}}'
      exit 1
    fi
    echo '{"type":"item.completed","item":{"type":"agent_message","text":"PRIVATE_MESSAGE"}}'
    ;;
esac
"#;

fn turns(env: &Env) -> Fallible<usize> {
    Ok(fs::read_to_string(env.home.join("turns"))?.lines().count())
}

fn plan(node: &Node, job: &str) -> Fallible<Value> {
    let answer = answer(&node.ok(&["managed", "placement-plan", job, "--json"])?)?;
    Ok(answer["placement_plan"].clone())
}

/// Two machines that can each place work on the other.
fn pool(env: &std::sync::Arc<Env>) -> Fallible<(Node, Node)> {
    let mut a = Node::new(env, "a", Wire::TcpTls)?;
    let mut b = Node::new(env, "b", Wire::TcpTls)?;
    a.start(None)?;
    b.start(None)?;
    pair(&b, &a)?;
    a.ok(&["node", "add", &b.id, &b.addr()])?;
    Ok((a, b))
}

/// Starts one goal on `node` from a fixed source and returns its run.
fn run(env: &Env, node: &Node, goal: &str) -> Fallible<Value> {
    let project = env.root.join("project");
    fs::create_dir_all(&project)?;
    fs::write(project.join("file.txt"), "hello")?;
    let output = node.run(&[
        "run",
        "--repo",
        project.to_str().ok_or("project")?,
        "--include",
        "file.txt",
        "--goal",
        goal,
        "--follow",
        "--json",
    ])?;
    let text = if output.status.success() {
        output.stdout
    } else {
        output.stderr
    };
    let answer = answer(&String::from_utf8(text)?)?;
    Ok(answer.get("data").unwrap_or(&answer).clone())
}

#[test]
fn e2e_a_signed_out_machine_gets_no_job_until_it_signs_in() -> Fallible {
    let env = Env::new()?;
    env.install("codex", CODEX)?;
    let (a, b, token) = super::nodes(&env, &[])?;
    let signed_out = a.state().join("signed-out");
    fs::write(&signed_out, "")?;
    let job = submit(&b, &a, &token, "anywhere", &[])?;
    let first = super::placed(&b, &a, &token, &job)?["placements"][0].clone();
    assert_eq!(first["chosen"], b.id, "{first}");
    assert_eq!(
        exclusions(candidate(&first, &a.id)?),
        ["harness_signed_out"],
        "{first}"
    );
    // No restart and no wait: the next placement asks the agent again.
    fs::remove_file(&signed_out)?;
    let next = plan(&a, &job)?;
    assert!(eligible(candidate(&next, &a.id)?), "{next}");
    Ok(())
}

#[test]
fn e2e_a_job_that_met_a_usage_limit_runs_once_on_another_machine() -> Fallible {
    let env = Env::new()?;
    env.install("codex", CODEX)?;
    let (a, b) = pool(&env)?;
    fs::write(env.home.join("limit-first"), "")?;
    let done = run(&env, &a, "PRIVATE_GOAL")?;
    assert_eq!(done["succeeded"], 1, "{done}\n{}", a.log());
    assert_eq!(turns(&env)?, 2, "{done}");
    let job = done["jobs"][0].as_str().ok_or("job")?;
    let ran = |node: &Node| {
        fs::read_to_string(env.home.join("turns"))
            .is_ok_and(|t| t.lines().any(|l| l == node.state().to_string_lossy()))
    };
    assert!(ran(&a) && ran(&b), "both machines ran one turn");
    let limited = if a.state().join("limited").exists() {
        &a
    } else {
        &b
    };
    let next = plan(&a, job)?;
    assert_eq!(
        exclusions(candidate(&next, &limited.id)?),
        ["harness_limited"],
        "{next}"
    );
    assert!(!a.log().contains("PRIVATE") && !b.log().contains("PRIVATE"));
    Ok(())
}

#[test]
fn e2e_a_usage_limit_with_no_other_machine_ends_the_job_with_the_reason() -> Fallible {
    let env = Env::new()?;
    env.install("codex", CODEX)?;
    let (a, b) = pool(&env)?;
    // Both are out of quota: each gets one turn, never a second.
    fs::write(a.state().join("limited"), "")?;
    fs::write(b.state().join("limited"), "")?;
    let failed = run(&env, &a, "work")?;
    assert_eq!(turns(&env)?, 2, "{failed}");
    let diagnostic = &failed["outcomes"][0]["diagnostic"];
    assert_eq!(diagnostic["reason"], "agent_limit_reached", "{failed}");
    let hint = diagnostic["hint"].as_str().ok_or("hint")?;
    assert!(hint.contains("codex"), "{hint}");
    assert!(hint.contains(&a.id) || hint.contains(&b.id), "{hint}");
    Ok(())
}
