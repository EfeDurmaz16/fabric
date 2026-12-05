//! Bind approved owner-local Fabric identities, then place a queued job over TLS.

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_core::id::JobId;
use serde_json::Value;

use crate::world::{Env, Fallible, Node, Wire, pair, text};

fn enroll(
    binary: &Path,
    authority: &Node,
    worker_socket: &Node,
    worker_id: &str,
) -> Fallible<Output> {
    let helper =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../scripts/enroll_trusted_worker.py");
    Ok(Command::new("python3")
        .arg(helper)
        .arg("--fabric")
        .arg(binary)
        .arg("--authority-home")
        .arg(authority.state())
        .args(["--authority-id", &authority.id, "--worker-home"])
        .arg(worker_socket.state())
        .args(["--worker-id", worker_id])
        .output()?)
}

async fn wait_until(what: &str, ready: impl Fn() -> bool) -> Fallible {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !ready() {
        if Instant::now() >= deadline {
            return Err(format!("did not observe {what}").into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

fn submit_pinned(caller: &Node, authority: &Node, worker_id: &str) -> Fallible<(JobId, String)> {
    let (token, bearer) = crate::facade::minted(&authority.ok(&[
        "facade",
        "mint",
        "--actor",
        "enrollment-test",
        "--allow",
        "submit",
        "--node",
        worker_id,
        "--ttl-ms",
        "600000",
    ])?)?;
    let accepted = caller.run(&[
        "--json",
        "facade",
        "submit",
        "--authority",
        &authority.id,
        "--token",
        &bearer,
        "--empty",
        "--goal",
        "queued worker fixture",
        "--harness",
        "codex",
        "--pin",
        worker_id,
        "--operation-key",
        "enrol-once",
    ])?;
    assert!(
        accepted.status.success(),
        "facade submit returned {}",
        accepted.status
    );
    let answer: Value = serde_json::from_slice(&accepted.stdout)?;
    assert_eq!(answer["type"], "accepted", "{answer}");
    Ok((answer["job"].as_str().ok_or("no job")?.parse()?, token))
}

async fn wait_for_run(client: &Client, authority: &Node, job: JobId, worker_id: &str) -> Fallible {
    let deadline = Instant::now() + Duration::from_secs(25);
    loop {
        let state = client.inspect(job, None).await?;
        if state
            .attempts
            .iter()
            .any(|attempt| attempt.status == "succeeded")
        {
            assert_eq!(state.attempts.len(), 1, "{state:?}");
            assert_eq!(state.attempts[0].node.to_string(), worker_id);
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "queued job did not finish after enrollment: {state:?}\n{}",
                authority.log()
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn e2e_enrols_a_preapproved_worker_and_places_a_queued_job_after_submitter_exit() -> Fallible
{
    let env = Env::new()?;
    env.install_fake_codex()?;
    let gate = env.root.join("enrolled-worker-challenge");
    std::fs::write(&gate, "first\nsecond\n")?;
    let mut approved = Node::new(&env, "approved", Wire::TcpTls)?;
    approved.daemon_env("FAKE_CODEX_FINISH_GATE", gate.into_os_string());
    approved.daemon_env("FAKE_CODEX_BURST_DELAY", OsString::from("0.2"));
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let mut caller = Node::new(&env, "submitter", Wire::TcpTls)?;
    let mut replacement = Node::new(&env, "replacement", Wire::TcpTls)?;
    approved.start(None)?;
    replacement.start(None)?;
    std::fs::write(
        authority.state().join("authority.toml"),
        format!("[runner_slots]\n\"{}\" = 1\n", approved.id),
    )?;
    authority.start(None)?;
    caller.start(None)?;
    pair(&caller, &authority)?;
    // Stage the approved route on the authority only. The worker must not
    // authenticate or receive an attempt until it enrolls on its owner socket.
    authority.ok(&["node", "add", &approved.id, &approved.addr()])?;
    assert!(!approved.ok(&["node", "ls"])?.contains(&authority.id));

    let (job, token) = submit_pinned(&caller, &authority, &approved.id)?;
    wait_until("configured pin waiting for enrollment", || {
        authority
            .log()
            .contains("managed placement deferred for a fresh configured runner probe")
    })
    .await?;
    caller.kill()?;
    authority.ok(&["facade", "revoke", &token])?;

    let client = Client::new(authority.state().join("fabric.sock"));
    assert!(client.inspect(job, None).await?.attempts.is_empty());
    let refused = enroll(env.fabric(), &authority, &replacement, &approved.id)?;
    let refusal = text(&refused);
    assert!(
        !refused.status.success() && refusal.contains("preapproved pin"),
        "{refusal}"
    );
    let peers = authority.ok(&["node", "ls"])?;
    assert!(!peers.contains(&replacement.id), "{peers}");
    assert!(!approved.ok(&["node", "ls"])?.contains(&authority.id));
    assert!(!replacement.ok(&["node", "ls"])?.contains(&authority.id));
    assert!(client.inspect(job, None).await?.attempts.is_empty());

    for _ in 0..2 {
        let enrolled = enroll(env.fabric(), &authority, &approved, &approved.id)?;
        assert!(enrolled.status.success(), "{}", text(&enrolled));
        let receipt: Value = serde_json::from_slice(&enrolled.stdout)?;
        assert_eq!(receipt["worker"], approved.id);
        assert_eq!(receipt["authority"], authority.id);
    }
    assert_eq!(
        authority.ok(&["node", "ls"])?.matches(&approved.id).count(),
        1
    );

    wait_for_run(&client, &authority, job, &approved.id).await?;
    assert_eq!(
        std::fs::read_to_string(env.work(&job.to_string()).join("resident-result.txt"))?,
        "second\nfirst\n",
    );
    Ok(())
}
