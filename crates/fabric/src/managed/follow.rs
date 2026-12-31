//! Observe admitted jobs without reissuing placement or mutating their attempts.
use std::borrow::Cow;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use fabric_client::api::{
    ActivityKind, ExclusionWire, FirstActivity, Inspection, ManagedJob, ReceiptWire, RefusalKind,
    VerdictWire,
};
use fabric_client::{Client, ClientError};
use fabric_core::harness::HarnessKind;
use fabric_core::id::JobId;
use fabric_core::managed::launch::AgentActivity;
use fabric_core::managed::readiness::UsageLimit;
use fabric_core::time::iso_utc;
use serde::Serialize;
use serde_json::json;

use crate::{Refused, contract, next, write_lines};

mod rex;

const INITIAL: Duration = Duration::from_millis(250);
const MAX_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(super) struct Observation {
    pub(super) job: String,
    pub(super) state: &'static str,
    pub(super) job_state: String,
    attempt: Option<String>,
    pub(super) runner: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    diagnostic: Option<Diagnostic>,
    #[serde(skip_serializing_if = "Option::is_none")]
    first_activity: Option<FirstActivity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) activity: Option<AgentActivity>,
}

/// Only local, fixed text and typed exit codes leave the inspection boundary.
/// A runner can put arbitrary text (including secrets) in a blocked receipt.
#[derive(Debug, PartialEq, Eq, Serialize)]
struct Diagnostic {
    reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    exit_code: Option<i32>,
    hint: Cow<'static, str>,
}

impl Diagnostic {
    fn new(reason: &'static str, hint: impl Into<Cow<'static, str>>) -> Self {
        Self {
            reason,
            hint: hint.into(),
            exit_code: None,
        }
    }

    fn failed(harness: &HarnessKind, receipt: Option<&ReceiptWire>) -> Self {
        let codex = matches!(harness, HarnessKind::Codex);
        if let Some(r) = receipt
            && r.status == "blocked"
        {
            if codex && r.reason.as_deref() == Some("model_not_found") {
                return Self::new(
                    "model_not_found",
                    "Model unavailable. Check fabric doctor --model NAME on the runner. For direct goals retry with an available --model NAME.",
                );
            }
            // Only what the parsed reason names is shown, never its text.
            if let Some(limit) = r.reason.as_deref().and_then(UsageLimit::parse) {
                let resets = limit.until_ms.map_or_else(
                    || "It gave no reset time.".to_owned(),
                    |until| format!("The limit resets at {}.", iso_utc(until)),
                );
                return Self::new(
                    "agent_limit_reached",
                    format!(
                        "{} reached its usage limit on {}. {resets} Run the goal again after the reset, or connect a machine with quota left.",
                        limit.agent, limit.node
                    ),
                );
            }
            return Self::new(
                "harness_blocked",
                "Check the runner with fabric doctor and verify its workspace and harness installation.",
            );
        }
        let code = receipt
            .filter(|r| r.status == "exited" && !r.interrupted)
            .and_then(|r| r.exit);
        if code == Some(0) {
            return Self {
                reason: "attempt_failed_after_exit",
                exit_code: code,
                hint: "The process succeeded but the attempt failed. Check the final workspace checkpoint before retrying.".into(),
            };
        }
        let hint = if codex {
            "Check codex login status and fabric doctor --model NAME on the runner. For direct goals, check the runner supports Git-free snapshots and select an available --model NAME."
        } else {
            "Run fabric doctor on the runner and check its harness login and workspace."
        };
        Self {
            reason: if code.is_some() {
                "harness_exited"
            } else {
                "attempt_failed"
            },
            exit_code: code,
            hint: hint.into(),
        }
    }

    fn parked(inspection: &Inspection) -> Self {
        let reasons = inspection
            .placements
            .last()
            .filter(|p| p.chosen.is_none())
            .into_iter()
            .flat_map(|p| &p.candidates)
            .filter_map(|c| match &c.verdict {
                VerdictWire::Excluded { reasons } => Some(reasons),
                VerdictWire::Eligible { .. } => None,
            })
            .flatten();
        for reason in reasons {
            let key = match reason {
                ExclusionWire::Named(k) => k.as_str(),
                ExclusionWire::Detailed(m) if m.len() == 1 => {
                    m.keys().next().map_or("", String::as_str)
                }
                ExclusionWire::Detailed(_) => continue,
            };
            match key {
                "harness_missing" | "harness_version" => {
                    return Self::new(
                        "harness_unavailable",
                        "Check the harness installation and version with fabric doctor on the runner.",
                    );
                }
                "harness_signed_out" => {
                    return Self::new(
                        "agent_signed_out",
                        "The agent is installed on the runner and nobody is signed in to it. Sign in there, then run the goal again.",
                    );
                }
                "harness_limited" => {
                    let until = match reason {
                        ExclusionWire::Detailed(m) => m[key]["until_ms"].as_u64(),
                        ExclusionWire::Named(_) => None,
                    };
                    return Self::new(
                        "agent_limit_reached",
                        until.map_or_else(
                            || "The agent reached its usage limit on the runner. Run the goal again after the reset.".to_owned(),
                            |until| format!("The agent reached its usage limit on the runner, which tries it again at {}. Run the goal again after that.", iso_utc(until)),
                        ),
                    );
                }
                "runner_capacity" | "runner_resource" => {
                    return Self::new(
                        "capacity_unavailable",
                        "Wait for a slot or connect a runner with enough capacity.",
                    );
                }
                "unknown_price" => {
                    return Self::new(
                        "unknown_price",
                        "Configure a price for an eligible runner before using strict price routing.",
                    );
                }
                "disk" => {
                    return Self::new(
                        "insufficient_disk",
                        "Free disk space on the runner or connect a runner with more space.",
                    );
                }
                "unavailable" | "no_answer" => {
                    return Self::new(
                        "runner_unreachable",
                        "Check the worker daemon and verify connectivity with fabric connect NODE.",
                    );
                }
                _ => {}
            }
        }
        Self::new(
            "no_eligible_runner",
            "Check runner availability and job requirements with fabric managed placement-plan JOB.",
        )
    }
}

impl Observation {
    fn terminal(&self) -> bool {
        matches!(self.state, "succeeded" | "failed" | "cancelled")
    }

    // Never print the inspection itself. It can include private goals, commands,
    // provider locators and notes. Use only typed IDs and known state names.
    pub(super) fn read(id: JobId, inspection: &Inspection) -> Result<Self> {
        ensure!(id == inspection.job.job, "inspection returned another job");
        let mut row = Self::from_job(&inspection.job, Some(inspection.parked))?;
        if row.state == "parked" {
            row.diagnostic = Some(Diagnostic::parked(inspection));
        }
        Ok(row)
    }

    fn activity_notice(&self, previous: Option<&Self>) -> Option<String> {
        let event = self.first_activity?;
        if previous
            .is_some_and(|prev| prev.attempt == self.attempt && prev.first_activity.is_some())
        {
            return None;
        }
        let what = match event.kind {
            ActivityKind::AgentMessage => "agent message",
            ActivityKind::ToolStarted => "tool started",
            ActivityKind::ToolCompleted => "tool completed",
        };
        Some(format!(
            "first activity: {what}, {} ms after harness launch began",
            event.launch_elapsed_ms
        ))
    }

    fn permission_notice(&self, previous: Option<&Self>) -> Option<String> {
        let pending = self.activity.as_ref()?.permission.as_ref()?;
        if self.state != "running"
            || previous.is_some_and(|old| {
                old.attempt == self.attempt
                    && old.activity.as_ref().and_then(|a| a.permission.as_ref()) == Some(pending)
            })
        {
            return None;
        }
        Some(format!(
            "Permission requested ({}). Inspect with fabric managed inspect {} --json. Verify the action before allowing it.",
            pending.kind, self.job
        ))
    }

    fn print_changes(
        &self,
        index: usize,
        previous: Option<&Self>,
        compact: bool,
        run: &contract::Run,
    ) -> Result<()> {
        let id = display_id(&self.job, compact);
        if let Some(notice) = self.permission_notice(previous) {
            run.notes().print(&[format!("[{index}] {notice}")])?;
        }
        if let Some(notice) = self.activity_notice(previous) {
            run.notes().print(&[format!("[{index}] {id} {notice}")])?;
        }
        if previous.is_none_or(|prev| {
            prev.state != self.state || prev.attempt != self.attempt || prev.runner != self.runner
        }) {
            run.notes().print(&[progress(index, self, compact)])?;
        }
        if let Some(hint) = self.guidance() {
            run.notes().print(&[hint])?;
        }
        Ok(())
    }

    pub(super) fn guidance(&self) -> Option<String> {
        let diagnostic = self.diagnostic.as_ref()?;
        let exit = diagnostic
            .exit_code
            .map_or(String::new(), |code| format!("Exit {code}. "));
        Some(format!("{}  {exit}{}", self.job, diagnostic.hint))
    }

    pub(super) fn from_job(job: &ManagedJob, parked: Option<bool>) -> Result<Self> {
        let id = job.job;
        let primary = job.tasks.iter().find(|task| task.task == job.primary_task);
        let last = job
            .attempts
            .iter()
            .rev()
            .find(|a| a.task == job.primary_task);
        let state = match (job.state.as_str(), primary.map(|task| task.state.as_str())) {
            ("cancelled", _) | ("finished", Some("cancelled")) => "cancelled",
            ("finished", Some("succeeded")) => "succeeded",
            ("finished", Some("failed")) => "failed",

            ("active", Some("open")) => match last.map(|a| a.status.as_str()) {
                Some("succeeded") => "succeeded",
                Some("failed") => "failed",
                Some("cancelled") => "cancelled",
                _ if parked == Some(true) => "parked",
                None if parked.is_none() => "pending",
                Some("running") => "running",
                Some("granted") => "granted",
                Some("checkpointed") => "checkpointed",
                Some("lost") => "lost",
                Some("unknown") => "unknown",
                _ => "queued",
            },
            _ => bail!("unrecognized primary state for job {id}"),
        };
        // A task receipt can come from a previous attempt. The wire does
        // not identify its attempt, so never attribute it after a retry,
        // except a usage limit, which names the machine it was met on.
        let diagnostic = (state == "failed").then(|| {
            let mut attempts = job.attempts.iter().filter(|a| a.task == job.primary_task);
            let receipt = primary.and_then(|t| t.receipt.as_ref());
            let receipt = match (attempts.next(), attempts.next()) {
                (Some(a), None) if a.status == "failed" => receipt,
                _ => receipt.filter(|r| {
                    let limit = r.reason.as_deref().and_then(UsageLimit::parse);
                    limit.is_some_and(|l| last.and_then(|a| a.assigned_runner) == Some(l.node))
                }),
            };
            Diagnostic::failed(&job.harness, receipt)
        });
        Ok(Self {
            diagnostic,
            job: id.to_string(),
            state,
            job_state: job.state.clone(),
            attempt: last.map(|a| a.attempt.to_string()),
            first_activity: last.and_then(|a| a.first_activity),
            activity: last
                .and_then(|a| a.activity.clone())
                .filter(AgentActivity::valid),
            runner: last
                .and_then(|a| a.assigned_runner)
                .map(|id| id.to_string()),
        })
    }
}

const PARKED_GRACE: Duration = Duration::from_secs(2);

// A new job can be parked until the first scheduler tick. Keep inspecting it,
// but only announce a stall if it persists, even if its diagnostic is unchanged.
fn pending_placement(since: &mut Option<Instant>, state: &str, now: Instant) -> bool {
    if state != "parked" {
        *since = None;
        return false;
    }
    now.duration_since(*since.get_or_insert(now)) < PARKED_GRACE
}

fn display_id(id: &str, compact: bool) -> &str {
    if compact {
        // Job IDs begin with a timestamp. Show the random tail to distinguish siblings.
        &id[id.len().saturating_sub(8)..]
    } else {
        id
    }
}

fn progress(index: usize, next: &Observation, compact: bool) -> String {
    let id = display_id(&next.job, compact);
    if compact {
        let runner = next
            .runner
            .as_deref()
            .map_or(String::new(), |r| format!("  runner {r:.12}"));
        return format!("[{index}] {id}  {}{runner}", next.state);
    }
    let runner = next
        .runner
        .as_ref()
        .map_or(String::new(), |r| format!(" runner {r}"));
    format!("[{index}] {id} {}{runner}", next.state)
}

fn delay_after(delay: Duration, changed: bool) -> Duration {
    if changed {
        INITIAL
    } else {
        (delay * 2).min(MAX_DELAY)
    }
}

// A completion near the end of a burst warrants one early look. At most
// 4 + 3 + 2 + 1 additional inspections across the entire batch. An unchanged
// early look must never postpone the regular poll or double its backoff.
struct PollClock {
    delay: Duration,
    regular: Option<tokio::time::Instant>,
}

impl PollClock {
    fn new() -> Self {
        Self {
            delay: INITIAL,
            regular: None,
        }
    }

    fn next(
        &mut self,
        changed: bool,
        awaiting_activity: bool,
        finished: bool,
        remaining: usize,
    ) -> Duration {
        if let Some(at) = self.regular.take()
            && !changed
        {
            return at.saturating_duration_since(tokio::time::Instant::now());
        }
        self.delay = delay_after(self.delay, changed);
        if awaiting_activity {
            self.delay = self.delay.min(Duration::from_secs(1));
        }
        if finished && remaining <= 4 {
            self.regular = Some(tokio::time::Instant::now() + self.delay);
            return INITIAL / 2;
        }
        self.delay
    }
}

// Between two looks the node tells when one of the jobs changed, so an end
// shows at once instead of at the next poll. What is not in the journal,
// such as an agent's activity, does not end a wait: the poll clock stays
// the longest time between two looks. An older node gets plain polling.
struct Changes {
    asks: bool,
    seen: Option<u64>,
    /// When the running look began.
    woke: tokio::time::Instant,
    /// When the next regular look is due.
    until: tokio::time::Instant,
}

impl Changes {
    // Before the first look, so a change during that look is not missed.
    async fn start(client: &Client) -> Self {
        let (asks, seen) = match client.managed_wait(&[], None, 0).await {
            Ok(now) => (true, Some(now.changes)),
            Err(error) => (!matches!(error, ClientError::Unsupported { .. }), None),
        };
        let now = tokio::time::Instant::now();
        Self {
            asks,
            seen,
            woke: now,
            until: now,
        }
    }

    /// Whether the regular look is due.
    fn due(&self) -> bool {
        self.until <= tokio::time::Instant::now()
    }

    /// Rests after a look until one of the jobs that still run changed, at
    /// most until the next regular look, which `wait` sets anew.
    async fn rest(
        &mut self,
        client: &Client,
        ids: &[JobId],
        rows: &[Option<Observation>],
        wait: Option<Duration>,
    ) {
        let now = tokio::time::Instant::now();
        if let Some(wait) = wait {
            self.until = now + wait;
        }
        let open: Vec<JobId> = ids
            .iter()
            .zip(rows)
            .filter(|(_, row)| !row.as_ref().is_some_and(Observation::terminal))
            .map(|(id, _)| *id)
            .collect();
        let gap = now + rest_after(now - self.woke);
        tokio::time::sleep_until(self.until.min(gap)).await;
        self.before(client, &open, self.until).await;
        self.woke = tokio::time::Instant::now();
    }

    /// Whether a job changed before `until`. Returns at `until` otherwise.
    async fn before(
        &mut self,
        client: &Client,
        jobs: &[JobId],
        until: tokio::time::Instant,
    ) -> bool {
        while self.asks {
            let rest = until.saturating_duration_since(tokio::time::Instant::now());
            if rest.is_zero() {
                return false;
            }
            let ms = u32::try_from(rest.as_millis()).unwrap_or(u32::MAX).max(1);
            match client.managed_wait(jobs, self.seen, ms).await {
                Ok(now) => {
                    // Without a mark, what happened until now is unknown.
                    let changed = now.changed || self.seen.is_none();
                    self.seen = Some(now.changes);
                    if changed {
                        return true;
                    }
                    // The time is over, or the node has no place for us.
                    break;
                }
                Err(ClientError::Unsupported { .. }) => self.asks = false,
                // The node restarts. Its marks start anew, so the next
                // answer says that everything may have changed.
                Err(_) => tokio::time::sleep(INITIAL.min(rest)).await,
            }
        }
        tokio::time::sleep_until(until).await;
        false
    }
}

/// How long to rest after a look that took `look`: a follower spends at
/// most about a tenth of its time on reading, however often jobs change.
fn rest_after(look: Duration) -> Duration {
    (look * 10).max(Duration::from_millis(20))
}

/// Observe the latest primary attempt through exit. A lost attempt can be
/// replaced. A successful exit does not imply acceptance of its output.
pub(crate) async fn follow(
    client: &Client,
    jobs: &[String],
    run: &contract::Run,
) -> Result<ExitCode> {
    observe(client, jobs, run, None, None).await
}

pub(crate) async fn follow_batch(
    client: &Client,
    jobs: &[String],
    run: &contract::Run,
    batch: &str,
) -> Result<ExitCode> {
    // Only the two callers with an acknowledged local index can reconnect.
    let Some(mut reporter) = rex::Reporter::for_batch(run.modes, batch) else {
        return observe(client, jobs, run, Some(batch), None).await;
    };
    tokio::select! {
        result = observe(client, jobs, run, Some(batch), Some(&mut reporter)) => result,
        interrupted = tokio::signal::ctrl_c() => {
            interrupted?;
            reporter.interrupt();
            Ok(crate::signal_exit(rustix::process::Signal::INT.as_raw()))
        }
    }
}

fn identify(mut doc: serde_json::Value, batch: Option<&str>) -> serde_json::Value {
    if let Some(batch) = batch {
        doc["batch"] = json!(batch);
    }
    doc
}

/// Waits for one job without printing a document, noting each new state.
/// Returns the state it ended in. Without `every` it looks once, and `None`
/// means the job has not ended.
pub(super) async fn wait(
    client: &Client,
    job: &str,
    run: &contract::Run,
    every: Option<Duration>,
) -> Result<Option<&'static str>> {
    let id = job.parse::<JobId>()?;
    let mut row: Option<Observation> = None;
    let mut parked = None;
    loop {
        let inspection = client
            .managed_inspect(id, |_| {})
            .await
            .map_err(Refused::from_client)?;
        let next = Observation::read(id, &inspection)?;
        if next.terminal() {
            return Ok(Some(next.state));
        }
        let Some(every) = every else {
            return Ok(None);
        };
        if !pending_placement(&mut parked, next.state, Instant::now())
            && row.as_ref() != Some(&next)
        {
            next.print_changes(0, row.as_ref(), true, run)?;
            row = Some(next);
        }
        tokio::time::sleep(every).await;
    }
}

async fn observe(
    client: &Client,
    jobs: &[String],
    run: &contract::Run,
    batch: Option<&str>,
    mut reporter: Option<&mut rex::Reporter>,
) -> Result<ExitCode> {
    let ids = jobs
        .iter()
        .map(|id| id.parse::<JobId>())
        .collect::<Result<Vec<_>, _>>()?;
    let mut rows: Vec<Option<Observation>> = ids.iter().map(|_| None).collect();
    let mut clock = PollClock::new();
    let compact = run.modes.rich && run.modes.stdout_tty && !run.modes.debug && !run.modes.json;
    let mut parked_since = vec![None; ids.len()];
    let mut remaining = ids.len();
    let mut waits = Changes::start(client).await;
    while remaining > 0 {
        let previous = remaining;
        let mut changed = false;
        let mut awaiting_activity = false;
        // One request at a time, never a thousand simultaneous socket opens.
        for (index, (&id, row)) in ids.iter().zip(&mut rows).enumerate() {
            if row.as_ref().is_some_and(Observation::terminal) {
                continue;
            }
            let inspection = client.managed_inspect(id, |_| {}).await.map_err(|error| {
                let kind = match error {
                    ClientError::Refused(reason) => reason.kind(),
                    ClientError::ClosedBeforeWelcome { .. }
                    | ClientError::ClosedBeforeAnswer { .. }
                    | ClientError::NoDaemon { .. } => RefusalKind::Unreachable,
                    _ => RefusalKind::Failed,
                };
                let mut failure = Refused::local(
                    kind,
                    "fleet_follow_interrupted",
                    format!("Could not inspect {id}. Use fabric ps to reconnect."),
                );
                failure.data = Some(identify(
                    json!({"jobs": jobs, "job": id.to_string()}),
                    batch,
                ));
                failure
            })?;
            let next = Observation::read(id, &inspection)?;
            if compact && pending_placement(&mut parked_since[index], next.state, Instant::now()) {
                // Poll at the initial cadence during the short grace period.
                changed = true;
                *row = None;
                continue;
            }
            awaiting_activity |= next.state == "running"
                && next.first_activity.is_none()
                && inspection.job.harness == HarnessKind::Codex;
            if row.as_ref() == Some(&next) {
                continue;
            }
            changed = true;
            if next.terminal() {
                remaining -= 1;
            }
            next.print_changes(index, row.as_ref(), compact, run)?;
            *row = Some(next);
        }
        // Wait for every job to pass Observation::read's identity check.
        if changed && let Some(reporter) = reporter.as_deref_mut() {
            reporter.update(&rows, remaining);
        }
        if remaining > 0 {
            // Woken early with nothing new to show: the regular look stays
            // where it was, and its backoff does not grow.
            let wait = (changed || waits.due())
                .then(|| clock.next(changed, awaiting_activity, remaining < previous, remaining));
            waits.rest(client, &ids, &rows, wait).await;
        }
    }
    let outcomes: Vec<_> = rows.into_iter().flatten().collect();
    let count = |state| outcomes.iter().filter(|row| row.state == state).count();
    let succeeded = count("succeeded");
    let failed = count("failed");
    let cancelled = count("cancelled");
    let message = format!(
        "Execution: {succeeded} succeeded, {failed} failed, {cancelled} cancelled. Output acceptance is separate."
    );
    let doc = identify(
        json!({
            "jobs": jobs, "outcomes": outcomes, "succeeded": succeeded,
            "failed": failed, "cancelled": cancelled
        }),
        batch,
    );
    if failed + cancelled > 0 {
        let mut failure = Refused::local(RefusalKind::Failed, "fleet_incomplete", message);
        failure.data = Some(doc);
        return Err(failure.into());
    }
    if run.modes.json {
        next::print_document(run, doc, batch.map(next::compare).as_ref())?;
    } else {
        run.notes().print(&[message])?;
        if !compact || batch.is_none() {
            write_lines(&mut std::io::stdout().lock(), jobs)?;
        }
        if let Some(batch) = batch {
            next::note(run, &next::compare(&super::batch::shown(batch, run.modes)))?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabric_core::managed::{AttemptId, TaskId};

    fn inspection() -> Result<Inspection> {
        let primary = TaskId::from_bytes([1; 16]).to_string();
        let child = TaskId::from_bytes([2; 16]).to_string();
        Ok(serde_json::from_value(json!({
            "job": {
                "job": JobId::from_bytes([3; 16]).to_string(),
                "revision": "4", "generation": "2", "state": "active",
                "goal": "private", "harness": {"kind":"codex"}, "primary_task": primary,
                "tasks": [{"task": primary, "state": "open"}, {"task": child, "state":"failed"}],
                "attempts": [
                    {"attempt": AttemptId::from_bytes([1;16]).to_string(), "task": primary, "generation":"1", "status":"lost"},
                    {"attempt": AttemptId::from_bytes([2;16]).to_string(), "task": child, "generation":"2", "status":"failed"}
                ]
            }, "parked":false, "placements":[], "continuations":[], "notes":[],
            "provider_operations":[], "blockers":[], "residuals":[]
        }))?)
    }

    #[test]
    fn transient_placement_is_silent_but_a_stall_is_reported() {
        let now = Instant::now();
        let mut since = None;
        assert!(pending_placement(&mut since, "parked", now));
        assert!(pending_placement(&mut since, "parked", now + INITIAL));
        assert!(!pending_placement(&mut since, "parked", now + PARKED_GRACE));
        assert!(!pending_placement(
            &mut since,
            "running",
            now + PARKED_GRACE
        ));
        assert!(pending_placement(&mut since, "parked", now + PARKED_GRACE));
        assert!(!pending_placement(&mut since, "failed", now + PARKED_GRACE));
    }

    #[test]
    fn compact_progress_only_changes_presentation() -> Result<()> {
        let data = inspection()?;
        let mut row = Observation::read(data.job.job, &data)?;
        row.runner = Some("fab1abcdefghijklmnop".into());
        let full = progress(1, &row, false);
        let short = progress(1, &row, true);
        assert_eq!(
            full,
            format!("[1] {} lost runner fab1abcdefghijklmnop", row.job)
        );
        assert_eq!(
            short,
            format!("[1] {}  lost  runner fab1abcdefgh", &row.job[18..])
        );
        assert_eq!(
            serde_json::to_value(&row)?["runner"],
            "fab1abcdefghijklmnop"
        );
        Ok(())
    }

    #[test]
    fn first_activity_is_metadata_only_and_follows_the_latest_primary() -> Result<()> {
        let mut data = inspection()?;
        let id = data.job.job;
        data.job.attempts[0].status = "running".into();
        let before = Observation::read(id, &data)?;
        let event = FirstActivity {
            kind: ActivityKind::ToolStarted,
            launch_elapsed_ms: 23,
        };
        data.job.attempts[1].first_activity = Some(event);
        assert_eq!(Observation::read(id, &data)?, before);
        data.job.attempts[0].first_activity = Some(event);
        let during = Observation::read(id, &data)?;
        let notice = during.activity_notice(Some(&before)).unwrap();
        assert!(notice.contains("tool started, 23 ms"));
        assert!(!serde_json::to_string(&during)?.contains("private"));
        data.job.attempts[0].status = "succeeded".into();
        let after = Observation::read(id, &data)?;
        assert_eq!(after.activity_notice(Some(&during)), None);
        data.job.attempts[1].task = data.job.primary_task;
        let retry = Observation::read(id, &data)?;
        assert_eq!(retry.activity_notice(Some(&after)), Some(notice));
        data.job.attempts[1].first_activity = None;
        assert!(Observation::read(id, &data)?.first_activity.is_none());
        Ok(())
    }

    #[test]
    fn activity_tracks_the_latest_primary_in_listing_and_inspection() -> Result<()> {
        use fabric_core::managed::launch::{AgentPermission, AgentState};
        let mut data = inspection()?;
        let id = data.job.job;
        data.job.attempts[0].status = "running".into();
        let activity = AgentActivity {
            seq: 1,
            state: AgentState::WaitingForInput,
            ..AgentActivity::default()
        };
        data.job.attempts[0].activity = Some(activity);
        for row in [
            Observation::from_job(&data.job, None)?,
            Observation::read(id, &data)?,
        ] {
            let value = serde_json::to_value(row)?;
            assert_eq!(value["activity"]["state"], "waiting_for_input");
            assert_eq!(value["state"], "running");
            assert!(!value.to_string().contains("private"));
        }
        data.job.attempts[1].task = data.job.primary_task;
        let absent = |data: &Inspection| -> Result<()> {
            let value = serde_json::to_value(Observation::read(id, data)?)?;
            assert!(value.get("activity").is_none());
            Ok(())
        };
        absent(&data)?;
        data.job.attempts[1].activity = Some(AgentActivity {
            seq: 1,
            state: AgentState::WaitingForPermission,
            permission: Some(AgentPermission {
                request: "a".repeat(32),
                kind: "private".into(),
            }),
            ..AgentActivity::default()
        });
        absent(&data)
    }

    #[test]
    fn notify_once_per_permission_without_printing_a_nonce() -> Result<()> {
        use fabric_core::managed::launch::{AgentPermission, AgentState};
        let mut data = inspection()?;
        let id = data.job.job;
        data.job.attempts[0].status = "running".into();
        let waiting = |nonce: &str| AgentActivity {
            seq: 1,
            state: AgentState::WaitingForPermission,
            permission: Some(AgentPermission {
                request: nonce.repeat(32),
                kind: "read".into(),
            }),
            ..AgentActivity::default()
        };
        data.job.attempts[0].activity = Some(waiting("a"));
        let row = Observation::read(id, &data)?;
        let notice = row.permission_notice(None).unwrap();
        assert!(notice.contains(&format!("fabric managed inspect {id} --json")));
        assert!(!notice.contains(&"a".repeat(32)));
        assert!(row.permission_notice(Some(&row)).is_none());
        data.job.attempts[0].activity = Some(waiting("b"));
        assert_eq!(
            Observation::read(id, &data)?.permission_notice(Some(&row)),
            Some(notice)
        );
        Ok(())
    }

    #[test]
    fn only_latest_primary_counts() -> Result<()> {
        let mut data = inspection()?;
        let id = data.job.job;
        let lost = Observation::read(id, &data)?;
        assert_eq!(lost.state, "lost");
        assert!(!lost.terminal());
        assert!(!serde_json::to_string(&lost)?.contains("private"));
        data.parked = true;
        assert_eq!(Observation::read(id, &data)?.state, "parked");
        for state in ["succeeded", "failed", "cancelled"] {
            data.job.attempts[0].status = state.into();
            let result = Observation::read(id, &data)?;
            assert!(result.terminal());
            assert_eq!(result.state, state);
            assert_eq!(result.job_state, "active");
        }
        data.job.state = "finished".into();
        assert!(Observation::read(id, &data).is_err());
        for state in ["succeeded", "failed", "cancelled"] {
            data.job.tasks[0].state = state.into();
            let result = Observation::read(id, &data)?;
            assert!(result.terminal());
            assert_eq!(result.state, state);
        }
        assert!(Observation::read(JobId::from_bytes([4; 16]), &data).is_err());
        Ok(())
    }

    #[test]
    fn failure_hints_never_copy_private_text_or_assign_old_exits() -> Result<()> {
        let mut data = inspection()?;
        let id = data.job.job;
        data.job.attempts[0].status = "failed".into();
        data.job.tasks[0].receipt = Some(serde_json::from_value(json!({
            "status":"blocked","interrupted":false,"reason":"model_not_found: private-key"
        }))?);
        let row = Observation::read(id, &data)?;
        assert!(!row.guidance().unwrap().contains("private"));
        assert!(!serde_json::to_string(&row)?.contains("private"));
        assert_eq!(row.diagnostic.unwrap().reason, "harness_blocked");
        data.job.tasks[0].receipt.as_mut().unwrap().reason = Some("model_not_found".into());
        let row = Observation::read(id, &data)?;
        assert!(
            row.guidance()
                .unwrap()
                .contains("fabric doctor --model NAME")
        );
        assert_eq!(row.diagnostic.unwrap().reason, "model_not_found");

        let node = fabric_core::id::NodeId::from_bytes([7; 32]);
        let limit = format!("usage limit: codex on {node} until 2026-12-27T10:00:00.000Z");
        data.job.tasks[0].receipt.as_mut().unwrap().reason = Some(limit.clone());
        let row = Observation::read(id, &data)?;
        let hint = row.guidance().unwrap();
        assert!(hint.contains(&format!("codex reached its usage limit on {node}")));
        assert!(hint.contains("resets at 2026-12-27T10:00:00.000Z"));
        assert_eq!(row.diagnostic.unwrap().reason, "agent_limit_reached");
        data.job.tasks[0].receipt.as_mut().unwrap().reason = Some(format!("{limit} private"));
        let row = Observation::read(id, &data)?;
        assert!(!serde_json::to_string(&row)?.contains("private"));
        assert_eq!(row.diagnostic.unwrap().reason, "harness_blocked");

        data.job.tasks[0].receipt = Some(serde_json::from_value(json!({
            "status":"exited","exit":1,"interrupted":false
        }))?);
        let row = Observation::read(id, &data)?;
        assert!(row.guidance().unwrap().contains("Exit 1."));
        assert_eq!(row.diagnostic.unwrap().reason, "harness_exited");
        data.job.tasks[0].receipt.as_mut().unwrap().exit = Some(0);
        assert_eq!(
            Observation::read(id, &data)?.diagnostic.unwrap().reason,
            "attempt_failed_after_exit"
        );

        data.job.attempts[1].task = data.job.primary_task;
        let row = Observation::read(id, &data)?;
        assert_eq!(row.diagnostic.unwrap().exit_code, None);
        // After a retry only a limit on the last attempt's machine is its own.
        data.job.attempts[1].status = "failed".into();
        for (receipt, expected) in [
            (
                json!({"status":"blocked","interrupted":false,"reason":limit}),
                "agent_limit_reached",
            ),
            (
                json!({"status":"exited","exit":1,"interrupted":false}),
                "attempt_failed",
            ),
        ] {
            data.job.tasks[0].receipt = Some(serde_json::from_value(receipt)?);
            data.job.attempts[1].assigned_runner = Some(node);
            let row = Observation::read(id, &data)?;
            assert_eq!(row.diagnostic.unwrap().reason, expected);
            data.job.attempts[1].assigned_runner = None;
            let row = Observation::read(id, &data)?;
            assert_eq!(row.diagnostic.unwrap().reason, "attempt_failed");
        }
        data.job.attempts[1].status = "succeeded".into();
        assert!(Observation::read(id, &data)?.diagnostic.is_none());
        Ok(())
    }

    #[test]
    fn parked_guidance_uses_known_categories_only() -> Result<()> {
        let mut data = inspection()?;
        data.parked = true;
        data.placements.push(serde_json::from_value(json!({
            "seq":"1", "kind":"initial", "chosen":null, "candidates":[{
                "node":fabric_core::id::NodeId::from_bytes([7;32]).to_string(),
                "verdict":{"excluded":{"reasons":[{"secret":{"name":"private"}},{"harness_missing":{"harness":"private"}}]}}
            }]
        }))?);
        let row = Observation::read(data.job.job, &data)?;
        assert_eq!(row.state, "parked");
        assert!(!serde_json::to_string(&row)?.contains("private"));
        assert_eq!(row.diagnostic.unwrap().reason, "harness_unavailable");
        for (reason, expected, words) in [
            (
                json!({"harness_signed_out":{"harness":"private"}}),
                "agent_signed_out",
                "Sign in",
            ),
            (
                json!({"harness_limited":{"harness":"private","until_ms":1_798_365_600_000_u64}}),
                "agent_limit_reached",
                "2026-12-27T10:00:00.000Z",
            ),
            (
                json!({"harness_limited":"private"}),
                "agent_limit_reached",
                "after the reset",
            ),
        ] {
            let VerdictWire::Excluded { reasons } = &mut data.placements[0].candidates[0].verdict
            else {
                anyhow::bail!("the fixture is excluded");
            };
            *reasons = vec![serde_json::from_value(reason)?];
            let row = Observation::read(data.job.job, &data)?;
            assert!(row.guidance().unwrap().contains(words));
            assert!(!serde_json::to_string(&row)?.contains("private"));
            assert_eq!(row.diagnostic.unwrap().reason, expected);
        }
        Ok(())
    }

    #[test]
    fn batch_identifier_is_only_added_when_supplied() {
        let old = json!({"jobs": []});
        assert_eq!(identify(old.clone(), None), old);
        assert_eq!(
            identify(old, Some("abc")),
            json!({"jobs": [], "batch": "abc"})
        );
    }

    #[test]
    fn early_recheck_requires_new_completions_and_a_small_tail() {
        let mut clock = PollClock::new();
        assert_eq!(clock.next(true, false, true, 5), INITIAL);
        assert_eq!(clock.next(true, false, true, 4), INITIAL / 2);
        assert!(clock.next(false, false, false, 4) <= INITIAL);
        assert_eq!(clock.next(false, false, false, 4), INITIAL * 2);
        assert_eq!(clock.next(true, false, false, 1), INITIAL);
    }

    #[test]
    fn unchanged_polls_back_off_until_progress() {
        let mut delay = INITIAL;
        for _ in 0..20 {
            delay = delay_after(delay, false);
        }
        assert_eq!(delay, MAX_DELAY);
        assert_eq!(delay_after(delay, true), INITIAL);
    }

    /// The node's directory, a client of it, and the requests it read.
    type Scripted = (
        tempfile::TempDir,
        Client,
        tokio::task::JoinHandle<Vec<Option<serde_json::Value>>>,
    );

    /// A node that answers each connection by the next of `script`: the ops
    /// it lists, and the reply to the request, or none to drop the client.
    /// Returns the requests it read.
    fn scripted(script: Vec<(Vec<&'static str>, Option<serde_json::Value>)>) -> Result<Scripted> {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let socket = dir.path().join("fabric.sock");
        let listener = tokio::net::UnixListener::bind(&socket)?;
        let served = tokio::spawn(async move {
            let mut read = Vec::new();
            for (ops, reply) in script {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _: Option<serde_json::Value> =
                    fabric_client::frame::read(&mut stream).await.unwrap();
                let welcome = json!({
                    "type": "welcome", "api": fabric_client::api::API_VERSION,
                    "node": fabric_core::id::NodeId::from_bytes([7; 32]).to_string(),
                    "node_version": "0.1.0", "capabilities": ops
                });
                fabric_client::frame::write(&mut stream, &welcome)
                    .await
                    .unwrap();
                read.push(
                    fabric_client::frame::read(&mut stream)
                        .await
                        .unwrap_or(None),
                );
                if let Some(reply) = reply {
                    let answer = json!({"type": "done", "reply": reply});
                    fabric_client::frame::write(&mut stream, &answer)
                        .await
                        .unwrap();
                }
            }
            read
        });
        Ok((dir, Client::new(socket), served))
    }

    fn waited(mark: &str, changed: bool) -> serde_json::Value {
        json!({"kind": "managed_wait", "changes": mark, "changed": changed})
    }

    const WAITS: &str = "managed_wait";

    #[tokio::test]
    async fn an_older_node_is_polled_and_never_asked_to_wait() -> Result<()> {
        let (_dir, client, served) = scripted(vec![(vec!["managed_inspect"], None)])?;
        let mut changes = Changes::start(&client).await;
        assert!(!changes.asks);
        assert_eq!(served.await?, [None], "no request was sent");
        // The socket is gone: a second question would fail and retry.
        let from = tokio::time::Instant::now();
        let until = from + Duration::from_millis(60);
        assert!(!changes.before(&client, &[], until).await);
        assert!(from.elapsed() >= Duration::from_millis(60));
        Ok(())
    }

    #[tokio::test]
    async fn a_wait_passes_the_mark_from_before_the_look_and_a_restart_ends_it() -> Result<()> {
        let (_dir, client, served) = scripted(vec![
            (vec![WAITS], Some(waited("7", false))),
            // The node goes away during the wait and comes back.
            (vec![WAITS], None),
            (vec![WAITS], Some(waited("90", true))),
        ])?;
        let job = JobId::from_bytes([3; 16]);
        let mut changes = Changes::start(&client).await;
        let from = tokio::time::Instant::now();
        let until = from + Duration::from_secs(20);
        assert!(changes.before(&client, &[job], until).await);
        assert!(from.elapsed() < Duration::from_secs(5));
        assert_eq!(changes.seen, Some(90));
        let read = served.await?;
        for request in &read[1..] {
            let request = request.as_ref().unwrap();
            assert_eq!(request["seen"], "7");
            assert_eq!(request["jobs"], json!([job.to_string()]));
        }
        Ok(())
    }

    #[tokio::test]
    async fn without_a_place_the_follower_keeps_its_polling_interval() -> Result<()> {
        let (_dir, client, served) = scripted(vec![
            (vec![WAITS], Some(waited("7", false))),
            (vec![WAITS], Some(waited("8", false))),
        ])?;
        let mut changes = Changes::start(&client).await;
        let from = tokio::time::Instant::now();
        let until = from + Duration::from_millis(300);
        assert!(!changes.before(&client, &[], until).await);
        assert!(from.elapsed() >= Duration::from_millis(300));
        assert_eq!(served.await?.len(), 2, "asked once, not in a loop");
        Ok(())
    }
}
