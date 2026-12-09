//! The actuator starts and stops a real paired peer. Codex is scripted,
//! no provider is contacted, and both daemons run on the same host.
use std::fs;
use std::time::Duration;

use fabric_client::Client;
use fabric_client::api::SystemPath;
use fabric_core::id::{JobId, NodeId};

use crate::world::{Env, Fallible, Node, Wire, pair};

fn configure_actuator(
    env: &Env,
    authority: &Node,
    runner: &Node,
    tools: &std::path::Path,
) -> Fallible {
    env.install(
        "actuator",
        r#"#!/bin/sh
set -eu
export FABRIC_HOME="$2" PATH="$3:$PATH"
echo "$5 $6" >> "$2/requests"
"$1" serve --listen "$4" --wire tcp-tls </dev/null &
pid=$!
cat >/dev/null
kill -TERM "$pid"
wait "$pid"
echo stopped > "$2/stopped"
"#,
    )?;
    let command = serde_json::json!([
        env.bin().join("actuator"),
        env.fabric(),
        runner.state(),
        tools,
        runner.addr(),
    ]);
    let primary = &runner.id;
    let spare = NodeId::from_bytes([79; 32]);
    fs::write(
        authority.state().join("capsule-pool.toml"),
        format!(
            r#"
command = {command}
ttl_ms = 120000
[routes]
"{primary}" = "{spare}"
[overflow]
primaries = ["{primary}"]
disk_bytes = 1048576
"#
        ),
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpinned_overflow_launches_one_worker_and_drains_to_zero() -> Fallible {
    let env = Env::new()?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let mut runner = Node::new(&env, "burst", Wire::TcpTls)?;
    env.install_fake_codex()?;
    let tools = env.root.join("burst.bin");
    fs::rename(env.bin().join("codex"), tools.join("codex"))?;
    authority.start(None)?;
    runner.start(None)?;
    pair(&authority, &runner)?;
    runner.kill()?;
    authority.kill()?;

    configure_actuator(&env, &authority, &runner, &tools)?;
    let primary = &runner.id;
    authority.start(None)?;
    let client = Client::new(authority.state().join("fabric.sock"));
    let source = env.root.join("input");
    fs::create_dir(&source)?;
    fs::write(source.join("base.txt"), "imported")?;
    let snapshot = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("input path")?)?,
            Vec::new(),
            |_| {},
        )
        .await?
        .snapshot;
    let snapshot = snapshot.to_string();
    let args = [
        "managed",
        "create",
        "--snapshot",
        &snapshot,
        "--goal",
        "read the input",
        "--harness",
        "codex",
        "--disk-bytes",
        "1048576",
        "--operation-key",
        "capsule-overflow-v1:example",
        "--recovery",
        "restart_from_acknowledged",
    ];
    let result = authority.ok(&args)?;
    let job: JobId = result.lines().next().ok_or("missing job")?.parse()?;
    let replay = authority.ok(&args)?;
    assert_eq!(replay.lines().next(), result.lines().next());
    let receipt = authority
        .state()
        .join("capsule-pool.leases")
        .join(format!("{primary}.{job}.released"));
    let start = std::time::Instant::now();
    while !receipt.exists() {
        if start.elapsed() > Duration::from_secs(60) {
            return Err(format!(
                "no release: {:?}\n{}",
                client.managed_status(job, |_| {}).await?,
                authority.log()
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let status = client.managed_status(job, |_| {}).await?;
    assert_eq!(status.attempts.len(), 1);
    assert_eq!(status.attempts[0].assigned_runner, Some(primary.parse()?));
    assert_eq!(status.attempts[0].status, "succeeded", "{status:?}");
    assert_eq!(
        fs::read_to_string(runner.state().join("requests"))?,
        format!("{primary} {job}\n")
    );
    assert!(runner.state().join("stopped").exists());
    Ok(())
}
