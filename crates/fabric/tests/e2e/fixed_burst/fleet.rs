//! One CLI submission, one authority and ten local runner daemons.
//! The external processes are scripted. No model or cloud API is called.
use super::{Sample, collect};
use crate::partition::{isolated_home, workspace};
use crate::relay::Relay;
use crate::world::{Env, Fallible, Node, Wire, pair};
use fabric_client::Client;
use fabric_client::api::{AnyWord, JobScopeWire, ResourceScopeWire, SystemPath};
use fabric_client::facade::Bearer;
use fabric_core::id::{JobId, NodeId};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const NAMES: [&str; 10] = ["r0", "r1", "r2", "r3", "r4", "r5", "r6", "r7", "r8", "r9"];
const JOBS: usize = 100;

fn start_workers(
    env: &std::sync::Arc<Env>,
    authority: &mut Node,
    measure_tcp: bool,
) -> Fallible<(Vec<Node>, Vec<Relay>)> {
    env.install_fake_codex()?;
    let script = fs::read_to_string(env.bin().join("codex"))?;
    let guard = r#"[ -z "$FAKE_CODEX_HOLD" ]"#;
    assert!(script.contains(guard));
    let check = r#"[ "$(cat input.txt)" = fleet ] || exit 1
printf '%s\n' "$prompt" > result.txt || exit 1
"#;
    env.install(
        "codex",
        &script.replacen(guard, &format!("{check}{guard}"), 1),
    )?;
    let mut config = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(authority.state().join("authority.toml"))?;
    writeln!(config, "[runner_slots]")?;
    let mut workers = Vec::new();
    for name in NAMES {
        let mut node = Node::new(env, name, Wire::TcpTls)?;
        let home = isolated_home(&node);
        fs::create_dir(&home)?;
        node.daemon_env("HOME", home.into_os_string());
        node.daemon_env("FAKE_CODEX_BURST_DELAY", "0.3".into());
        node.start(None)?;
        writeln!(config, "\"{}\" = 1", node.id)?;
        workers.push(node);
    }
    drop(config);
    authority.start(None)?;
    let mut relays = Vec::new();
    for (worker, name) in workers.iter().zip(NAMES) {
        if measure_tcp {
            let relay = Relay::start(env, name, worker.addr().parse()?)?;
            authority.ok(&["node", "add", &worker.id, &relay.addr.to_string()])?;
            worker.ok(&["node", "add", &authority.id])?;
            relays.push(relay);
        } else {
            pair(authority, worker)?;
        }
        authority.ok(&["node", "ping", &worker.id])?;
    }
    Ok((workers, relays))
}

// Read concurrently so the observation window does not grow by 500 ms per runner.
fn snapshot(relays: &[Relay]) -> Fallible<Vec<[u64; 2]>> {
    std::thread::scope(|scope| {
        let reads: Vec<_> = relays
            .iter()
            .map(|relay| {
                scope.spawn(|| {
                    relay
                        .settled(Duration::from_secs(5))
                        .map_err(|e| e.to_string())
                })
            })
            .collect();
        reads
            .into_iter()
            .map(|read| {
                let counters = read.join().map_err(|_| "relay reader panicked")??;
                assert_eq!(counters.udp_forwarded, [0, 0]);
                assert_eq!(counters.dropped(), 0);
                assert_eq!(counters.tcp_held, [0, 0]);
                assert!(counters.tcp_forwarded.iter().all(|&n| n > 0));
                Ok(counters.tcp_forwarded)
            })
            .collect()
    })
}

fn traffic(before: &[[u64; 2]], after: &[[u64; 2]]) -> Value {
    assert_eq!(before.len(), after.len());
    if before.is_empty() {
        return Value::Null;
    }
    assert_eq!(before.len(), NAMES.len());
    let mut up = 0;
    let mut down = 0;
    for (start, end) in before.iter().zip(after) {
        assert!(
            end[0] > start[0] && end[1] > start[1],
            "missing bidirectional traffic"
        );
        up += end[0] - start[0];
        down += end[1] - start[1];
    }
    json!({
        "setup_by_runner":before, "cumulative_by_runner":after,
        "to_runners":up, "to_authority":down, "total":up+down
    })
}

#[test]
fn fleet_tcp_excludes_setup_and_counts_each_direction_once() {
    assert!(traffic(&[], &[]).is_null());
    let bytes = traffic(&[[80, 20]; 10], &[[85, 22]; 10]);
    assert_eq!(bytes["to_runners"], 50);
    assert_eq!(bytes["to_authority"], 20);
    assert_eq!(bytes["total"], 70);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in 100 job local fleet, ten runner daemons"]
async fn one_command_ten_runners() -> Fallible {
    run_fleet(false).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in relay counters for ten local runner connections"]
async fn fleet_tcp_payload() -> Fallible {
    run_fleet(true).await
}

async fn run_fleet(measure_tcp: bool) -> Fallible {
    let env = Env::new()?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let (workers, relays) = start_workers(&env, &mut authority, measure_tcp)?;
    let ids: Vec<NodeId> = workers
        .iter()
        .map(|w| w.id.parse())
        .collect::<Result<_, _>>()?;
    let client = Client::new(authority.state().join("fabric.sock"));
    let source = env.root.join("input");
    fs::create_dir(&source)?;
    fs::write(source.join("input.txt"), "fleet\n")?;
    let base = client
        .managed_import(
            SystemPath::parse(source.to_str().ok_or("input path")?)?,
            vec![],
            |_| {},
        )
        .await?
        .snapshot;
    let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    let token = client
        .facade_mint(
            "fleet".into(),
            JobScopeWire::Any(AnyWord::Any),
            ResourceScopeWire::Any(AnyWord::Any),
            now + 1_800_000,
            |_| {},
        )
        .await?;
    let bearer = Bearer::parse_hex(&token.bearer)?;
    let path = env.root.join("fleet.toml");
    let pins: Vec<_> = workers.iter().map(|w| w.id.as_str()).collect();
    let goals: Vec<_> = (0..JOBS).map(|i| format!("fleet-{i}")).collect();
    fs::write(
        &path,
        format!(
            "version = 1\noperation_key = \"fleet-proof\"\nbase = \"{base}\"\nharness = \"codex\"\nrunners = {}\ngoals = {}\n",
            json!(pins),
            json!(goals)
        ),
    )?;
    let args = ["run", path.to_str().ok_or("fleet path")?, "--json"];
    let before = snapshot(&relays)?;
    let response: Value = serde_json::from_str(&authority.ok(&args)?)?;
    assert_eq!(response["base"], base.to_string());
    let names: Vec<String> = serde_json::from_value(response["jobs"].clone())?;
    let jobs: Vec<JobId> = names
        .iter()
        .map(|name| name.parse())
        .collect::<Result<_, _>>()?;
    assert_eq!(jobs.len(), JOBS);
    assert_eq!(jobs.iter().collect::<BTreeSet<_>>().len(), JOBS);
    let mut samples = Vec::new();
    let mut output_bytes = 0;
    let authority_id = authority.id.parse()?;
    tokio::time::timeout(Duration::from_mins(5), async {
        for (i, job) in jobs.into_iter().enumerate() {
            let sample = collect(&client, authority_id, &bearer, job, &ids)
                .await
                .map_err(|e| e.to_string())?;
            assert_eq!(sample.runner, i % workers.len());
            let output = workspace(&workers[sample.runner], job).join("result.txt");
            let result = fs::read_to_string(output)?;
            assert_eq!(result.trim(), goals[i]);
            output_bytes += result.len();
            samples.push(sample);
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    })
    .await??;
    let tcp_bytes = traffic(&before, &snapshot(&relays)?);
    assert_eq!(
        response,
        serde_json::from_str::<Value>(&authority.ok(&args)?)?
    );
    report_fleet(
        &samples,
        fs::metadata(source.join("input.txt"))?.len(),
        output_bytes,
        &tcp_bytes,
    )
}

// Nearest rank rounds fractional ranks up to the next observation.
fn latency(mut values: Vec<u64>) -> [u64; 3] {
    values.sort_unstable();
    [50, 95, 99].map(|p| values[(p * values.len()).div_ceil(100) - 1])
}

#[test]
fn fleet_latency_uses_nearest_rank() {
    assert_eq!(latency((1..=100).rev().collect()), [50, 95, 99]);
    assert_eq!(latency(vec![3, 1, 2]), [2, 3, 3]);
}

#[expect(
    clippy::print_stdout,
    reason = "opt-in fleet benchmark emits one machine-readable report"
)]
fn report_fleet(
    samples: &[Sample],
    input_bytes: u64,
    output_bytes: usize,
    tcp_bytes: &Value,
) -> Fallible {
    let first = samples
        .iter()
        .map(|s| s.accepted.at_ms)
        .min()
        .ok_or("empty fleet")?;
    let last = samples
        .iter()
        .map(|s| s.succeeded.at_ms)
        .max()
        .ok_or("empty fleet")?;
    let mut events = Vec::new();
    for s in samples {
        events.push((s.granted.seq, s.runner, true));
        events.push((s.succeeded.seq, s.runner, false));
    }
    events.sort_unstable();
    let mut active = BTreeSet::new();
    let mut peak = 0;
    for (_, runner, grant) in events {
        if grant {
            assert!(
                active.insert(runner),
                "overlapping grants on runner {runner}"
            );
        } else {
            assert!(active.remove(&runner));
        }
        peak = peak.max(active.len());
    }
    assert!(active.is_empty());
    assert!(peak > 1, "no concurrent reservations");
    let elapsed = last
        .checked_sub(first)
        .filter(|&n| n > 0)
        .ok_or("invalid elapsed time")?;
    let mut reserved = [0_u64; NAMES.len()];
    for s in samples {
        reserved[s.runner] += s.succeeded.at_ms - s.granted.at_ms;
    }
    assert!(reserved.iter().all(|&ms| ms <= elapsed));
    let slot_ms = elapsed * u64::try_from(NAMES.len())?;
    let occupied_ms = reserved.iter().sum::<u64>();
    let [q50, q95, q99] = latency(
        samples
            .iter()
            .map(|s| s.granted.at_ms - s.accepted.at_ms)
            .collect(),
    );
    let [l50, l95, l99] = latency(
        samples
            .iter()
            .map(|s| s.running.at_ms - s.granted.at_ms)
            .collect(),
    );
    let [c50, c95, c99] = latency(
        samples
            .iter()
            .map(|s| s.succeeded.at_ms - s.accepted.at_ms)
            .collect(),
    );
    println!(
        "FLEET_REPORT {}",
        json!({
            "mode":"loopback_scripted_pinned","machines":1,"runners":NAMES.len(),
            "verified_outputs":samples.len(),"peak_reserved_runners":peak,"elapsed_ms":elapsed,
            "jobs_per_second":1000.0*f64::from(u32::try_from(samples.len())?)/f64::from(u32::try_from(elapsed)?),
            "queue_ms_p50_p95":[q50,q95],"queue_ms_p99":q99,
            "launch_ms_p50_p95":[l50,l95],"launch_ms_p99":l99,
            "completion_ms_p50_p95":[c50,c95],"completion_ms_p99":c99,
            "occupied_slot_ms":occupied_ms,"idle_slot_ms":slot_ms-occupied_ms,
            "occupied_ms_by_runner":reserved,
            "distinct_input_bytes":input_bytes,"verified_output_bytes":output_bytes,
            "stale_observations_refused":samples.iter().map(|s|s.stale_observations_refused).sum::<usize>(),
            "billable_seconds":null, "tcp_payload_bytes":tcp_bytes,
            "cpu_seconds":null,"wire_bytes":null,"provider_cost":null,"lost_work_ms":null
        })
    );
    Ok(())
}
