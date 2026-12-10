//! Local projection of the authority's timestamps. Only typed ids and
//! numbers leave this module. Never include an inspection in this output.

use anyhow::Result;
use fabric_client::api::InspectReport;
use serde_json::json;

use crate::contract;

/// Do not turn a missing observation or a backwards clock step into a fast run.
fn elapsed(start: Option<u64>, end: Option<u64>) -> Option<u64> {
    end?.checked_sub(start?)
}

fn display(ms: Option<u64>) -> String {
    ms.map_or_else(|| "?".to_owned(), |n| format!("{n}ms"))
}

pub(super) fn print(run: &contract::Run, report: &InspectReport) -> Result<()> {
    let job = report.inspection.job.job;
    let mut lines = vec![format!(
        "job {job} (authority observations, ? = unavailable)"
    )];
    let mut attempts = Vec::new();
    for (a, generation) in report.attempts.iter().zip(&report.generations) {
        anyhow::ensure!(
            a.attempt == generation.attempt && a.generation == generation.generation,
            "inspect returned inconsistent generations"
        );
        let granted = Some(a.granted_ms);
        let queue = elapsed(report.created_ms.filter(|_| a.generation == 1), granted);
        let gap = elapsed(a.previous_end_ms, granted);
        let placement = elapsed(a.requested_ms, granted);
        let start = elapsed(granted, a.first_running_ms);
        let execution = elapsed(a.first_running_ms, a.ended_ms);
        let recovery = elapsed(
            a.requested_ms
                .filter(|_| generation.granted_by_kind == "recover"),
            a.first_running_ms,
        );
        lines.push(format!(
            "generation {}  {}  request to grant {}  grant to running {}  running to end {}{}",
            a.generation,
            if a.generation == 1 {
                format!("queue {}", display(queue))
            } else {
                format!("gap {}", display(gap))
            },
            display(placement),
            display(start),
            display(execution),
            if generation.granted_by_kind == "recover" {
                format!("  recovery {}", display(recovery))
            } else {
                String::new()
            }
        ));
        attempts.push(json!({
            "attempt": a.attempt.to_string(), "generation": a.generation,
            "requested_ms": a.requested_ms, "granted_ms": a.granted_ms,
            "first_running_ms": a.first_running_ms, "ended_ms": a.ended_ms,
            "queue_ms": queue, "previous_end_to_grant_ms": gap,
            "request_to_grant_ms": placement, "grant_to_running_ms": start,
            "running_to_end_ms": execution, "recover_to_running_ms": recovery,
        }));
    }
    anyhow::ensure!(
        report.attempts.len() == report.generations.len(),
        "inspect returned inconsistent generation count"
    );
    if attempts.is_empty() {
        lines.push("no grant recorded".to_owned());
    }
    let mut providers = Vec::new();
    for p in &report.provider_times {
        let interval = elapsed(Some(p.dispatched_ms), Some(p.updated_ms));
        lines.push(format!(
            "generation {}  bridge {}  dispatch to last update {}",
            p.generation,
            p.operation,
            display(interval)
        ));
        providers.push(json!({
            "operation": p.operation.to_string(), "generation": p.generation,
            "dispatched_ms": p.dispatched_ms, "updated_ms": p.updated_ms,
            "dispatch_to_update_ms": interval,
        }));
    }
    if run.modes.json {
        contract::print_document(
            run.modes,
            &json!({"timings": {
                "schema": 1, "job": job.to_string(), "created_ms": report.created_ms,
                "attempts": attempts, "provider_operations": providers,
            }}),
        )
    } else {
        crate::Notes::Stdout.print(&lines)
    }
}

#[cfg(test)]
mod tests {
    use super::elapsed;

    #[test]
    fn unavailable_and_reversed_intervals_are_not_zero() {
        assert_eq!(elapsed(None, Some(7)), None);
        assert_eq!(elapsed(Some(7), None), None);
        assert_eq!(elapsed(Some(7), Some(6)), None);
        assert_eq!(elapsed(Some(7), Some(7)), Some(0));
        assert_eq!(elapsed(Some(7), Some(17)), Some(10));
    }
}
