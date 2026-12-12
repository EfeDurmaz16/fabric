//! Observe admitted jobs without reissuing placement or mutating their attempts.
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use fabric_client::api::{Inspection, ManagedJob, RefusalKind};
use fabric_client::{Client, ClientError};
use fabric_core::id::JobId;
use serde::Serialize;
use serde_json::json;

use crate::{Refused, contract, write_lines};

const INITIAL: Duration = Duration::from_millis(250);
const MAX_DELAY: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq, Serialize)]
pub(super) struct Observation {
    pub(super) job: String,
    pub(super) state: &'static str,
    pub(super) job_state: String,
    attempt: Option<String>,
    pub(super) runner: Option<String>,
}

impl Observation {
    fn terminal(&self) -> bool {
        matches!(self.state, "succeeded" | "failed" | "cancelled")
    }

    // Never print the inspection itself. It can include private goals, commands,
    // provider locators and notes. Use only typed IDs and known state names.
    pub(super) fn read(id: JobId, inspection: &Inspection) -> Result<Self> {
        ensure!(id == inspection.job.job, "inspection returned another job");
        Self::from_job(&inspection.job, Some(inspection.parked))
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
        Ok(Self {
            job: id.to_string(),
            state,
            job_state: job.state.clone(),
            attempt: last.map(|a| a.attempt.to_string()),
            runner: last
                .and_then(|a| a.assigned_runner)
                .map(|id| id.to_string()),
        })
    }
}

fn delay_after(delay: Duration, changed: bool) -> Duration {
    if changed {
        INITIAL
    } else {
        (delay * 2).min(MAX_DELAY)
    }
}

/// Observe the latest primary attempt through exit. A lost attempt can be
/// replaced. A successful exit does not imply acceptance of its output.
pub(crate) async fn follow(
    client: &Client,
    jobs: &[String],
    run: &contract::Run,
) -> Result<ExitCode> {
    observe(client, jobs, run, None).await
}

pub(crate) async fn follow_batch(
    client: &Client,
    jobs: &[String],
    run: &contract::Run,
    batch: &str,
) -> Result<ExitCode> {
    observe(client, jobs, run, Some(batch)).await
}

fn identify(mut doc: serde_json::Value, batch: Option<&str>) -> serde_json::Value {
    if let Some(batch) = batch {
        doc["batch"] = json!(batch);
    }
    doc
}

async fn observe(
    client: &Client,
    jobs: &[String],
    run: &contract::Run,
    batch: Option<&str>,
) -> Result<ExitCode> {
    let ids = jobs
        .iter()
        .map(|id| id.parse::<JobId>())
        .collect::<Result<Vec<_>, _>>()?;
    let mut rows: Vec<Option<Observation>> = ids.iter().map(|_| None).collect();
    let mut delay = INITIAL;
    let mut remaining = ids.len();
    while remaining > 0 {
        let mut changed = false;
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
            if row.as_ref() == Some(&next) {
                continue;
            }
            changed = true;
            if next.terminal() {
                remaining -= 1;
            }
            let runner = next
                .runner
                .as_ref()
                .map_or(String::new(), |r| format!(" runner {r}"));
            run.notes()
                .print(&[format!("[{index}] {id} {}{runner}", next.state)])?;
            *row = Some(next);
        }
        if remaining > 0 {
            delay = delay_after(delay, changed);
            tokio::time::sleep(delay).await;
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
        contract::print_document(run.modes, &doc)?;
    } else {
        run.notes().print(&[message])?;
        write_lines(&mut std::io::stdout().lock(), jobs)?;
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
    fn batch_identifier_is_only_added_when_supplied() {
        let old = json!({"jobs": []});
        assert_eq!(identify(old.clone(), None), old);
        assert_eq!(
            identify(old, Some("abc")),
            json!({"jobs": [], "batch": "abc"})
        );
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
}
