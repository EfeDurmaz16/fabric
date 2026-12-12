//! Read a fleet without admitting new work or disclosing job instructions.
use std::process::ExitCode;

use anyhow::{Result, ensure};
use fabric_client::{Client, api::ManagedJob};
use fabric_core::harness::HarnessKind;
use serde::Serialize;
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
}

impl Row {
    fn new(job: &ManagedJob, observation: Observation) -> Self {
        // Display for ACP includes arbitrary command arguments.
        let harness = match job.harness {
            HarnessKind::Acp { .. } => "acp".into(),
            _ => job.harness.to_string(),
        };
        Self {
            harness,
            observation,
        }
    }

    fn line(&self, compact: bool) -> String {
        let row = &self.observation;
        // Keep the complete job ID for inspection. Only the human overview
        // abbreviates node IDs. Pairing must always use the complete identity.
        let runner = row.runner.as_deref().unwrap_or("-");
        let short;
        let display = if compact && runner.len() > 13 {
            short = format!("{runner:.11}..");
            &short
        } else {
            runner
        };
        format!(
            "{}  {:<12}  {:<12}  {:<9}  {}",
            row.job, self.harness, row.state, row.job_state, display
        )
    }
}

pub(crate) async fn run(client: &Client, args: Args, run: &contract::Run) -> Result<ExitCode> {
    let mut rows = Vec::new();
    let mut left_out = 0;
    if let Some(batch) = &args.batch {
        let jobs = super::fleet::batch_jobs(batch)?;
        if args.watch {
            return follow::follow_batch(client, &jobs, run, batch).await;
        }
        // A batch may outlive the list window. Inspect its exact IDs in
        // manifest order even if newer jobs have displaced them in the list.
        for job in &jobs {
            let id = job.parse()?;
            let inspection = client
                .managed_inspect(id, |_| {})
                .await
                .map_err(Refused::from_client)?;
            rows.push(Row::new(
                &inspection.job,
                Observation::read(id, &inspection)?,
            ));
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
    }

    if run.modes.json {
        let ids: Vec<_> = rows.iter().map(|row| &row.observation.job).collect();
        let mut doc = json!({"jobs":ids, "outcomes":rows, "left_out":left_out});
        if let Some(batch) = args.batch {
            doc["batch"] = json!(batch);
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
            let mut lines = vec![
                "JOB                         HARNESS       EXECUTION     JOB STATE  RUNNER"
                    .to_owned(),
            ];
            lines.extend(rows.iter().map(|row| row.line(run.modes.stdout_tty)));
            Notes::Stdout.print(&lines)?;
            for hint in rows.iter().filter_map(|row| row.observation.guidance()) {
                run.notes().print(&[hint])?;
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabric_core::id::JobId;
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
