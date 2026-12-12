//! The actuator starts and stops a real paired peer. Codex is scripted,
//! no provider is contacted, and all daemons run on the same host.
use std::fs;
use std::time::Duration;

use crate::partition::{event_kinds, harness_group, isolated_home, workspace};
use fabric_client::Client;
use fabric_client::api::SystemPath;
use fabric_core::id::JobId;

use crate::world::{Env, Fallible, Node, Wire, pair};

fn configure_actuator(
    env: &Env,
    authority: &Node,
    runner: &Node,
    spare: &Node,
    tools: &std::path::Path,
) -> Fallible {
    env.install(
        "actuator",
        r#"#!/bin/sh
set -eu
if [ "$8" = "$5" ]; then
    state=$6
    addr=$7
else
    state=$2
    addr=$4
    if [ -f "$state/hold" ]; then export FAKE_CODEX_HOLD=1; fi
fi
if [ "$FABRIC_CAPSULE_DRAIN" = 1 ]; then
    test "$(cat "$state/stopped")" = "$9 ${10}"
    echo "$9 ${10}" > "$state/replayed"
    exit 0
fi
export FABRIC_HOME="$state" PATH="$3:$PATH" HOME="$state.home"
echo "$8 $9" >> "$state/requests"
"$1" serve --listen "$addr" --wire tcp-tls </dev/null &
pid=$!
echo "$pid" > "$state/actuator.pid"
cat >/dev/null
if [ -f "$state/killed" ]; then
    wait "$pid" || true
    rm "$state/killed"
else
    kill -TERM "$pid"
    wait "$pid"
fi
echo "$9 ${10}" > "$state/stopped"
"#,
    )?;
    let command = serde_json::json!([
        env.bin().join("actuator"),
        env.fabric(),
        runner.state(),
        tools,
        runner.addr(),
        spare.id,
        spare.state(),
        spare.addr(),
    ]);
    let primary = &runner.id;
    let spare = &spare.id;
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
disk_bytes = 2147483648
"#
        ),
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpinned_overflow_launches_one_worker_and_drains_to_zero() -> Fallible {
    run(false, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unpinned_overflow_reuses_released_primary_after_failover_and_restart() -> Fallible {
    run(true, false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_plans_then_bursts_and_follows_without_a_primary_id() -> Fallible {
    run(false, true).await
}

async fn run(failover: bool, fleet: bool) -> Fallible {
    let env = Env::new()?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let mut runner = Node::new(&env, "burst", Wire::TcpTls)?;
    let mut spare = Node::new(&env, "spare", Wire::TcpTls)?;
    env.install_fake_codex()?;
    let tools = env.root.join("burst.bin");
    fs::rename(env.bin().join("codex"), tools.join("codex"))?;
    authority.start(None)?;
    for node in [&mut runner, &mut spare] {
        fs::create_dir(isolated_home(node))?;
        node.start(None)?;
        pair(&authority, node)?;
        node.kill()?;
    }
    authority.kill()?;

    configure_actuator(&env, &authority, &runner, &spare, &tools)?;
    if failover {
        fs::write(runner.state().join("hold"), "")?;
    }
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
    let job = if fleet {
        fleet_job(&env, &authority, &runner, &snapshot)?
    } else {
        create(&authority, &snapshot, "capsule-overflow-v1:example")?
    };
    if failover {
        cut_and_kill(&authority, &runner, &client, job).await?;
        wait_release(&authority, &spare, &client, job).await?;
        let status = client.managed_status(job, |_| {}).await?;
        assert_eq!(status.attempts.len(), 2, "{status:?}");
        assert_eq!(status.attempts[0].status, "superseded");
        assert_eq!(status.attempts[1].status, "succeeded");
        assert_eq!(status.attempts[1].assigned_runner, Some(spare.id.parse()?));
        assert_eq!(
            fs::read_to_string(workspace(&spare, job).join("cut.txt"))?,
            "saved"
        );
        assert_eq!(
            fs::read_to_string(spare.state().join("requests"))?,
            format!("{} {job}\n", spare.id)
        );
        authority.kill()?;
        // Recreate the crash window between the durable stop receipt and
        // the lease's closed bit. Restart must replay only the same drain.
        let path = authority
            .state()
            .join("capsule-pool.leases")
            .join(&spare.id);
        let mut lease: serde_json::Value = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(lease["job"], serde_json::to_value(job)?);
        lease["closed"] = false.into();
        fs::write(path, serde_json::to_vec(&lease)?)?;
        authority.start(None)?;
    }
    let next = if failover {
        create(&authority, &snapshot, "capsule-overflow-v1:reuse")?
    } else {
        job
    };
    wait_release(&authority, &runner, &client, next).await?;
    let status = client.managed_status(next, |_| {}).await?;
    assert_eq!(status.attempts.len(), 1);
    assert_eq!(status.attempts[0].assigned_runner, Some(primary.parse()?));
    assert_eq!(status.attempts[0].status, "succeeded", "{status:?}");
    let expected = if failover {
        assert_eq!(
            fs::read_to_string(spare.state().join("replayed"))?,
            fs::read_to_string(spare.state().join("stopped"))?
        );
        assert_eq!(
            fs::read_to_string(spare.state().join("requests"))?,
            format!("{} {job}\n", spare.id)
        );
        format!("{primary} {job}\n{primary} {next}\n")
    } else {
        format!("{primary} {job}\n")
    };
    assert_eq!(
        fs::read_to_string(runner.state().join("requests"))?,
        expected
    );
    assert!(runner.state().join("stopped").exists());
    Ok(())
}

fn fleet_job(env: &Env, authority: &Node, runner: &Node, snapshot: &str) -> Fallible<JobId> {
    let manifest = env.root.join("burst.toml");
    let path = manifest.to_str().ok_or("manifest path")?;
    let body = format!(
        r#"version = 1
base = "{snapshot}"
operation_key = "one-burst"
harness = "codex"
goals = ["private instruction"]
max_capsule_goals = 1
max_estimated_capsule_microusd = 100
[[capsule]]
goal_index = 0
overflow = true
replay_safe = true
estimated_cost_microusd = 100
"#
    );
    fs::write(path, body.replace("= 100\n[[", "= 99\n[["))?;
    authority.fails(&["run", path])?;
    fs::write(path, &body)?;
    let preview = authority.ok(&["run", path, "--plan", "--json"])?;
    assert!(!preview.contains("private instruction"));
    assert_eq!(
        super::answer(&preview)?["placements"][0]["mode"],
        "overflow"
    );
    authority.fails(&["run", path, "--plan", "--follow"])?;
    assert!(!runner.state().join("requests").exists());
    let result = super::answer(&authority.ok(&["run", path, "--follow", "--json"])?)?;
    assert_eq!(result["succeeded"], 1, "{result}");
    let replay = super::answer(&authority.ok(&["run", path, "--json"])?)?;
    assert_eq!(replay["jobs"], result["jobs"]);
    Ok(result["jobs"][0].as_str().ok_or("missing job")?.parse()?)
}

fn create(authority: &Node, snapshot: &str, key: &str) -> Fallible<JobId> {
    let args = [
        "managed",
        "create",
        "--snapshot",
        snapshot,
        "--goal",
        "read the input",
        "--harness",
        "codex",
        "--disk-bytes",
        "1048576",
        "--operation-key",
        key,
        "--recovery",
        "restart_from_acknowledged",
    ];
    let result = authority.ok(&args)?;
    let job: JobId = result.lines().next().ok_or("missing job")?.parse()?;
    let replay = authority.ok(&args)?;
    assert_eq!(replay.lines().next(), result.lines().next());
    Ok(job)
}

async fn cut_and_kill(authority: &Node, runner: &Node, client: &Client, job: JobId) -> Fallible {
    let token =
        super::bearer(&authority.ok(&["facade", "mint", "--actor", "e2e", "--ttl-ms", "600000"])?)?;
    let start = std::time::Instant::now();
    let first = loop {
        let status = client.managed_status(job, |_| {}).await?;
        if let Some(attempt) = status.attempts.first().filter(|a| a.status == "running") {
            break attempt.attempt;
        }
        if start.elapsed() > Duration::from_mins(1) {
            return Err(format!("no running primary: {status:?}\n{}", authority.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    fs::write(workspace(runner, job).join("cut.txt"), "saved")?;
    authority.ok(&[
        "managed",
        "checkpoint",
        &job.to_string(),
        "--operation-key",
        "overflow-cut",
    ])?;
    while !event_kinds(authority, &authority.id, &token, &job.to_string())?
        .iter()
        .any(|e| e["kind"] == "checkpoint_acknowledged")
    {
        if start.elapsed() > Duration::from_mins(1) {
            return Err(format!("no acknowledged cut: {}", authority.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let group = rustix::process::Pid::from_raw(harness_group(runner, first)?).ok_or("no group")?;
    let pid = fs::read_to_string(runner.state().join("actuator.pid"))?;
    let daemon = rustix::process::Pid::from_raw(pid.trim().parse()?).ok_or("no daemon")?;
    fs::remove_file(runner.state().join("hold"))?;
    fs::write(runner.state().join("killed"), "")?;
    rustix::process::kill_process(daemon, rustix::process::Signal::KILL)?;
    rustix::process::kill_process_group(group, rustix::process::Signal::KILL)?;
    wait_release(authority, runner, client, job).await
}

async fn wait_release(authority: &Node, runner: &Node, client: &Client, job: JobId) -> Fallible {
    let primary = &runner.id;
    let receipt = authority
        .state()
        .join("capsule-pool.leases")
        .join(format!("{primary}.{job}.released"));
    let start = std::time::Instant::now();
    while !receipt.exists() {
        if start.elapsed() > Duration::from_mins(1) {
            return Err(format!(
                "no release: {:?}\n{}",
                client.managed_status(job, |_| {}).await?,
                authority.log()
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

#[test]
fn local_fleet_follows_independent_attempts_and_reconnects() -> Fallible {
    let env = Env::new()?;
    let mut owner = Node::new(&env, "owner", Wire::TcpTls)?;
    owner.daemon_env("FAKE_PARALLEL_SESSIONS", "1".into());
    owner.start(None)?;
    let input = env.root.join("project");
    fs::create_dir(&input)?;
    fs::write(input.join("hello.txt"), "hello")?;
    let snapshot = owner.ok(&["managed", "import", input.to_str().ok_or("input path")?])?;
    let snapshot = snapshot
        .split_whitespace()
        .last()
        .ok_or("missing snapshot")?;
    let file = env.root.join("local.toml");
    fs::write(
        &file,
        format!(
            r#"version = 1
base = "{snapshot}"
operation_key = "two-local"
harness = "acp:fabric-fake-agent"
goals = ["Read the greeting", "Check spelling"]
max_capsule_goals = 0
"#
        ),
    )?;
    let path = file.to_str().ok_or("manifest path")?;
    let watch = ["run", path, "--follow", "--json"];
    let result = super::answer(&owner.ok(&watch)?)?;
    assert_eq!(result["succeeded"], 2, "{result}");
    assert_ne!(result["jobs"][0], result["jobs"][1]);
    assert_eq!(result, super::answer(&owner.ok(&watch)?)?);
    let sessions = fs::read_dir(env.home.join(".fake-agent"))?.collect::<Result<Vec<_>, _>>()?;
    assert_eq!(sessions.len(), 2, "{sessions:?}");
    Ok(())
}

#[test]
fn failed_fleet_reports_safe_guidance_on_follow_and_reconnect() -> Fallible {
    let env = Env::new()?;
    let mut owner = Node::new(&env, "owner", Wire::TcpTls)?;
    env.install(
        "codex",
        r#"#!/bin/sh
case "$1" in
  --version) echo 'codex-cli 0.155.1' ;;
  login) exit 0 ;;
  exec) echo 'PRIVATE_TEXT' >&2; exit 1 ;;
esac
"#,
    )?;
    owner.start(None)?;
    let root = env.root.join("project");
    fs::create_dir(&root)?;
    fs::write(root.join("file.txt"), "hello")?;
    let args = [
        "run",
        "--repo",
        root.to_str().ok_or("root")?,
        "--include",
        "file.txt",
        "--goal",
        "PRIVATE_GOAL",
        "--follow",
        "--json",
    ];
    let failure = owner.run(&args)?;
    assert_eq!(failure.status.code(), Some(1));
    assert!(failure.stdout.is_empty());
    let report: serde_json::Value = serde_json::from_slice(&failure.stderr)?;
    assert!(!report.to_string().contains("PRIVATE"));
    assert_eq!(report["reason"], "fleet_incomplete");
    let data = &report["data"];
    let diag = &data["outcomes"][0]["diagnostic"];
    assert_eq!(diag["reason"], "harness_exited");
    assert_eq!(diag["exit_code"], 1);
    let batch = data["batch"].as_str().ok_or("batch")?;
    let result = super::answer(&owner.ok(&["ps", batch, "--json"])?)?;
    assert_eq!(&result["outcomes"][0]["diagnostic"], diag);
    for message in [
        owner.ok(&["ps", batch])?,
        owner.fails(&["ps", batch, "--watch"])?,
    ] {
        assert!(message.contains("Exit 1."), "{message}");
        assert!(message.contains("fabric doctor --model NAME"));
        assert!(!message.contains("PRIVATE"));
    }
    Ok(())
}
