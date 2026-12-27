//! The agents that still run on this machine after their node ended.
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use crate::executor::LaunchRecord;
use crate::local::{self, HarnessRecord, Liveness, LocalError};
use crate::paths::StateDir;

/// The process ids of the agents a node of `state` launched that still run.
/// An agent outlives a node that was killed, so no node does not mean no job
/// at work.
///
/// # Errors
///
/// When a record does not read; a caller must not take that for none.
pub async fn agents_at_work(state: &StateDir) -> Result<Vec<NonZeroU32>, LocalError> {
    let mut pids = Vec::new();
    for attempt in entries(&state.root().join("runs").join("records"))? {
        for path in entries(&attempt)? {
            if path.extension().is_some_and(|ext| ext == "json")
                && let Some(record) = local::read::<LaunchRecord>(&path)?
                && let Some(pid) = record.group().await
            {
                pids.push(pid);
            }
        }
    }
    for job in entries(&state.jobs())?.iter().filter(|job| job.is_dir()) {
        if let Some(record) = local::read::<HarnessRecord>(&job.join("harness"))?
            && record.liveness().await != Liveness::Gone
        {
            pids.push(record.pid);
        }
    }
    Ok(pids)
}

/// What is in `dir`, nothing when there is no such directory.
fn entries(dir: &Path) -> Result<Vec<PathBuf>, LocalError> {
    let failed = |source: std::io::Error| LocalError::Io {
        path: dir.to_owned(),
        source,
    };
    match std::fs::read_dir(dir) {
        Ok(found) => found
            .map(|entry| entry.map(|entry| entry.path()).map_err(failed))
            .collect(),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(Vec::new())
        }
        Err(e) => Err(failed(e)),
    }
}
