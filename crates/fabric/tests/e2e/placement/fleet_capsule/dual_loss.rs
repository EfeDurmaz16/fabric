//! One host, 100 scripted goals, eight steady lanes, two leased routes.
//! Two replacement identities are paired ahead of time but offline until requested.
use std::collections::BTreeSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt as _;
use std::sync::Arc;
use std::time::{Duration, Instant};

use fabric_client::Client;
use fabric_client::api::SystemPath;
use fabric_core::id::{JobId, SnapshotId};
use fabric_core::managed::{
    AcceptedCheckpointPair, AttemptStatus, GrantToken, ManagedEvent, ResourceRef, SourceBinding,
};
use fabric_journal::{FILE_NAME, Journal};
use fabric_store::stage_inputs::{CheckpointInputPlan, stage_checkpoint_inputs};
use fabric_store::store::Store;
use serde_json::json;

use crate::checkpoint_producers::producer_gate;
use crate::partition::{isolated_home, workspace};
use crate::world::{Env, Fallible, Node, Wire, pair, read_pid, wait_for};

const LANES: usize = 8;
const GOALS: usize = 100;
const NAMES: [&str; 12] = [
    "p0", "p1", "s0", "s1", "r0", "r1", "r2", "r3", "r4", "r5", "r6", "r7",
];

fn install(env: &Env) -> Fallible {
    env.install_fake_codex()?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let anchor = r#"[ -z "$FAKE_CODEX_HOLD" ]"#;
    assert!(script.contains(anchor));
    env.install(
        "codex",
        &script.replacen(
            anchor,
            r#"
set -eu
[ "$(cat base.txt)" = fleet ] || exit 1
case "$FABRIC_HOME" in
  */p0|*/p1)
    printf '%s' "$prompt" > protected
    touch "$FABRIC_HOME/ready"
    IFS= read -r release < "$FABRIC_HOME/f7-gate-lane"
    exit 0 ;;
  */s0|*/s1)
    [ "$(cat protected)" = "$prompt" ] && [ ! -e after-cut ] || exit 1 ;;
  *)
    if mkdir "$FABRIC_HOME/ready" 2>/dev/null; then
      IFS= read -r release < "$FABRIC_HOME/f7-gate-lane"
      [ "$release" = release ] || exit 1
      touch "$FABRIC_HOME/progress"
    fi ;;
esac
printf '%s' "$prompt" > result.txt
touch "$FABRIC_HOME/$prompt"
IFS= read -r done < "$FABRIC_HOME/f7-gate-result"
[ "$done" = release ] || exit 1
exit 0
"#,
            1,
        ),
    )?;
    env.install(
        "lease",
        r#"#!/bin/sh
set -eu
bin=$1
root=$2
node=$3
export FABRIC_HOME="$(cat "$root/$node.path")"
export HOME="$FABRIC_HOME.home" FAKE_CODEX_BURST_DELAY=0
echo "$3 $4 $5 $6 $7" >> "$FABRIC_HOME/requests"
# A single refusal before opening the first replacement. The real pool
# must retry the original intent after its normal process retry delay.
if [ "$FABRIC_HOME" = "$root/s0" ] && mkdir "$FABRIC_HOME/throttled" 2>/dev/null; then exit 75; fi
if [ -f "$FABRIC_HOME/predecessor" ]; then
  old=$(cat "$FABRIC_HOME/predecessor")
  test -f "$root/authority/capsule-pool.leases/$old.$4.released" || exit 1
fi
"$bin" serve --listen "$(cat "$root/$node.addr")" --wire tcp-tls </dev/null &
pid=$!
echo "$pid" > "$FABRIC_HOME/pid"
cat >/dev/null
if [ -e "$FABRIC_HOME/fault" ]; then
  status=0
  wait "$pid" || status=$?
  [ "$status" -eq 137 ] || exit 1
else
  kill -TERM "$pid"
  wait "$pid"
fi
touch "$FABRIC_HOME/stopped"
"#,
    )
}

fn setup(env: &Arc<Env>, authority: &mut Node, daytona: bool) -> Fallible<Vec<Node>> {
    install(env)?;
    let mut config = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(authority.state().join("authority.toml"))?;
    writeln!(config, "[runner_slots]")?;
    let mut workers = Vec::new();
    for name in NAMES {
        let mut worker = Node::new(env, name, Wire::TcpTls)?;
        let home = isolated_home(&worker);
        fs::create_dir(&home)?;
        worker.daemon_env("HOME", home.into_os_string());
        worker.daemon_env("FAKE_CODEX_BURST_DELAY", "0".into());
        worker.start(None)?;
        writeln!(config, "\"{}\" = 1", worker.id)?;
        workers.push(worker);
    }
    drop(config);
    authority.start(None)?;
    for (i, worker) in workers.iter_mut().enumerate() {
        pair(authority, worker)?;
        authority.ok(&["node", "ping", &worker.id])?;
        if i < 4 {
            worker.kill()?;
            fs::write(
                env.root.join(format!("{}.path", worker.id)),
                worker.state().as_os_str().as_encoded_bytes(),
            )?;
            fs::write(env.root.join(format!("{}.addr", worker.id)), worker.addr())?;
        }
    }
    authority.kill()?;
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(authority.state().join("capsule-pool.toml"))?;
    let command = if daytona {
        writeln!(file, "verified_provider_stop = true")?;
        json!([
            std::env::var("FABRIC_TEST_NODE")?,
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../examples/daytona-fleet/actuator.mjs"
            ),
            std::env::var("FABRIC_TEST_CAPSULE")?,
            std::env::var("FABRIC_TEST_DAYTONA_ORIGIN")?,
            env.fabric(),
            env.root
        ])
    } else {
        json!([env.bin().join("lease"), env.fabric(), env.root])
    };
    writeln!(file, "command = {command}\nttl_ms = 600000\n[routes]")?;
    for i in 0..2 {
        writeln!(file, "\"{}\" = \"{}\"", workers[i].id, workers[i + 2].id)?;
        fs::write(workers[i + 2].state().join("predecessor"), &workers[i].id)?;
    }
    drop(file);
    authority.start(None)?;
    Ok(workers)
}

async fn submit(env: &Env, authority: &Node, workers: &[Node]) -> Fallible<Vec<JobId>> {
    let client = Client::new(authority.state().join("fabric.sock"));
    let source = env.root.join("source");
    fs::create_dir(&source)?;
    fs::write(source.join("base.txt"), "fleet")?;
    let base = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("source")?)?,
            vec![],
            |_| {},
        )
        .await?
        .snapshot;
    let pins: Vec<_> = workers[4..].iter().map(|w| &w.id).collect();
    let goals: Vec<_> = (0..GOALS).map(|n| format!("shard-{n:02}")).collect();
    let mut file = File::create(env.root.join("fleet.toml"))?;
    writeln!(
        file,
        "version = 1\noperation_key = \"dual-loss\"\nbase = \"{base}\"\nharness = \"codex\"\nrunners = {}\ngoals = {}",
        json!(pins),
        json!(goals)
    )?;
    for (i, worker) in workers[..2].iter().enumerate() {
        writeln!(
            file,
            "[[capsule]]\ngoal_index = {i}\nprimary = \"{}\"\nreplay_safe = true",
            worker.id
        )?;
    }
    drop(file);
    read_ids(env, authority)
}

fn read_ids(env: &Env, authority: &Node) -> Fallible<Vec<JobId>> {
    let result = authority.ok(&["run", env.root.join("fleet.toml").to_str().ok_or("path")?])?;
    let jobs = result
        .lines()
        .map(str::parse::<JobId>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(jobs.len(), GOALS);
    assert_eq!(jobs.iter().collect::<BTreeSet<_>>().len(), GOALS);
    Ok(jobs)
}

async fn cut(
    authority: &Node,
    workers: &[Node],
    journal: &Journal,
    jobs: &[JobId],
) -> Fallible<Vec<SnapshotId>> {
    for worker in workers[..2].iter().chain(&workers[4..]) {
        wait_for(&worker.state().join("ready"), "all ten initial lanes")?;
    }
    for (i, job) in jobs[..2].iter().enumerate() {
        authority.ok(&[
            "managed",
            "checkpoint",
            &job.to_string(),
            "--operation-key",
            &format!("cut-{i}"),
        ])?;
    }
    let mut snapshots = Vec::new();
    let start = Instant::now();
    for (i, job) in jobs[..2].iter().enumerate() {
        loop {
            let state = journal.job(*job)?.ok_or("missing initial job")?;
            if let [cp] = state.checkpoints.as_slice()
                && let Some(ack) = &cp.ack
            {
                assert_eq!(ack.fetched_from, workers[i].id.parse()?);
                snapshots.push(cp.snapshot);
                break;
            }
            if start.elapsed() > Duration::from_mins(2) {
                return Err(format!("no checkpoint for {i}: {state:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        fs::write(workspace(&workers[i], *job).join("after-cut"), "lost")?;
    }
    assert_ne!(snapshots[0], snapshots[1]);
    Ok(snapshots)
}

fn kill_and_release(workers: &[Node], gates: &mut [File]) -> Fallible<Vec<u128>> {
    let mut timestamps = Vec::new();
    for worker in &workers[..2] {
        let pid = rustix::process::Pid::from_raw(read_pid(&worker.state().join("pid"))?)
            .ok_or("invalid pid")?;
        timestamps.push(std::time::SystemTime::UNIX_EPOCH.elapsed()?.as_millis());
        rustix::process::kill_process(pid, rustix::process::Signal::KILL)?;
        // Keep normal actuator teardown active if PID lookup or signaling fails.
        fs::write(worker.state().join("fault"), "SIGKILL")?;
    }
    for gate in gates {
        gate.write_all(b"release\n")?;
    }
    for worker in &workers[4..] {
        wait_for(
            &worker.state().join("progress"),
            "steady lane progress after both losses",
        )?;
    }
    Ok(timestamps)
}

fn verify_leases(authority: &Node, workers: &[Node], jobs: &[JobId]) -> Fallible {
    for (i, w) in workers[..4].iter().enumerate() {
        let job = jobs[i % 2];
        let receipt = authority
            .state()
            .join("capsule-pool.leases")
            .join(format!("{}.{job}.released", w.id));
        wait_for(&receipt, "verified actuator release")?;
        assert!(w.state().join("stopped").exists());
        let calls = fs::read_to_string(w.state().join("requests"))?;
        let lines: Vec<_> = calls.lines().collect();
        assert_eq!(lines.len(), if i == 2 { 2 } else { 1 });
        assert!(lines[0].starts_with(&format!("{} {job} ", w.id)));
        assert!(lines.iter().all(|line| *line == lines[0]));
    }
    assert!(workers[2].state().join("throttled").exists());
    Ok(())
}

fn destination(i: usize) -> usize {
    if i < 2 { i + 2 } else { 4 + i % LANES }
}

/// Hold each scripted process until the authority acknowledges its result.
/// A single gate per runner is safe only because the slot limit is one.
async fn acknowledge_results(
    authority: &Node,
    journal: &Journal,
    workers: &[Node],
    jobs: &[JobId],
    gates: &mut [File],
) -> Fallible {
    let mut asked = BTreeSet::new();
    let mut released = BTreeSet::new();
    let start = Instant::now();
    while released.len() < GOALS {
        for (i, &job) in jobs.iter().enumerate() {
            let dest = destination(i);
            if released.contains(&i)
                || !workers[dest].state().join(format!("shard-{i:02}")).exists()
            {
                continue;
            }
            let state = journal.job(job)?.ok_or("missing result job")?;
            let Some(last) = state
                .attempts
                .last()
                .filter(|a| a.status == AttemptStatus::Running)
            else {
                continue;
            };
            if asked.insert(i) {
                authority.ok(&[
                    "managed",
                    "checkpoint",
                    &job.to_string(),
                    "--operation-key",
                    &format!("result-{i}"),
                ])?;
            } else if state
                .acknowledged()
                .iter()
                .any(|ack| ack.attempt == last.id && ack.generation == last.generation)
            {
                gates[dest - 2].write_all(b"release\n")?;
                released.insert(i);
            }
        }
        if start.elapsed() > Duration::from_mins(4) {
            return Err(format!(
                "{} cuts requested, {} results acknowledged: {}",
                asked.len(),
                released.len(),
                authority
                    .log()
                    .lines()
                    .rev()
                    .take(5)
                    .collect::<Vec<_>>()
                    .join("\n")
            )
            .into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

fn restore_outputs(env: &Env, authority: &Node, outputs: &[AcceptedCheckpointPair]) -> Fallible {
    let store = Store::open(&authority.state().join("store"))?;
    let mut unique = BTreeSet::new();
    for (i, pair) in outputs.chunks_exact(2).enumerate() {
        let inputs = [pair[0], pair[1]];
        let jobs = inputs.map(|p| p.token().job);
        let plan = CheckpointInputPlan {
            base: outputs[0].base(),
            jobs,
        };
        let staged = stage_checkpoint_inputs(&store, &env.root, plan, inputs)?;
        for (name, input) in ["a", "b"].into_iter().zip(staged.ordered()) {
            let index = 2 * i + usize::from(input.token().job == jobs[1]);
            let path = staged.root().join(name);
            assert!(unique.insert(input.result()));
            assert_eq!(
                fs::read(path.join("result.txt"))?,
                format!("shard-{index:02}").as_bytes()
            );
            assert!(!path.join("after-cut").exists());
        }
    }
    assert_eq!(unique.len(), GOALS);
    Ok(())
}

async fn verify_outputs(
    journal: &Journal,
    workers: &[Node],
    jobs: &[JobId],
    cuts: &[SnapshotId],
) -> Fallible<Vec<AcceptedCheckpointPair>> {
    let mut outputs = Vec::new();
    let start = Instant::now();
    for (i, &job) in jobs.iter().enumerate() {
        let worker = &workers[destination(i)];
        let state = loop {
            let state = journal.job(job)?.ok_or("missing job")?;
            if state
                .attempts
                .last()
                .is_some_and(|a| a.status == AttemptStatus::Succeeded)
            {
                break state;
            }
            if start.elapsed() > Duration::from_mins(4) {
                return Err(format!("job {i} incomplete: {state:?}").into());
            }
            tokio::time::sleep(Duration::from_millis(125)).await;
        };
        assert_eq!(state.attempts.len(), if i < 2 { 2 } else { 1 });
        let last = state.attempts.last().ok_or("no attempt")?;
        assert_eq!(
            last.resource,
            ResourceRef::Node {
                node: worker.id.parse()?
            }
        );
        if i < 2 {
            let first = &state.attempts[0];
            assert_eq!(
                first.resource,
                ResourceRef::Node {
                    node: workers[i].id.parse()?
                }
            );
            assert!(matches!(first.status, AttemptStatus::Superseded { .. }));
            assert!(last.generation > first.generation);
            assert_eq!(last.initial_checkpoint, Some(cuts[i]));
        }
        let expected = format!("shard-{i:02}");
        assert_eq!(
            fs::read(workspace(worker, job).join("result.txt"))?,
            expected.as_bytes()
        );
        let events = journal.events(job, None, u32::MAX)?;
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(
                    e.frame.event,
                    ManagedEvent::AttemptObserved {
                        status: AttemptStatus::Succeeded,
                        ..
                    }
                ))
                .count(),
            1
        );
        let SourceBinding::Snapshot { snapshot: base } = state.job.source else {
            return Err("wrong base".into());
        };
        let token = GrantToken {
            job,
            attempt: last.id,
            generation: last.generation,
        };
        let mut results = state
            .checkpoints
            .iter()
            .filter(|cut| cut.attempt == last.id && cut.ack.is_some());
        let result = results.next().ok_or("missing result")?.snapshot;
        assert!(results.next().is_none(), "duplicate acknowledged result");
        if i < 2 {
            assert!(
                state
                    .accepted_recovered_checkpoint_pair(token, base, cuts[i])
                    .is_err()
            );
        }
        outputs.push(state.accepted_recovered_checkpoint_pair(token, base, result)?);
    }
    Ok(outputs)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "local fault experiment with twelve worker identities and a scripted agent"]
async fn one_manifest_two_losses() -> Fallible {
    exercise(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "run via examples/daytona-fleet/prove.mjs with the local Capsule packages"]
async fn daytona_local_recovery() -> Fallible {
    exercise(true).await
}

async fn exercise(daytona: bool) -> Fallible {
    let env = Env::new()?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let workers = setup(&env, &mut authority, daytona)?;
    let mut gates = workers[..2]
        .iter()
        .chain(&workers[4..])
        .map(|w| producer_gate(w, "lane"))
        .collect::<Fallible<Vec<_>>>()?;
    let mut results = workers[2..]
        .iter()
        .map(|w| producer_gate(w, "result"))
        .collect::<Fallible<Vec<_>>>()?;
    let start = Instant::now();
    let jobs = submit(&env, &authority, &workers).await?;
    let journal = Journal::open(&authority.state().join("managed").join(FILE_NAME))?;
    let cuts = cut(&authority, &workers, &journal, &jobs).await?;
    let kill_at = start.elapsed();
    let kills = kill_and_release(&workers, &mut gates)?;
    let progress_at = start.elapsed();
    acknowledge_results(&authority, &journal, &workers, &jobs, &mut results).await?;
    verify_leases(&authority, &workers, &jobs)?;
    let drained_at = start.elapsed();
    if daytona {
        for (i, worker) in workers[..4].iter().enumerate() {
            let record = fs::read_to_string(worker.state().join("stopped"))?;
            let mut value: serde_json::Value = serde_json::from_str(&record)?;
            if i >= 2 {
                let job = jobs[i - 2];
                let state = journal.job(job)?.ok_or("missing recovered job")?;
                let last = state.attempts.last().ok_or("missing replacement")?;
                let running = journal.first_running(job)?;
                let (_, at) = running
                    .get(&(last.id, last.generation))
                    .ok_or("missing running event")?;
                let delta = u128::from(*at).checked_sub(kills[i - 2]).ok_or("clock")?;
                value["kill_to_running_ms"] = json!(delta);
            }
            assert_eq!(value["code"], if i < 2 { 42 } else { 0 });
            assert_eq!(value["target"], if i % 2 == 0 { "us" } else { "eu" });
            writeln!(std::io::stdout().lock(), "DAYTONA_LEASE {value}")?;
        }
    }
    let outputs = verify_outputs(&journal, &workers, &jobs, &cuts).await?;
    assert_eq!(read_ids(&env, &authority)?, jobs);
    assert_eq!(journal.verify()?.jobs, u64::try_from(GOALS)?);
    authority.kill()?;
    restore_outputs(&env, &authority, &outputs)?;
    let complete = start.elapsed();
    writeln!(
        std::io::stdout().lock(),
        "DUAL_LOSS {}",
        json!({
            "host_count":1,"steady_slots":8,"primary_workers":2,"replacement_workers":2,
            "goals":GOALS,"verified_outputs":outputs.len(),"staged_pairs":outputs.len()/2,"unprotected_bytes_lost":8,"verified_bytes":GOALS*8,"worker_kills":2,
            "superseded":2,"lease_releases":4,"actuator_refusals":1,
            "submission_to_kill_ms":kill_at.as_millis(),
            "kills_to_all_steady_progress_ms":progress_at.checked_sub(kill_at).ok_or("clock")?.as_millis(),
            "kills_to_four_releases_observed_ms":drained_at.checked_sub(kill_at).ok_or("clock")?.as_millis(),
            "submission_to_verification_ms":complete.as_millis(),
            "simulated":["codex","provider","one actuator refusal"],"provider_cost":null
        })
    )?;
    Ok(())
}
