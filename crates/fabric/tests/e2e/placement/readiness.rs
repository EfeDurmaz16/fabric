//! An installed agent that cannot run a turn: its machine stops attracting
//! jobs until it can.
use std::fs;

use serde_json::Value;

use super::{answer, candidate, eligible, exclusions, submit};
use crate::world::{Env, Fallible, Node};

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

fn plan(node: &Node, job: &str) -> Fallible<Value> {
    let answer = answer(&node.ok(&["managed", "placement-plan", job, "--json"])?)?;
    Ok(answer["placement_plan"].clone())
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
