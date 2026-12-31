//! Read a fleet without admitting new work or disclosing job instructions.
mod usage;

use std::collections::BTreeSet;
use std::path::Path;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, ensure};
use fabric_client::{
    Client,
    api::{AttemptRecord, InspectReport, ManagedJob, VerdictWire},
};
use fabric_core::harness::HarnessKind;
use fabric_core::id::{ChunkId, JobId, NodeId};
use fabric_core::managed::OperationId;
use fabric_net::names::{Named, Names};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::follow::{self, Observation};
use crate::{Notes, Refused, contract};

#[derive(Debug, clap::Args)]
pub(crate) struct Args {
    /// Local batch ID. Omit to list this authority's managed jobs.
    batch: Option<String>,
    /// Follow the selected jobs until their primary attempts exit.
    #[arg(long)]
    watch: bool,
}

#[derive(Serialize)]
struct Row {
    harness: String,
    #[serde(flatten)]
    observation: Observation,
    /// What people here call the runner; the id stays the identity.
    #[serde(skip_serializing_if = "Option::is_none")]
    runner_name: Option<String>,
    #[serde(flatten)]
    details: Option<Details>,
}

#[derive(Default, Serialize)]
struct Details {
    queue_ms: Option<u64>,
    active_ms: Option<u64>,
    route_reason: Option<&'static str>,
    cleanup: Option<&'static str>,
    // Routing prices are estimates. Inspect does not carry a provider bill.
    cost_usd: Option<u64>,
}

// Read only the identifiers needed to join an owner-local lease to a grant.
// A start receipt spends the allowance even if the VM never came up.
#[derive(Deserialize)]
struct Lease {
    job: JobId,
    operation: OperationId,
    batch: Option<ChunkId>,
}

#[derive(Deserialize)]
struct Start {
    node: NodeId,
    intent: Lease,
}

fn receipt(path: &Path) -> Option<Vec<u8>> {
    let metadata = path.symlink_metadata().ok()?;
    (metadata.is_file() && metadata.len() <= 4096).then(|| std::fs::read(path).ok())?
}

fn grant_reason(report: &InspectReport, attempt: &AttemptRecord) -> Option<&'static str> {
    let decision = report.inspection.placements.last()?;
    // Placement rows have no attempt ID. Do not reuse the initial choice
    // for a later attempt or attribute a child's newer choice to its parent.
    if decision.chosen != Some(attempt.node)
        || (decision.kind == "initial" && attempt.generation != 1)
        || report.inspection.job.attempts.last()?.attempt != attempt.attempt
    {
        return None;
    }
    let mut eligible = decision
        .candidates
        .iter()
        .filter(|candidate| matches!(candidate.verdict, VerdictWire::Eligible { .. }));
    if eligible.next()?.node != attempt.node {
        return None;
    }
    Some(match decision.kind.as_str() {
        "failover" => "Replacement after runner loss",
        "taken_over" => "Started again by the machine that took over",
        "planned_handoff" => "Planned handoff",
        "initial" if eligible.next().is_none() => "Only eligible runner",
        "initial" => "Highest ranked eligible runner",
        _ => return None,
    })
}

impl Details {
    fn read(
        report: &InspectReport,
        state: &str,
        now: Option<u64>,
        leases: &Path,
        start: Option<&Start>,
    ) -> Self {
        let job = &report.inspection.job;
        let mut primary = job.attempts.iter().filter(|a| a.task == job.primary_task);
        let first = primary.next();
        let last = primary.next_back().or(first);
        let record = |a: &fabric_client::api::ManagedAttempt| {
            report.attempts.iter().find(|r| {
                r.task == a.task
                    && r.attempt == a.attempt
                    && r.generation == a.generation.get()
                    && Some(r.node) == a.assigned_runner
            })
        };
        let queue_end = match first {
            Some(first) => record(first).map(|r| r.granted_ms),
            None if matches!(state, "queued" | "parked") => now,
            None => None,
        };
        let current = last.and_then(record);
        let active_ms = current.and_then(|r| {
            let running = r.first_running_ms.filter(|ms| *ms >= r.granted_ms)?;
            let end = if state == "running" { now } else { r.ended_ms };
            end?.checked_sub(running)
        });
        let mut details = Self {
            queue_ms: queue_end.and_then(|end| end.checked_sub(report.created_ms?)),
            active_ms,
            route_reason: current.and_then(|r| grant_reason(report, r)),
            ..Self::default()
        };

        if let Some(start) = start.filter(|s| s.intent.job == job.job) {
            if current
                .is_some_and(|r| r.node == start.node && r.granted_by == start.intent.operation)
            {
                details.route_reason = Some(if state == "parked" {
                    "Capsule start allowance spent"
                } else {
                    "No slot on existing runners. Used approved Capsule capacity."
                });
            } else if first.is_none() {
                details.route_reason = Some("Capsule start reserved. No grant recorded.");
            }
            details.cleanup = Some(cleanup_label(released(leases, start.node, job.job)));
        } else if let Some(r) = current {
            // Fixed Capsule routes have no automatic start receipt.
            let released = released(leases, r.node, job.job);
            let lease = receipt(&leases.join(r.node.to_string()))
                .and_then(|data| serde_json::from_slice::<Lease>(&data).ok());
            if released || lease.is_some_and(|l| l.job == job.job && l.operation == r.granted_by) {
                details.cleanup = Some(cleanup_label(released));
                details.route_reason = Some("Granted a Capsule worker lease");
            }
        }
        details
    }
}

fn released(leases: &Path, node: NodeId, job: JobId) -> bool {
    receipt(&leases.join(format!("{node}.{job}.released"))).as_deref() == Some(b"released\n")
}

fn cleanup_label(released: bool) -> &'static str {
    if released {
        "Released"
    } else {
        "Release unconfirmed"
    }
}

/// `text` in the 13 columns the runner has.
fn fit(text: &str) -> String {
    if text.len() > 13 {
        format!("{text:.11}..")
    } else {
        text.to_owned()
    }
}

/// Names the runners, and says in words which node each name is. In a
/// terminal the column has no room for both.
fn name_runners(rows: &mut [Row], names: &[Named]) -> Vec<String> {
    let mut shown = BTreeSet::new();
    for row in rows {
        let runner = row.observation.runner.as_ref();
        let known = names
            .iter()
            .find(|one| Some(&one.node.to_string()) == runner);
        if let Some(one) = known {
            row.runner_name = Some(one.name.to_string());
            shown.insert(crate::names::label(Some(one.name.as_str()), one.node));
        }
    }
    shown.into_iter().collect()
}

fn table(rows: &[Row], runners: &[String], terminal: bool) -> Vec<String> {
    let mut lines = vec![
        "JOB                         HARNESS       EXECUTION     JOB STATE  RUNNER".to_owned(),
    ];
    if terminal {
        lines.extend(rows.iter().map(|row| row.compact(rows)));
        if !runners.is_empty() {
            lines.push(format!("Runners: {}", runners.join(", ")));
        }
    } else {
        lines.extend(rows.iter().map(|row| row.line(false)));
    }
    lines
}

impl Row {
    /// The line in a terminal. A name that does not tell its runner from
    /// another one of `rows` gives way to the id.
    fn compact(&self, rows: &[Row]) -> String {
        let shown = self.runner_name.as_deref().map(fit);
        let unclear = shown.is_some()
            && rows.iter().any(|row| {
                row.observation.runner != self.observation.runner
                    && row.runner_name.as_deref().map(fit) == shown
            });
        if unclear {
            return self.row_line(true, None);
        }
        self.line(true)
    }

    fn new(job: &ManagedJob, observation: Observation) -> Self {
        // Display for ACP includes arbitrary command arguments.
        let harness = match job.harness {
            HarnessKind::Acp { .. } => "acp".into(),
            _ => job.harness.to_string(),
        };
        Self {
            harness,
            observation,
            runner_name: None,
            details: None,
        }
    }

    fn line(&self, compact: bool) -> String {
        self.row_line(compact, self.runner_name.as_deref())
    }

    fn row_line(&self, compact: bool, name: Option<&str>) -> String {
        let row = &self.observation;
        // Keep the complete job ID for inspection. Only the human overview
        // abbreviates node IDs. Pairing must always use the complete identity.
        let runner = row.runner.as_deref().unwrap_or("-");
        let display = match name {
            Some(name) if compact => fit(name),
            Some(name) => format!("{runner}  {name}"),
            None if compact => fit(runner),
            None => runner.to_owned(),
        };
        format!(
            "{}  {:<12}  {:<12}  {:<9}  {}",
            row.job, self.harness, row.state, row.job_state, display
        )
    }
}

pub(crate) async fn run(client: &Client, mut args: Args, run: &contract::Run) -> Result<ExitCode> {
    args.batch = args
        .batch
        .as_deref()
        .map(super::batch::resolve_id)
        .transpose()?;
    let mut rows = Vec::new();
    let mut left_out = 0;
    let mut usage = usage::Batch::new();
    let mut backup = None;
    if let Some(batch) = &args.batch {
        let jobs = super::fleet::batch_jobs(batch)?;
        if args.watch {
            return follow::follow_batch(client, &jobs, run, batch).await;
        }
        // A batch may outlive the list window. Inspect its exact IDs in
        // manifest order even if newer jobs have displaced them in the list.
        let leases = crate::state_dir(&crate::home()?)?
            .root()
            .join("capsule-pool.leases");
        let batch_id = batch.parse::<ChunkId>()?;
        let start = receipt(&leases.join(format!("{batch_id}.start")))
            .and_then(|data| serde_json::from_slice::<Start>(&data).ok())
            .filter(|s| s.intent.batch == Some(batch_id));
        for job in &jobs {
            let id = job.parse()?;
            // One authority snapshot per job. Older nodes and oversized
            // reports can still serve the narrower status projection.
            if let Ok(report) = client.inspect(id, None).await {
                let observation = Observation::read(id, &report.inspection)?;
                let job = &report.inspection.job;
                let mut row = Row::new(job, observation);
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .and_then(|v| u64::try_from(v.as_millis()).ok());
                usage.observe(job, row.observation.state, Some(&report), now);
                row.details = run.modes.json.then(|| {
                    Details::read(&report, row.observation.state, now, &leases, start.as_ref())
                });
                rows.push(row);
                continue;
            }
            let inspection = client
                .managed_inspect(id, |_| {})
                .await
                .map_err(Refused::from_client)?;
            let observation = Observation::read(id, &inspection)?;
            usage.observe(&inspection.job, observation.state, None, None);
            rows.push(Row::new(&inspection.job, observation));
        }
    } else {
        let listing = client
            .managed_list(|_| {})
            .await
            .map_err(Refused::from_client)?;
        left_out = listing.left_out;
        if args.watch {
            ensure!(
                left_out == 0,
                "{left_out} older jobs omitted. Select a batch to watch."
            );
            let ids: Vec<_> = listing.jobs.iter().map(|job| job.job.to_string()).collect();
            return follow::follow(client, &ids, run).await;
        }
        for job in &listing.jobs {
            rows.push(Row::new(job, Observation::from_job(job, None)?));
        }
        backup = crate::backup::line(client, run).await?;
    }

    let state = crate::state_dir(&crate::home()?)?;
    let runners = name_runners(&mut rows, &Names::of(state.root()).all());
    if run.modes.json {
        let ids: Vec<_> = rows.iter().map(|row| &row.observation.job).collect();
        let mut doc = json!({"jobs":ids, "outcomes":rows, "left_out":left_out});
        if let Some(batch) = args.batch {
            doc["batch"] = json!(batch);
            doc["usage"] = json!(usage.finish());
        }
        contract::print_document(run.modes, &doc)?;
    } else {
        if left_out > 0 {
            run.notes().print(&[format!(
                "{left_out} older jobs omitted. Select a batch for exact results."
            )])?;
        }
        if rows.is_empty() {
            Notes::Stdout.print(&["No managed jobs."])?;
        } else {
            let mut lines = table(&rows, &runners, run.modes.stdout_tty);
            if args.batch.is_some() {
                lines.extend(usage.finish().lines());
            }
            Notes::Stdout.print(&lines)?;
            for hint in rows.iter().filter_map(|row| row.observation.guidance()) {
                run.notes().print(&[hint])?;
            }
        }
        run.notes().print(backup.as_slice())?;
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabric_core::managed::{AttemptId, TaskId};

    fn job() -> Result<ManagedJob> {
        let primary = TaskId::from_bytes([1; 16]).to_string();
        Ok(serde_json::from_value(json!({
            "job": JobId::from_bytes([2;16]).to_string(),
            "revision": "4", "generation": "1", "state":"active",
            "goal":"private goal", "primary_task": primary,
            "harness":{"kind":"acp", "program":"private-agent", "args":["private-token"]},
            "tasks":[{"task":primary,"state":"open"}], "attempts":[]
        }))?)
    }

    fn report() -> Result<InspectReport> {
        let mut job = job()?;
        let node = NodeId::from_bytes([7; 32]).to_string();
        let attempt = AttemptId::from_bytes([3; 16]).to_string();
        let task = job.primary_task.to_string();
        job.attempts.push(serde_json::from_value(json!({
            "attempt":attempt,"task":task,"generation":"1","status":"running","assigned_runner":node
        }))?);
        Ok(serde_json::from_value(json!({
            "schema":1,"created_ms":10,"job":job,"parked":false,
            "placements":[{"seq":"1","kind":"initial","chosen":node,
                "candidates":[{"node":node,"verdict":{"eligible":{"rank":[{"private":"secret"}]}}}]}],
            "continuations":[],"notes":[],"provider_operations":[],"blockers":[],"residuals":[],
            "attempts":[{"attempt":attempt,"task":task,"generation":1,"status":"running",
                "node":node,"granted_by":OperationId::from_bytes([4;16]).to_string(),
                "granted_ms":20,"first_running_ms":35}],
            "generations":[],"operations":[],"evidence":[]
        }))?)
    }

    #[test]
    fn batch_usage_counts_retries_and_separates_parallel_time_from_elapsed() -> Result<()> {
        let mut batch = usage::Batch::new();
        let mut first = report()?;
        first.inspection.job.attempts[0].status = "lost".into();
        first.attempts[0].status = "lost".into();
        first.attempts[0].ended_ms = Some(55);
        let mut retry = first.inspection.job.attempts[0].clone();
        retry.attempt = AttemptId::from_bytes([8; 16]);
        retry.generation = "2".parse()?;
        retry.status = "succeeded".into();
        let mut record = first.attempts[0].clone();
        record.attempt = retry.attempt;
        record.generation = 2;
        record.status.clone_from(&retry.status);
        record.granted_ms = 60;
        record.first_running_ms = Some(70);
        record.ended_ms = Some(100);
        first.inspection.job.attempts.push(retry);
        first.attempts.push(record);
        batch.observe(&first.inspection.job, "succeeded", Some(&first), Some(150));

        let mut second = report()?;
        second.inspection.job.job = JobId::from_bytes([9; 16]);
        second.created_ms = Some(15);
        second.attempts[0].node = NodeId::from_bytes([6; 32]);
        second.inspection.job.attempts[0].assigned_runner = Some(second.attempts[0].node);
        let mut child = second.inspection.job.attempts[0].clone();
        child.task = TaskId::from_bytes([5; 16]);
        second.inspection.job.attempts.push(child);
        batch.observe(&second.inspection.job, "running", Some(&second), Some(110));
        let summary = batch.finish();
        assert_eq!(
            summary.lines()[1],
            "Elapsed 100ms  summed running time 125ms  cost unknown"
        );
        assert_eq!(
            serde_json::to_value(summary)?,
            json!({
                "attempts":3,"retries":1,"assigned_runners":2,"authority_span_ms":100,
                "attempt_running_ms":125,"cost_usd":null
            })
        );
        Ok(())
    }

    #[test]
    fn batch_usage_never_substitutes_partial_or_stale_measurements() -> Result<()> {
        let good = report()?;
        let mut other = report()?;
        other.inspection.job.job = JobId::from_bytes([9; 16]);
        let summary = |r: &InspectReport, narrow: bool| {
            let mut batch = usage::Batch::new();
            batch.observe(&good.inspection.job, "running", Some(&good), Some(70));
            batch.observe(
                &r.inspection.job,
                "running",
                (!narrow).then_some(r),
                Some(70),
            );
            serde_json::to_value(batch.finish())
        };
        other.attempts[0].first_running_ms = None;
        let missing = summary(&other, false)?;
        assert!(missing["attempt_running_ms"].is_null());
        assert_eq!(missing["authority_span_ms"], 60);
        other.attempts[0].first_running_ms = Some(80);
        assert!(summary(&other, false)?["attempt_running_ms"].is_null());
        other.attempts[0].generation += 1;
        assert!(summary(&other, false)?["authority_span_ms"].is_null());
        other.inspection.job.attempts[0].assigned_runner = None;
        let narrow = summary(&other, true)?;
        assert_eq!(narrow["attempts"], 2);
        for key in [
            "assigned_runners",
            "attempt_running_ms",
            "authority_span_ms",
            "cost_usd",
        ] {
            assert_eq!(narrow.get(key), Some(&serde_json::Value::Null));
        }
        Ok(())
    }

    #[test]
    fn queue_and_running_intervals_survive_a_later_read() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let read =
            |r: &InspectReport, state, now| Details::read(r, state, Some(now), dir.path(), None);
        let mut report = report()?;
        let running = read(&report, "running", 40);
        assert_eq!(running.route_reason, Some("Only eligible runner"));
        assert_eq!(running.queue_ms, Some(10));
        assert_eq!(running.active_ms, Some(5));
        assert!(running.cleanup.is_none() && running.cost_usd.is_none());
        assert!(!serde_json::to_string(&running)?.contains("private"));
        assert_eq!(read(&report, "running", 30).active_ms, None);
        assert_eq!(read(&report, "succeeded", 500).active_ms, None);
        report.attempts[0].ended_ms = Some(70);
        assert_eq!(read(&report, "succeeded", 500).active_ms, Some(35));
        report.attempts[0].generation += 1;
        let stale = read(&report, "running", 500);
        assert!(
            stale.queue_ms.is_none() && stale.active_ms.is_none() && stale.route_reason.is_none()
        );
        report.inspection.job.attempts.clear();
        report.attempts.clear();
        assert_eq!(read(&report, "queued", 50).queue_ms, Some(40));
        assert_eq!(read(&report, "cancelled", 50).queue_ms, None);
        assert_eq!(read(&report, "parked", 5).queue_ms, None);
        Ok(())
    }

    #[test]
    fn retry_keeps_original_queue_and_drops_previous_run_time() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut report = report()?;
        let job = &mut report.inspection.job;
        let mut second = job.attempts[0].clone();
        second.attempt = AttemptId::from_bytes([8; 16]);
        second.generation = "2".parse()?;
        job.attempts.push(second.clone());
        let mut record = report.attempts[0].clone();
        record.attempt = second.attempt;
        record.generation = 2;
        record.granted_ms = 50;
        record.first_running_ms = None;
        report.attempts.push(record);
        let details = Details::read(&report, "granted", Some(70), dir.path(), None);
        assert_eq!(details.queue_ms, Some(10));
        assert!(details.active_ms.is_none() && details.route_reason.is_none());
        Ok(())
    }

    #[test]
    fn reservations_and_job_scoped_release_are_separate_from_grants() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut report = report()?;
        let job = report.inspection.job.job;
        let node = report.attempts[0].node;
        let mut start: Start = serde_json::from_value(json!({
            "node":node,"intent":{"job":job,"operation":report.attempts[0].granted_by,
                "batch":ChunkId::of(b"batch"),"closed":false}
        }))?;
        let read = |r: &InspectReport, s: &Start| {
            Details::read(r, "running", Some(50), dir.path(), Some(s))
        };
        let granted = read(&report, &start);
        assert!(granted.route_reason.unwrap().contains("approved Capsule"));
        assert_eq!(granted.cleanup, Some("Release unconfirmed"));
        let path = dir.path().join(format!("{node}.{job}.released"));
        std::fs::write(&path, b"")?;
        assert_eq!(read(&report, &start).cleanup, Some("Release unconfirmed"));
        std::fs::write(path, b"released\n")?;
        assert_eq!(read(&report, &start).cleanup, Some("Released"));
        report.inspection.job.attempts.clear();
        report.attempts.clear();
        assert!(
            read(&report, &start)
                .route_reason
                .unwrap()
                .contains("No grant")
        );
        start.intent.job = JobId::from_bytes([5; 16]);
        assert!(read(&report, &start).cleanup.is_none());
        Ok(())
    }

    #[test]
    fn pending_summary_does_not_disclose_instructions_or_arguments() -> Result<()> {
        let job = job()?;
        let row = Row::new(&job, Observation::from_job(&job, None)?);
        assert_eq!(row.observation.state, "pending");
        assert_eq!(row.harness, "acp");
        assert!(!row.line(true).contains("private"));
        assert!(!serde_json::to_string(&row)?.contains("private"));
        Ok(())
    }

    #[test]
    fn terminal_output_fits_eighty_columns_without_losing_the_job_id() -> Result<()> {
        let job = job()?;
        let mut row = Row::new(&job, Observation::from_job(&job, None)?);
        let id = "fab1".to_owned() + &"a".repeat(52);
        row.observation.runner = Some(id.clone());
        let line = row.line(true);
        assert_eq!(line.len(), 80);
        assert!(line.starts_with(&job.job.to_string()));
        assert!(line.ends_with(".."));
        assert!(row.line(false).ends_with(&id));
        assert_eq!(serde_json::to_value(row)?["runner"], id);
        Ok(())
    }

    #[test]
    fn a_runner_is_shown_by_a_name_that_tells_it_apart() -> Result<()> {
        let job = job()?;
        let machine = |b: u8, name: &str| -> Result<Named> {
            Ok(Named {
                node: NodeId::from_bytes([b; 32]),
                name: name.parse()?,
                own: false,
                chosen: false,
                joined_ms: None,
            })
        };
        let names = [
            machine(1, "mac-mini")?,
            machine(2, "laptop")?,
            machine(3, "laptop")?,
        ];
        let mut rows = Vec::new();
        for b in [1, 2, 3, 4] {
            let mut row = Row::new(&job, Observation::from_job(&job, None)?);
            row.observation.runner = Some(NodeId::from_bytes([b; 32]).to_string());
            rows.push(row);
        }
        assert_eq!(name_runners(&mut rows, &names).len(), 3);
        let lines: Vec<_> = rows.iter().map(|row| row.compact(&rows)).collect();
        assert!(lines[0].ends_with("mac-mini"), "{lines:?}");
        for (row, line) in rows.iter().zip(&lines).skip(1) {
            let id = row.observation.runner.as_deref().unwrap_or_default();
            assert!(line.ends_with(&fit(id)) && line.len() == 80, "{line}");
        }
        let doc = serde_json::to_value(&rows[1])?;
        assert_eq!(doc["runner_name"], "laptop");
        assert_eq!(doc["runner"], names[1].node.to_string());
        Ok(())
    }

    #[test]
    fn successful_attempt_is_not_automatic_acceptance() -> Result<()> {
        let mut job = job()?;
        job.attempts.push(serde_json::from_value(json!({
            "attempt": AttemptId::from_bytes([3;16]).to_string(),
            "task":job.primary_task.to_string(), "generation":"1", "status":"succeeded"
        }))?);
        let row = Row::new(&job, Observation::from_job(&job, None)?);
        let value = serde_json::to_value(row)?;
        assert_eq!(value["state"], "succeeded");
        assert_eq!(value["job_state"], "active");
        assert_eq!(value["job"], job.job.to_string());
        Ok(())
    }
}
