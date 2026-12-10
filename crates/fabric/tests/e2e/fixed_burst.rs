//! Opt-in managed-job bursts across the same fixed local fleet.
//! The baseline observes uncapped scheduling. The comparison alternates
//! uncapped scheduling and one slot per runner. Both use authority journal timestamps.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fabric_client::Client;
use fabric_client::api::{
    AnyWord, JobScopeWire, ManagedPolicy, ManagedSource, ResourceScopeWire, SecretRefWire,
};
use fabric_client::facade::{Bearer, ClientMessage, EventWire, FacadeAnswer, Submit};
use fabric_core::harness::HarnessKind;
use fabric_core::id::{JobId, NodeId};
use fabric_core::managed::{EventSeq, OperationKey};
use serde_json::{Value, json};
use tokio::sync::Barrier;
use tokio::task::JoinSet;

use crate::world::{Env, Fallible, Node, Wire, pair};

type BurstResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const JOBS: usize = 12;
const REPETITIONS: usize = 3;
const TURN_SECONDS: &str = "2";
const RUNNER_SECRET: &str = "FIXED_BURST_RUNNER";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Uncapped,
    OneSlot,
}

impl Mode {
    const fn name(self) -> &'static str {
        match self {
            Mode::Uncapped => "uncapped",
            Mode::OneSlot => "one_slot_each",
        }
    }
}

struct Sample {
    job: String,
    runner: usize,
    accepted: Stamp,
    granted: Stamp,
    running: Stamp,
    succeeded: Stamp,
    stale_observations_refused: usize,
}

struct Stamp {
    seq: EventSeq,
    at_ms: u64,
}

impl Stamp {
    fn json(&self) -> Value {
        json!({"seq": self.seq.to_string(), "at_ms": self.at_ms})
    }
}

impl From<&EventWire> for Stamp {
    fn from(event: &EventWire) -> Self {
        Self {
            seq: event.seq,
            at_ms: event.at_ms,
        }
    }
}

enum Change {
    Accepted,
    Granted(usize),
    Running(usize),
    Succeeded(usize),
}

fn one<'a>(
    events: &'a [EventWire],
    kind: &str,
    status: Option<&str>,
) -> BurstResult<&'a EventWire> {
    let mut matching = events.iter().filter(|e| {
        e.kind() == kind
            && status
                .is_none_or(|status| e.event.get("status").and_then(Value::as_str) == Some(status))
    });
    let event = matching
        .next()
        .ok_or_else(|| format!("missing {kind} {status:?}"))?;
    assert!(
        matching.next().is_none(),
        "duplicate {kind} {status:?}: {events:?}"
    );
    Ok(event)
}

async fn collect(
    client: &Client,
    authority: NodeId,
    token: &Bearer,
    job: JobId,
    runners: &[NodeId],
) -> BurstResult<Sample> {
    let mut history = Vec::new();
    let mut cursor = None;
    loop {
        let page = client
            .facade_call(
                authority,
                &ClientMessage::Watch {
                    token: token.clone(),
                    job,
                    after: cursor,
                    wait_ms: Some(1000),
                },
                |_| {},
            )
            .await?;
        let FacadeAnswer::Events {
            events,
            next,
            lagged,
            closed,
            ..
        } = page
        else {
            return Err(format!("unexpected watch response: {page:?}").into());
        };
        assert!(!lagged, "{job}: watch lost a journal interval");
        if !events.is_empty() {
            assert_ne!(next, cursor, "{job}: watch cursor stalled");
        }
        cursor = next;
        history.extend(events);
        if history.iter().any(|event| {
            event.kind() == "attempt_observed"
                && matches!(
                    event.event.get("status").and_then(Value::as_str),
                    Some("succeeded" | "failed" | "cancelled")
                )
        }) {
            break;
        }
        assert!(
            closed.is_none(),
            "{job}: watch closed before attempt completion: {closed:?}"
        );
    }

    let accepted = one(&history, "command_accepted", None)?;
    let grant = one(&history, "attempt_granted", None)?;
    let running = one(&history, "attempt_observed", Some("running"))?;
    let end = one(&history, "attempt_observed", Some("succeeded"))?;
    let attempt = grant
        .event
        .get("attempt")
        .and_then(Value::as_str)
        .ok_or("grant had no attempt ID")?;
    for event in [running, end] {
        assert_eq!(
            event.event.get("attempt").and_then(Value::as_str),
            Some(attempt),
            "{job}"
        );
    }
    assert!(
        accepted.seq < grant.seq && grant.seq < running.seq && running.seq < end.seq,
        "{job}"
    );
    assert!(
        accepted.at_ms <= grant.at_ms && grant.at_ms <= running.at_ms && running.at_ms <= end.at_ms,
        "{job}: authority clock moved backwards"
    );
    let node: NodeId = grant
        .event
        .get("node")
        .and_then(Value::as_str)
        .ok_or("grant had no node")?
        .parse()?;
    let runner = runners
        .iter()
        .position(|id| *id == node)
        .ok_or("grant went outside the fixed runner pool")?;
    Ok(Sample {
        job: job.to_string(),
        runner,
        accepted: accepted.into(),
        granted: grant.into(),
        running: running.into(),
        succeeded: end.into(),
        stale_observations_refused: history
            .iter()
            .filter(|e| e.kind() == "stale_observation_refused")
            .count(),
    })
}

fn percentiles(mut samples: Vec<u64>) -> [u64; 2] {
    samples.sort_unstable();
    [50, 95].map(|p| samples[(p * samples.len()).div_ceil(100) - 1])
}

#[expect(
    clippy::print_stdout,
    reason = "opt-in benchmark publishes JSON measurements"
)]
fn report(mode: Mode, repetition: usize, runners: [NodeId; 2], samples: &[Sample]) -> Fallible {
    let first_accept = samples
        .iter()
        .map(|s| s.accepted.at_ms)
        .min()
        .ok_or("empty burst")?;
    let last_success = samples
        .iter()
        .map(|s| s.succeeded.at_ms)
        .max()
        .ok_or("empty burst")?;
    let mut timeline = BTreeMap::new();
    for sample in samples {
        for (seq, change) in [
            (sample.accepted.seq, Change::Accepted),
            (sample.granted.seq, Change::Granted(sample.runner)),
            (sample.running.seq, Change::Running(sample.runner)),
            (sample.succeeded.seq, Change::Succeeded(sample.runner)),
        ] {
            assert!(
                timeline.insert(seq, change).is_none(),
                "duplicate journal sequence {seq}"
            );
        }
    }
    let mut peak_pending = 0;
    let mut peak_active = 0;
    let mut running = [0; 2];
    let mut peak_running = [0; 2];
    let mut reserved = [0; 2];
    let mut peak_reserved = [0; 2];
    let mut completed = [0; 2];
    let mut pending = 0;
    for change in timeline.into_values() {
        match change {
            Change::Accepted => pending += 1,
            Change::Granted(runner) => {
                pending -= 1;
                reserved[runner] += 1;
            }
            Change::Running(runner) => running[runner] += 1,
            Change::Succeeded(runner) => {
                running[runner] -= 1;
                reserved[runner] -= 1;
                completed[runner] += 1;
            }
        }
        assert!(pending >= 0);
        peak_pending = peak_pending.max(pending);
        for (peak, count) in peak_running.iter_mut().zip(running) {
            assert!(count >= 0);
            *peak = (*peak).max(count);
        }
        for (peak, count) in peak_reserved.iter_mut().zip(reserved) {
            assert!(count >= 0);
            *peak = (*peak).max(count);
        }
        peak_active = peak_active.max(running.iter().filter(|&&jobs| jobs > 0).count());
    }
    assert_eq!(pending, 0);
    assert_eq!(running, [0, 0]);
    assert_eq!(reserved, [0, 0]);
    if mode == Mode::OneSlot {
        assert_eq!(peak_reserved, [1, 1], "each runner must hold only one slot");
        assert_eq!(peak_running, [1, 1], "one real attempt on each runner");
    }

    for sample in samples {
        report_sample(mode, repetition, sample);
    }
    println!(
        "BURST_REPORT {}",
        json!({
            "repetition": repetition,
            "mode": mode.name(),
            "runner_count": runners.len(),
            "runner_ids": runners.map(|runner| runner.to_string()),
            "jobs_with_successful_attempt": samples.len(),
            "completed_by_runner": completed,
            "drain_ms": last_success - first_accept,
            "accepted_to_granted_ms_p50_p95": percentiles(samples.iter().map(|s| s.granted.at_ms - s.accepted.at_ms).collect()),
            "granted_to_running_ms_p50_p95": percentiles(samples.iter().map(|s| s.running.at_ms - s.granted.at_ms).collect()),
            "peak_pending": peak_pending,
            "peak_running_attempts_by_runner": peak_running,
            "peak_reserved_attempts_by_runner": peak_reserved,
            "peak_active_runners": peak_active,
            "idle_runners_after_drain": running.len(),
            "stale_observations_refused": samples.iter().map(|s| s.stale_observations_refused).sum::<usize>(),
        })
    );
    Ok(())
}

#[expect(
    clippy::print_stdout,
    reason = "opt-in benchmark publishes JSON measurements"
)]
fn report_sample(mode: Mode, repetition: usize, sample: &Sample) {
    println!(
        "BURST_SAMPLE {}",
        json!({
            "repetition": repetition,
            "mode": mode.name(),
            "job": sample.job,
            "runner": sample.runner,
            "accepted": sample.accepted.json(),
            "granted": sample.granted.json(),
            "running": sample.running.json(),
            "succeeded": sample.succeeded.json(),
            "stale_observations_refused": sample.stale_observations_refused,
        })
    );
}

async fn burst(
    client: Arc<Client>,
    authority: NodeId,
    runners: [NodeId; 2],
    token: &Bearer,
    mode: Mode,
    repetition: usize,
) -> BurstResult<Vec<Sample>> {
    let ready = Arc::new(Barrier::new(JOBS));
    let mut submissions = JoinSet::new();
    for ordinal in 0..JOBS {
        let client = Arc::clone(&client);
        let ready = Arc::clone(&ready);
        submissions.spawn(async move {
            let name = format!("fixed-burst-{repetition}-{ordinal}");
            let key = OperationKey::parse(&format!("{}-{name}", mode.name()))?;
            let submit = Submit {
                goal: name,
                harness: HarnessKind::Codex,
                acceptance: Vec::new(),
                source: ManagedSource::Empty,
                policy: Some(ManagedPolicy {
                    secrets: Some(vec![SecretRefWire {
                        name: RUNNER_SECRET.into(),
                        attempt: "any".into(),
                        resource_kinds: vec!["node".into()],
                    }]),
                    ..ManagedPolicy::default()
                }),
            };
            ready.wait().await;
            let response = client.managed_submit(key, submit, |_| {}).await?;
            assert!(!response.replayed);
            Ok::<JobId, Box<dyn std::error::Error + Send + Sync>>(response.job.job)
        });
    }
    let mut jobs = BTreeSet::new();
    while let Some(result) = submissions.join_next().await {
        assert!(jobs.insert(result??), "two submissions returned one job");
    }
    assert_eq!(jobs.len(), JOBS);

    let mut observations = JoinSet::new();
    for job in jobs {
        let client = Arc::clone(&client);
        let token = token.clone();
        observations.spawn(async move { collect(&client, authority, &token, job, &runners).await });
    }
    let mut samples = Vec::with_capacity(JOBS);
    while let Some(result) = observations.join_next().await {
        samples.push(result??);
    }
    samples.sort_by(|a, b| a.job.cmp(&b.job));
    Ok(samples)
}

struct Pool {
    authority: Node,
    runners: [Node; 2],
    authority_id: NodeId,
    runner_ids: [NodeId; 2],
    client: Arc<Client>,
    token: Bearer,
}

impl Pool {
    async fn new() -> Fallible<Self> {
        let env = Env::new()?;
        env.install_fake_codex()?;
        let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
        let mut runners = [
            Node::new(&env, "runner-a", Wire::TcpTls)?,
            Node::new(&env, "runner-b", Wire::TcpTls)?,
        ];
        authority.start(None)?;
        for runner in &mut runners {
            runner.daemon_env(
                "FABRIC_SECRET_FIXED_BURST_RUNNER",
                OsString::from("fixture"),
            );
            runner.daemon_env("FAKE_CODEX_BURST_DELAY", OsString::from(TURN_SECONDS));
            runner.start(None)?;
            pair(runner, &authority)?;
            runner.ok(&["node", "ping", &authority.id])?;
        }
        let authority_id = authority.id.parse()?;
        let runner_ids = [runners[0].id.parse()?, runners[1].id.parse()?];
        let client = Arc::new(Client::new(authority.state().join("fabric.sock")));
        let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
        let minted = client
            .facade_mint(
                "fixed-burst".into(),
                JobScopeWire::Any(AnyWord::Any),
                ResourceScopeWire::Any(AnyWord::Any),
                now + 1_800_000,
                |_| {},
            )
            .await?;
        let token = Bearer::parse_hex(&minted.bearer)?;
        Ok(Self {
            authority,
            runners,
            authority_id,
            runner_ids,
            client,
            token,
        })
    }

    fn reopen(&mut self, mode: Mode) -> Fallible {
        self.authority.kill()?;
        let config = self.authority.state().join("authority.toml");
        match mode {
            Mode::Uncapped => {
                if let Err(err) = std::fs::remove_file(config)
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(err.into());
                }
            }
            Mode::OneSlot => {
                let mut file = std::fs::OpenOptions::new()
                    .create(true)
                    .truncate(true)
                    .write(true)
                    .mode(0o600)
                    .open(config)?;
                writeln!(file, "[runner_slots]")?;
                for runner in self.runner_ids {
                    writeln!(file, "\"{runner}\" = 1")?;
                }
            }
        }
        self.authority.start(None)?;
        assert_eq!(self.authority.id, self.authority_id.to_string());
        for runner in &self.runners {
            runner.ok(&["node", "ping", &self.authority.id])?;
        }
        Ok(())
    }

    async fn run(&self, mode: Mode, repetition: usize) -> Fallible {
        let samples = tokio::time::timeout(
            Duration::from_mins(2),
            burst(
                Arc::clone(&self.client),
                self.authority_id,
                self.runner_ids,
                &self.token,
                mode,
                repetition,
            ),
        )
        .await?
        .map_err(|err| -> Box<dyn std::error::Error> { err })?;
        assert_eq!(samples.len(), JOBS);
        report(mode, repetition, self.runner_ids, &samples)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in managed fixed runner burst baseline"]
async fn fixed_runner_burst() -> Fallible {
    let pool = Pool::new().await?;
    for repetition in 1..=REPETITIONS {
        pool.run(Mode::Uncapped, repetition).await?;
    }
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in managed fixed runner burst comparison"]
async fn fixed_runner_capacity_comparison() -> Fallible {
    let mut pool = Pool::new().await?;
    for repetition in 1..=REPETITIONS {
        let modes = if repetition % 2 == 0 {
            [Mode::OneSlot, Mode::Uncapped]
        } else {
            [Mode::Uncapped, Mode::OneSlot]
        };
        for mode in modes {
            pool.reopen(mode)?;
            pool.run(mode, repetition).await?;
        }
    }
    Ok(())
}

mod fleet;
