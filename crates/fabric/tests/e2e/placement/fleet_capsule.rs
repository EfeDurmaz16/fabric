//! The actuator starts and stops a real paired peer. Codex is scripted,
//! no provider is contacted, and all three daemons run on the same host.
use std::fs;
use std::io::Write;
use std::time::Duration;

use fabric_client::Client;
use fabric_client::api::SystemPath;
use fabric_core::id::{JobId, SnapshotId};
use fabric_journal::{FILE_NAME, Journal};

use crate::checkpoint_producers::{install_checkpoint_harness, producer_gate};
use crate::partition::{isolated_home, workspace};
use crate::world::{Env, Fallible, Node, Wire, pair, read_pid, wait_for};

fn configure_actuator(env: &Env, authority: &Node, runner: &Node, spare: &Node) -> Fallible {
    env.install(
        "actuator",
        r#"#!/bin/sh
set -eu
case "$8" in
  "$2") export FABRIC_HOME="$3"; addr="$4" ;;
  "$5") export FABRIC_HOME="$6"; addr="$7" ;;
  *) exit 1 ;;
esac
export HOME="$FABRIC_HOME.home"
echo "$8 $9" >> "$FABRIC_HOME/requests"
"$1" serve --listen "$addr" --wire tcp-tls </dev/null &
pid=$!
echo "$pid" > "$FABRIC_HOME/actuator-pid"
cat >/dev/null
if [ ! -f "$FABRIC_HOME/fault" ]; then
  kill -TERM "$pid"
  wait "$pid"
else
  status=0
  wait "$pid" || status=$?
  [ "$status" -eq 137 ] || exit 1
fi
echo stopped > "$FABRIC_HOME/stopped"
"#,
    )?;
    let command = serde_json::json!([
        env.bin().join("actuator"),
        env.fabric(),
        runner.id,
        runner.state(),
        runner.addr(),
        spare.id,
        spare.state(),
        spare.addr(),
    ]);
    let primary = &runner.id;
    let prewarmed = spare.daemon_pid().map(|_| spare.id.as_str());
    let prewarmed = serde_json::to_string(prewarmed.as_slice())?;
    let spare = &spare.id;
    fs::write(
        authority.state().join("capsule-pool.toml"),
        format!(
            r#"
command = {command}
ttl_ms = 120000
prewarmed_replacements = {prewarmed}
[routes]
"{primary}" = "{spare}"
"#
        ),
    )?;
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_capsule_recovers_the_same_job_on_its_configured_replacement() -> Fallible {
    recover(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fleet_capsule_dials_a_paired_prewarmed_spare_without_a_manual_ping() -> Fallible {
    recover(true).await
}

async fn recover(prewarmed: bool) -> Fallible {
    let env = Env::new()?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let mut runner = Node::new(&env, "burst", Wire::TcpTls)?;
    let mut spare = Node::new(&env, "spare", Wire::TcpTls)?;
    install_checkpoint_harness(&env)?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let anchor = "case \"$prompt\" in";
    assert!(script.contains(anchor));
    env.install(
        "codex",
        &script.replacen(
            anchor,
            r#"if [ -f answer.bin ]; then
    [ "$(cat answer.bin)" = answer-a ] && [ ! -f after-cut ] || exit 1
    touch "$FABRIC_HOME/restored"
    exit 0
fi
case "$prompt" in"#,
            1,
        ),
    )?;
    authority.start(None)?;
    for peer in [&mut runner, &mut spare] {
        let home = isolated_home(peer);
        fs::create_dir(&home)?;
        peer.daemon_env("HOME", home.into_os_string());
        peer.start(None)?;
        pair(&authority, peer)?;
        peer.kill()?;
    }
    authority.kill()?;

    let mut gate = producer_gate(&runner, "produce-a")?;
    // Pairing persisted only the spare's address on the authority. Both
    // daemons restarted, so no session survives and the spare cannot dial back.
    if prewarmed {
        spare.start(None)?;
    }
    configure_actuator(&env, &authority, &runner, &spare)?;
    authority.start(None)?;
    let client = Client::new(authority.state().join("fabric.sock"));
    let jobs = admit(&env, &client, &authority, &runner, &spare).await?;
    wait_for(&runner.state().join("f7-ready-produce-a"), "primary output")?;
    let checkpoint = checkpoint(&authority, &runner, jobs[0], 1).await?;
    kill_primary(&runner, jobs[0], &mut gate)?;
    verify(&client, &authority, &runner, &spare, &jobs, checkpoint).await
}

async fn admit(
    env: &Env,
    client: &Client,
    authority: &Node,
    runner: &Node,
    spare: &Node,
) -> Fallible<Vec<JobId>> {
    let primary = &runner.id;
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
    let file = env.root.join("fleet.toml");
    let args = ["run", file.to_str().ok_or("invalid path")?];
    let normal = format!(
        r#"version = 1
operation_key = "mixed"
base = "{snapshot}"
harness = "codex"
runners = ["{}"]
goals = ["produce-a", "local"]
"#,
        authority.id
    );
    let manifest = format!(
        r#"{normal}
max_capsule_goals = 1
max_estimated_capsule_microusd = 70000
[[capsule]]
estimated_cost_microusd = 70000
goal_index = 0
primary = "{primary}"
replay_safe = true
"#
    );
    fs::write(
        &file,
        manifest.replace("cost_microusd = 70000", "cost_microusd = 70001"),
    )?;
    assert!(
        authority
            .fails(&args)?
            .contains("max_estimated_capsule_microusd")
    );
    assert!(client.managed_list(|_| {}).await?.jobs.is_empty());
    assert!(!runner.state().join("requests").exists());
    fs::write(&file, &manifest)?;
    let preview: serde_json::Value =
        serde_json::from_str(&authority.ok(&["run", args[1], "--plan", "--json"])?)?;
    assert_eq!(preview["estimated_capsule_microusd"], 70000);
    assert_eq!(preview["placements"][0]["node"], primary.as_str());
    assert!(client.managed_list(|_| {}).await?.jobs.is_empty());
    assert!(!runner.state().join("requests").exists());
    fs::write(&file, manifest.replace(primary, &spare.id))?;
    assert!(
        authority
            .fails(&args)?
            .contains("configured Capsule primary")
    );
    assert!(client.managed_list(|_| {}).await?.jobs.is_empty());
    assert!(!runner.state().join("requests").exists());
    fs::write(&file, &manifest)?;
    let result = authority.ok(&args)?;
    let jobs = result
        .lines()
        .map(str::parse::<JobId>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(jobs.len(), 2);

    assert_eq!(authority.ok(&args)?, result);
    fs::write(&file, normal)?;
    authority.fails(&args)?;
    assert_eq!(client.managed_list(|_| {}).await?.jobs.len(), 2);
    Ok(jobs)
}

async fn checkpoint(
    authority: &Node,
    runner: &Node,
    job: JobId,
    count: usize,
) -> Fallible<SnapshotId> {
    let primary = &runner.id;
    let journal = Journal::open(&authority.state().join("managed").join(FILE_NAME))?;
    authority.ok(&[
        "managed",
        "checkpoint",
        &job.to_string(),
        "--operation-key",
        &format!("cut-{count}"),
    ])?;
    let start = std::time::Instant::now();
    loop {
        let state = journal.job(job)?.ok_or("job missing")?;
        if state.checkpoints.len() == count
            && let Some(cut) = state.checkpoints.last()
            && let Some(ack) = &cut.ack
        {
            assert_eq!(ack.fetched_from, primary.parse()?);
            return Ok(cut.snapshot);
        }
        if start.elapsed() > Duration::from_secs(30) {
            return Err(format!("checkpoint missing {state:?}").into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn kill_primary(runner: &Node, job: JobId, gate: &mut fs::File) -> Fallible {
    fs::write(workspace(runner, job).join("after-cut"), "unprotected")?;
    let pid = rustix::process::Pid::from_raw(read_pid(&runner.state().join("actuator-pid"))?)
        .ok_or("invalid pid")?;
    rustix::process::kill_process(pid, rustix::process::Signal::KILL)?;
    // A failed signal must leave the actuator on its normal shutdown path.
    fs::write(runner.state().join("fault"), "SIGKILL")?;
    gate.write_all(b"release\n")?;
    Ok(())
}

async fn verify(
    client: &Client,
    authority: &Node,
    runner: &Node,
    spare: &Node,
    jobs: &[JobId],
    checkpoint: SnapshotId,
) -> Fallible {
    let primary = &runner.id;
    let job = jobs[0];
    let receipt = authority
        .state()
        .join("capsule-pool.leases")
        .join(format!("{}.{job}.released", spare.id));
    let start = std::time::Instant::now();
    let prewarmed = spare.daemon_pid().is_some();
    let (status, local) = loop {
        let status = client.managed_status(job, |_| {}).await?;
        let local = client.managed_status(jobs[1], |_| {}).await?;
        if (prewarmed || receipt.exists())
            && status.attempts.iter().any(|a| a.status == "succeeded")
            && local.attempts.iter().any(|a| a.status == "succeeded")
        {
            break (status, local);
        }
        if start.elapsed() > Duration::from_mins(1) {
            return Err(format!("recovery incomplete: {status:?}\n{}", authority.log()).into());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(local.attempts.len(), 1);
    assert_eq!(
        local.attempts[0].assigned_runner,
        Some(authority.id.parse()?)
    );
    assert_eq!(status.attempts.len(), 2);
    assert_eq!(status.attempts[0].status, "superseded");
    assert_eq!(status.attempts[1].assigned_runner, Some(spare.id.parse()?));
    assert_eq!(status.attempts[1].initial_checkpoint, Some(checkpoint));
    assert!(spare.state().join("restored").exists());
    if prewarmed {
        assert!(!spare.state().join("requests").exists());
        assert!(!spare.state().join("stopped").exists());
        assert!(!receipt.exists());
    } else {
        assert!(spare.state().join("stopped").exists());
        assert_eq!(
            fs::read_to_string(spare.state().join("requests"))?,
            format!("{} {job}\n", spare.id)
        );
    }
    assert_eq!(status.attempts[0].assigned_runner, Some(primary.parse()?));
    assert_eq!(status.attempts[1].status, "succeeded", "{status:?}");
    assert_eq!(
        fs::read_to_string(runner.state().join("requests"))?,
        format!("{primary} {job}\n")
    );
    assert!(runner.state().join("stopped").exists());
    Ok(())
}

mod automatic;
mod dual_loss;
mod recovery;

fn install_mixed_harness(env: &Env, goals: [&str; 2], burst_model: &str) -> Fallible {
    env.install_fake_codex()?;
    fs::rename(env.bin().join("codex"), env.bin().join("fixture-codex"))?;
    fs::write(
        env.home.join("goals"),
        serde_json::to_vec(&serde_json::json!({"goals":goals}))?,
    )?;
    env.install(
        "codex",
        &r#"#!/bin/sh
set -e
if [ "$1" = exec ] && [ "$2" = --sandbox ]; then
    cat >/dev/null
    while [ "$1" != --output-last-message ]; do shift; done
    cat "$HOME/goals" > "$2"
    exit 0
fi
if [ "$1" = exec ]; then
    for arg do goal=$arg; done
    # A job that started before is told so after its goal.
    goal=$(printf '%s\n' "$goal" | head -n 1)
    case "$FABRIC_HOME/$goal" in
        */authority/Write\ greetings*) file=src/greet.txt; model=local ;;
        */authority/Document\ greetings)
            if [ -f "$FABRIC_HOME/timed" ]; then
                file=README.md; model=local
            else
                [ "$(cat README.md)" = "$goal" ] && [ ! -e after-cut ] || exit 1
                [ ! -e src/greet.txt ] && [ ! -e package.json ] || exit 1
                printf '%s\n' "$@" | grep -Fxq 'model="local"'
                touch "$FABRIC_HOME/restored"
                export FAKE_CODEX_BURST_DELAY=0
                exec fixture-codex "$@"
            fi ;;
        */burst/Document\ greetings) file=README.md; model=BURST_MODEL ;;
        *) exit 1 ;;
    esac
    printf '%s\n' "$@" | grep -Fxq "model=\"$model\""
    echo "$goal" > "$file"
    touch "$FABRIC_HOME/agent-ready"
    if [ -f "$FABRIC_HOME/timed" ]; then
        sleep 4
    else
        IFS= read -r release < "$FABRIC_HOME/f7-gate-mixed"
    fi
    export FAKE_CODEX_BURST_DELAY=0
fi
exec fixture-codex "$@"
"#
        .replace("BURST_MODEL", burst_model),
    )
}

fn mixed_pool(env: &std::sync::Arc<Env>) -> Fallible<(Node, Node, Node)> {
    let mut authority = Node::new(env, "authority", Wire::TcpTls)?;
    let mut runner = Node::new(env, "burst", Wire::TcpTls)?;
    let mut spare = Node::new(env, "spare", Wire::TcpTls)?;
    authority.start(None)?;
    for peer in [&mut runner, &mut spare] {
        let home = isolated_home(peer);
        fs::create_dir(&home)?;
        peer.daemon_env("HOME", home.into_os_string());
        peer.start(None)?;
        pair(&authority, peer)?;
        peer.kill()?;
    }
    authority.kill()?;
    configure_actuator(env, &authority, &runner, &spare)?;
    Ok((authority, runner, spare))
}

fn project_cli(env: &Env, authority: &Node, args: &[&str]) -> Fallible<serde_json::Value> {
    let out = env
        .command(env.fabric(), authority.state())
        .current_dir(&env.repo)
        .args(args)
        .output()?;
    assert!(out.status.success(), "{out:?}\n{}", authority.log());
    super::answer(&String::from_utf8(out.stdout)?)
}

#[test]
fn approved_plan_leases_only_the_last_goal_and_accepts_both_outputs() -> Fallible {
    let env = Env::new()?;
    install_mixed_harness(&env, ["Write greetings", "Document greetings"], "cloud")?;
    let (mut authority, runner, spare) = mixed_pool(&env)?;
    authority.start(None)?;

    let cli = |args: &[&str]| project_cli(&env, &authority, args);
    let plan = cli(&[
        "run",
        "--agents",
        "2",
        "--model",
        "local",
        "--capsule-last",
        &runner.id,
        "--capsule-model",
        "cloud",
        "--replay-safe",
        "--json",
        "--",
        "Improve greetings",
    ])?;
    let requests = runner.state().join("requests");
    assert!(!requests.exists());
    assert_eq!(cli(&["ps", "--json"])?["jobs"], serde_json::json!([]));
    let mut local_gate = producer_gate(&authority, "mixed")?;
    let mut cloud_gate = producer_gate(&runner, "mixed")?;
    let approve = [
        "run",
        "--approve",
        plan["digest"].as_str().ok_or("plan")?,
        "--json",
    ];
    let submitted = cli(&approve)?;
    let batch = submitted["batch"].as_str().ok_or("batch")?;
    let first = submitted["jobs"][0].as_str().ok_or("local job")?;
    let last = submitted["jobs"][1].as_str().ok_or("remote job")?;
    // Both processes must reach their gates before either can finish.
    for node in [&authority, &runner] {
        wait_for(&node.state().join("agent-ready"), node.name)?;
    }
    local_gate.write_all(b"release\n")?;
    cloud_gate.write_all(b"release\n")?;
    let result = super::answer(&authority.ok(&["ps", batch, "--watch", "--json"])?)?;
    assert_eq!(result["succeeded"], 2, "{result}");
    wait_for(&runner.state().join("stopped"), "release of leased runner")?;
    assert_eq!(cli(&approve)?, submitted);
    assert_eq!(
        fs::read_to_string(requests)?,
        format!("{} {last}\n", runner.id)
    );
    assert!(!spare.state().join("requests").exists());

    let accept = ["accept", batch, "--job", first, "--job", last, "--json"];
    let preview = cli(&accept)?;
    let digest = preview["digest"].as_str().ok_or("patch digest")?;
    let applied = cli(&[&accept[..], &["--apply", digest]].concat())?;
    assert_eq!(applied["applied"], true);
    assert_eq!(
        fs::read_to_string(env.repo.join("src/greet.txt"))?,
        "Write greetings\n"
    );
    assert_eq!(
        fs::read_to_string(env.repo.join("README.md"))?,
        "Document greetings\n"
    );
    Ok(())
}
