//! Primary task grants only, matching the execution column in ps.
//! Never retain full inspection reports or count a grant as a paid launch.
use std::collections::HashSet;

use fabric_client::api::{InspectReport, ManagedJob};
use fabric_core::id::NodeId;
use serde::Serialize;

#[derive(Serialize)]
pub(super) struct Usage {
    attempts: usize,
    retries: usize,
    assigned_runners: Option<usize>,
    attempt_running_ms: Option<u64>,
    authority_span_ms: Option<u64>,
    cost_usd: Option<u64>,
}

impl Usage {
    pub(super) fn lines(&self) -> [String; 2] {
        let ms = |value: Option<u64>| value.map_or_else(|| "unknown".into(), |v| format!("{v}ms"));
        let runners = self
            .assigned_runners
            .map_or_else(|| "unknown".into(), |v| v.to_string());
        [
            format!(
                "Primary attempts {}  retries {}  assigned runners {runners}",
                self.attempts, self.retries
            ),
            format!(
                "Elapsed {}  summed running time {}  cost unknown",
                ms(self.authority_span_ms),
                ms(self.attempt_running_ms)
            ),
        ]
    }
}

pub(super) struct Batch {
    attempts: usize,
    retries: usize,
    runners: Option<HashSet<NodeId>>,
    running: Option<u64>,
    span: Option<(u64, u64)>,
}

impl Batch {
    pub(super) fn new() -> Self {
        Self {
            attempts: 0,
            retries: 0,
            runners: Some(HashSet::new()),
            running: Some(0),
            span: Some((u64::MAX, 0)),
        }
    }

    pub(super) fn observe(
        &mut self,
        job: &ManagedJob,
        state: &str,
        report: Option<&InspectReport>,
        now: Option<u64>,
    ) {
        let mut records = report
            .into_iter()
            .flat_map(|r| &r.attempts)
            .filter(|r| r.task == job.primary_task);
        let created = report.and_then(|r| r.created_ms);
        let mut end = created;
        let mut count = 0_usize;
        for attempt in job.attempts.iter().filter(|a| a.task == job.primary_task) {
            count += 1;
            if let Some(node) = attempt.assigned_runner {
                if let Some(runners) = &mut self.runners {
                    runners.insert(node);
                }
            } else {
                self.runners = None;
            }
            // Both lists are in grant order. A missing or mismatched record
            // invalidates timing totals even when the narrow status is usable.
            let Some(record) = records.next().filter(|r| {
                r.attempt == attempt.attempt
                    && r.generation == attempt.generation.get()
                    && Some(r.node) == attempt.assigned_runner
                    && r.status == attempt.status
            }) else {
                self.running = None;
                end = None;
                continue;
            };
            let stop = match record.status.as_str() {
                "running" | "granted" if state == record.status && record.ended_ms.is_none() => now,
                _ => record.ended_ms,
            };
            end = end
                .filter(|previous| *previous <= record.granted_ms)
                .and_then(|_| stop.filter(|t| *t >= record.granted_ms));
            self.running = self.running.and_then(|total| {
                let start = record
                    .first_running_ms
                    .filter(|t| *t >= record.granted_ms)?;
                total.checked_add(stop?.checked_sub(start)?)
            });
        }
        self.attempts += count;
        self.retries += count.saturating_sub(1);
        if records.next().is_some() {
            self.running = None;
            end = None;
        }
        if matches!(state, "queued" | "parked") {
            end = end.and_then(|prev| now.filter(|t| *t >= prev));
        } else if count == 0 {
            end = None;
        }
        self.span = self
            .span
            .and_then(|(first, last)| Some((first.min(created?), last.max(end?))));
    }

    pub(super) fn finish(self) -> Usage {
        Usage {
            attempts: self.attempts,
            retries: self.retries,
            assigned_runners: self.runners.map(|nodes| nodes.len()),
            attempt_running_ms: self.running.filter(|_| self.attempts > 0),
            authority_span_ms: self.span.and_then(|(start, end)| end.checked_sub(start)),
            cost_usd: None,
        }
    }
}
