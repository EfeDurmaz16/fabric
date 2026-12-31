//! `fabric stop`: the node ends itself, and what it leaves running is ended after it.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use fabric_client::api::Stopping;
use tokio::sync::Notify;

use crate::error::NodeError;
use crate::executor::Executor;
use crate::local::Liveness;
use crate::node::{Node, take_lock};
use crate::paths::StateDir;

/// A client's wish that the node stop.
#[derive(Debug, Default)]
pub(crate) struct Stop {
    asked: AtomicBool,
    /// Woken once the client that asked has its answer.
    answered: Notify,
}

/// How many jobs run on a node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Running(pub(crate) u64);

impl Running {
    pub(crate) fn text(self) -> String {
        match self.0 {
            1 => "1 job runs".to_owned(),
            n => format!("{n} jobs run"),
        }
    }
}

impl Node {
    /// Answers, and has `control` stop the node once the answer is written.
    pub(crate) async fn node_stop(self: &Arc<Self>, force: bool) -> Result<Stopping, NodeError> {
        let running = self.running_jobs().await?;
        if running.0 > 0 && !force {
            return Err(NodeError::JobsRunning(running));
        }
        self.stop.asked.store(true, Ordering::Release);
        Ok(Stopping {
            node: self.id,
            jobs: running.0,
        })
    }

    /// Ends the wait in `stop_requested`, if a client asked for a stop.
    pub(crate) fn stop_if_asked(&self) {
        if self.stop.asked.load(Ordering::Acquire) {
            self.stop.answered.notify_one();
        }
    }

    /// Returns once a client asked this node to stop and has its answer.
    pub async fn stop_requested(&self) {
        self.stop.answered.notified().await;
    }

    /// The managed attempts this node runs, for any authority, and the
    /// standalone jobs whose agent runs in a terminal here. A job another
    /// command holds is at work too.
    async fn running_jobs(&self) -> Result<Running, NodeError> {
        let (tokens, open) = self.runner.running().await;
        let attempts: BTreeSet<_> = tokens
            .into_iter()
            .map(|token| token.attempt)
            .chain(open)
            .collect();
        let jobs: Vec<_> = self.jobs.lock().await.values().cloned().collect();
        let mut count = attempts.len();
        for job in jobs {
            let Ok(job) = job.try_lock() else {
                count += 1;
                continue;
            };
            let record = job.harness_record()?;
            drop(job);
            if let Some(record) = record
                && record.liveness().await != Liveness::Gone
            {
                count += 1;
            }
        }
        Ok(Running(u64::try_from(count).unwrap_or(u64::MAX)))
    }
}

/// What a stopped node left in its state directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Left {
    /// Agents that still ran and were ended.
    pub ended: usize,
    /// Jobs that wait for the next start.
    pub unfinished: u64,
}

/// Waits until no node holds `state`, then ends the agents the last one
/// left running, as its next start would have. Agents outlive their node,
/// so without this they would work on unseen until then.
///
/// # Errors
///
/// When another node holds `state` after `wait`, or its records do not read.
pub async fn clean_up_after_stop(state: &StateDir, wait: Duration) -> Result<Left, NodeError> {
    let (root, path) = (state.root().to_owned(), state.lock());
    let _lock = tokio::task::spawn_blocking(move || take_lock(&root, &path, wait))
        .await
        .map_err(|e| NodeError::Task(e.to_string()))??;
    crate::tunnel::end_left_ssh(state).await;
    let records = records(state.root());
    let ended = Executor::recover(&records, fabric_core::managed::DrainBudget::default())
        .await
        .map_err(|e| NodeError::Task(e.to_string()))?
        .len();
    let unfinished = crate::unfinished_jobs(state).map_err(|e| NodeError::Task(e.to_string()))?;
    Ok(Left { ended, unfinished })
}

/// Where the runner records what it launched.
pub(crate) fn records(root: &Path) -> std::path::PathBuf {
    root.join("runs").join("records")
}
