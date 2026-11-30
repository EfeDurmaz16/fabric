//! An opt-in baseline for a burst of managed jobs across a fixed local fleet.
//! All timestamps come from the authority's journal. There is no runner
//! capacity admission on this path, so accepted-to-granted is observational.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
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
    Granted,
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
    runners: &[NodeId; 2],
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
fn report(repetition: usize, samples: &[Sample]) {
    let mut timeline = BTreeMap::new();
    for sample in samples {
        for (seq, change) in [
            (sample.accepted.seq, Change::Accepted),
            (sample.granted.seq, Change::Granted),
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
    let mut pending = 0;
    for change in timeline.into_values() {
        match change {
            Change::Accepted => pending += 1,
            Change::Granted => pending -= 1,
            Change::Running(runner) => running[runner] += 1,
            Change::Succeeded(runner) => running[runner] -= 1,
        }
        assert!(pending >= 0);
        peak_pending = peak_pending.max(pending);
        for (peak, count) in peak_running.iter_mut().zip(running) {
            assert!(count >= 0);
            *peak = (*peak).max(count);
        }
        peak_active = peak_active.max(running.iter().filter(|&&jobs| jobs > 0).count());
    }
    assert_eq!(pending, 0);
    assert_eq!(running, [0, 0]);

    for sample in samples {
        println!(
            "BURST_SAMPLE {}",
            json!({
                "repetition": repetition,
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
    println!(
        "BURST_REPORT {}",
        json!({
            "repetition": repetition,
            "runner_count": 2,
            "jobs_with_successful_attempt": samples.len(),
            "accepted_to_granted_ms_p50_p95": percentiles(samples.iter().map(|s| s.granted.at_ms - s.accepted.at_ms).collect()),
            "granted_to_running_ms_p50_p95": percentiles(samples.iter().map(|s| s.running.at_ms - s.granted.at_ms).collect()),
            "peak_pending": peak_pending,
            "peak_running_attempts_by_runner": peak_running,
            "peak_active_runners": peak_active,
            "idle_runners_after_drain": running.len(),
            "stale_observations_refused": samples.iter().map(|s| s.stale_observations_refused).sum::<usize>(),
        })
    );
}

async fn burst(
    client: Arc<Client>,
    authority: NodeId,
    runners: [NodeId; 2],
    token: &Bearer,
    repetition: usize,
) -> BurstResult<Vec<Sample>> {
    let ready = Arc::new(Barrier::new(JOBS));
    let mut submissions = JoinSet::new();
    for ordinal in 0..JOBS {
        let client = Arc::clone(&client);
        let ready = Arc::clone(&ready);
        submissions.spawn(async move {
            let name = format!("fixed-burst-{repetition}-{ordinal}");
            let key = OperationKey::parse(&name)?;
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

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "opt-in managed fixed runner burst baseline"]
async fn fixed_runner_burst() -> Fallible {
    let env = Env::new()?;
    env.install_fake_codex()?;
    let mut authority = Node::new(&env, "authority", Wire::TcpTls)?;
    let mut a = Node::new(&env, "runner-a", Wire::TcpTls)?;
    let mut b = Node::new(&env, "runner-b", Wire::TcpTls)?;
    authority.start(None)?;
    for runner in [&mut a, &mut b] {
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
    let runners = [a.id.parse()?, b.id.parse()?];
    let client = Arc::new(Client::new(authority.state().join("fabric.sock")));
    let now = u64::try_from(SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis())?;
    let minted = client
        .facade_mint(
            "fixed-burst".into(),
            JobScopeWire::Any(AnyWord::Any),
            ResourceScopeWire::Any(AnyWord::Any),
            now + 600_000,
            |_| {},
        )
        .await?;
    let token = Bearer::parse_hex(&minted.bearer)?;
    for repetition in 1..=REPETITIONS {
        let samples = tokio::time::timeout(
            Duration::from_mins(1),
            burst(
                Arc::clone(&client),
                authority_id,
                runners,
                &token,
                repetition,
            ),
        )
        .await?
        .map_err(|err| -> Box<dyn std::error::Error> { err })?;
        assert_eq!(samples.len(), JOBS);
        report(repetition, &samples);
    }
    Ok(())
}
