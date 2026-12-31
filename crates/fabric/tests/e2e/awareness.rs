//! Live activity and permission decisions on a paired runner. Only the
//! ACP peer is scripted. Both daemons and the owner CLI run as processes.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_client::api::ManagedAttempt;
use fabric_core::id::JobId;
use fabric_core::managed::HEARTBEAT_INTERVAL_MS;
use fabric_core::managed::launch::AgentState;
use serde_json::{Value, json};

use crate::world::{Env, Fallible, Node, Wire, pair, text};

// Hold the first tool until the authority observes it. The second request
// uses the same category, but needs its own decision on the same grant.
const AGENT: &str = r#"#!/bin/sh
[ -z "$FABRIC_TOOL_WARM" ] || exit 0
[ "$1" != "--version" ] || { echo '0.1.0'; exit 0; }
set -e
receive() {
    IFS= read -r message
    id=$(printf '%s\n' "$message" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
    [ -n "$id" ]
}
reply() {
    printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"
}
receive
reply '{"protocolVersion":1,"agentCapabilities":{}}'
receive
reply '{"sessionId":"s1"}'
receive
for call in 101 102; do
    printf '{"jsonrpc":"2.0","id":%s,"method":"session/request_permission","params":{"sessionId":"s1","toolCall":{"toolCallId":"tool-%s","kind":"read","title":"PRIVATE_READ_TARGET"},"options":[{"optionId":"a","name":"Allow","kind":"allow_once"},{"optionId":"r","name":"Reject","kind":"reject_once"}]}}\n' "$call" "$call"
    IFS= read -r result
    printf '%s\n' "$result" > "$HOME/answer-$call"
    if [ "$call" = 101 ] && printf '%s' "$result" | grep -q '"optionId":"a"'; then
        echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s1","update":{"sessionUpdate":"tool_call","toolCallId":"tool-101","title":"PRIVATE_READ_TARGET","status":"in_progress"}}}'
        tries=0
        while [ ! -f "$HOME/finish-read" ]; do
            tries=$((tries+1))
            [ "$tries" -le 500 ] || exit 1
            sleep 0.1
        done
    fi
done
reply '{"stopReason":"end_turn"}'
"#;

async fn wait_for_attempt(
    owner: &Node,
    runner: &Node,
    job: JobId,
    phase: Option<AgentState>,
) -> Fallible<ManagedAttempt> {
    let client = Client::new(owner.state().join("fabric.sock"));
    let start = Instant::now();
    loop {
        let inspection = client.managed_inspect(job, |_| {}).await?;
        assert!(!serde_json::to_string(&inspection)?.contains("PRIVATE_READ_TARGET"));
        if let Some(attempt) = inspection.job.attempts.last() {
            let ready = match phase {
                Some(state) => {
                    attempt.status == "running"
                        && attempt.activity.as_ref().is_some_and(|a| {
                            a.state == state
                                && (state != AgentState::WaitingForPermission
                                    || a.permission.is_some())
                        })
                }
                None => attempt.status == "succeeded",
            };
            if ready {
                assert_eq!(attempt.assigned_runner, Some(runner.id.parse()?));
                return Ok(attempt.clone());
            }
            assert!(
                matches!(attempt.status.as_str(), "running" | "granted"),
                "unexpected attempt: {attempt:?}\n{}",
                runner.log()
            );
        }
        if start.elapsed() > Duration::from_secs(40) {
            return Err(format!(
                "waiting for {phase:?}: {inspection:?}\n{}\n{}",
                owner.log(),
                runner.log()
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn submit(approval: bool) -> Fallible<(Node, Node, JobId, PathBuf)> {
    let env = Env::new()?;
    env.install("awareness-agent", AGENT)?;
    let mut owner = Node::new(&env, "owner", Wire::TcpTls)?;
    let mut runner = Node::new(&env, "runner", Wire::TcpTls)?;
    let home = env.root.join("runner-home");
    fs::create_dir(&home)?;
    runner.daemon_env("HOME", home.clone().into_os_string());
    for node in [&mut owner, &mut runner] {
        if approval {
            node.daemon_env("FABRIC_ACP_APPROVAL", "1".into());
        }
        node.start(None)?;
    }
    pair(&owner, &runner)?;
    let made = owner.ok(&[
        "managed",
        "create",
        "--empty",
        "--goal",
        "read two files",
        "--harness",
        "acp:awareness-agent",
        "--pin",
        &runner.id,
        "--operation-key",
        "two-reads",
    ])?;
    let job = made.lines().next().ok_or("missing job")?.parse()?;
    Ok((owner, runner, job, home))
}

fn recorded(output: &Output) -> String {
    assert!(output.status.success(), "{}", text(output));
    assert!(output.stderr.is_empty(), "{}", text(output));
    text(output)
}

fn selected(home: &Path, call: u32, option: &str) -> Fallible {
    let answer: Value = serde_json::from_slice(&fs::read(home.join(format!("answer-{call}")))?)?;
    assert_eq!(answer["id"], call);
    assert_eq!(
        answer["result"]["outcome"],
        json!({"outcome":"selected","optionId":option})
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_remote_acp_rejects_without_opt_in() -> Fallible {
    let (owner, runner, job, home) = submit(false)?;
    wait_for_attempt(&owner, &runner, job, None).await?;
    selected(&home, 101, "r")?;
    selected(&home, 102, "r")
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_remote_acp_permission_is_bound_to_one_request() -> Fallible {
    let (owner, runner, job, home) = submit(true)?;
    let waiting = Some(AgentState::WaitingForPermission);
    let first = wait_for_attempt(&owner, &runner, job, waiting).await?;
    let generation = first.generation.to_string();
    let job_text = job.to_string();
    let attempt_text = first.attempt.to_string();
    let decide = |request: &str, grant: &str, flags: &[&str]| {
        let mut args = vec![
            "managed",
            "permission",
            &job_text,
            "--attempt",
            &attempt_text,
            "--generation",
            grant,
            "--request",
            request,
        ];
        args.extend_from_slice(flags);
        owner.run(&args)
    };
    let read_request = |attempt: &ManagedAttempt| -> Fallible<(u64, String)> {
        assert_eq!(
            (attempt.attempt, attempt.generation),
            (first.attempt, first.generation)
        );
        let activity = attempt.activity.as_ref().ok_or("missing activity")?;
        assert!(activity.valid());
        let permission = activity.permission.as_ref().ok_or("missing permission")?;
        assert_eq!(permission.kind, "read");
        Ok((activity.seq, permission.request.clone()))
    };
    let (seq, read) = read_request(&first)?;
    let wrong = first.generation.next().ok_or("generation overflow")?;
    let stale = decide(&read, &wrong.to_string(), &["--allow-once"])?;
    assert!(
        !stale.status.success() && text(&stale).contains("no matching pending permission"),
        "{}",
        text(&stale)
    );
    assert_eq!(
        recorded(&decide(&read, &generation, &["--allow-once"])?),
        format!("{read}\n")
    );

    let executing = wait_for_attempt(&owner, &runner, job, Some(AgentState::ExecutingTool)).await?;
    assert_eq!(executing.attempt, first.attempt);
    let tool = executing.activity.ok_or("missing tool activity")?;
    assert!(tool.seq > seq && tool.permission.is_none());
    selected(&home, 101, "a")?;
    fs::write(home.join("finish-read"), "")?;

    let second = wait_for_attempt(&owner, &runner, job, waiting).await?;
    let (next_seq, another) = read_request(&second)?;
    assert!(next_seq > tool.seq);
    assert_ne!(another, read);
    let replay = decide(&read, &generation, &["--allow-once"])?;
    assert!(
        !replay.status.success() && text(&replay).contains("no matching pending permission"),
        "{}",
        text(&replay)
    );
    let denied = recorded(&decide(&another, &generation, &["--deny", "--json"])?);
    assert_eq!(denied.lines().count(), 1);
    assert_eq!(
        serde_json::from_str::<Value>(&denied)?,
        json!({
            "outcome": "recorded",
            "permission": {
                "decision": "deny", "request": another, "job": job_text,
                "attempt": attempt_text, "generation": generation,
            }
        })
    );
    let finished = wait_for_attempt(&owner, &runner, job, None).await?;
    assert_eq!(finished.attempt, first.attempt);
    assert!(finished.activity.is_none());
    selected(&home, 102, "r")
}

/// The owner sees a request just after a beat, so an answer that waited
/// for the next regular one would take almost the whole interval.
#[tokio::test(flavor = "multi_thread")]
async fn e2e_remote_acp_answer_does_not_wait_for_the_heartbeat_interval() -> Fallible {
    let (owner, runner, job, home) = submit(true)?;
    let waiting = Some(AgentState::WaitingForPermission);
    let asked = wait_for_attempt(&owner, &runner, job, waiting).await?;
    let permission = asked.activity.and_then(|a| a.permission);
    recorded(&owner.run(&[
        "managed",
        "permission",
        &job.to_string(),
        "--attempt",
        &asked.attempt.to_string(),
        "--generation",
        &asked.generation.to_string(),
        "--request",
        &permission.ok_or("missing permission")?.request,
        "--deny",
    ])?);
    let start = Instant::now();
    let half = Duration::from_millis(HEARTBEAT_INTERVAL_MS / 2);
    while !home.join("answer-101").exists() {
        assert!(start.elapsed() < half, "{}", runner.log());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    Ok(())
}
