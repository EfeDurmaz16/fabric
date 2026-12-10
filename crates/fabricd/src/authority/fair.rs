//! Round robin by authenticated facade actor, with a separate owner queue.
//! Only a committed initial grant moves an actor behind waiting peers.

use std::collections::HashMap;

use fabric_core::managed::{CommandKind, ManagedState, OperationStatus, SourceBinding};
use fabric_journal::{CommitError, Journal};

use crate::facade::FACADE_KEY_PREFIX;

fn actor(key: &str) -> Option<&str> {
    key.strip_prefix(FACADE_KEY_PREFIX)?
        .split_once(':')
        .map(|(name, _)| name)
}

fn waiting(state: &ManagedState) -> bool {
    !matches!(state.job.source, SourceBinding::Repository { .. })
        && state.operations.first().is_some_and(|op| {
            op.kind == CommandKind::CreateJob && op.status == OperationStatus::Accepted
        })
}

/// Move a job together with its commands so a cancellation never jumps
/// ahead of its own create. Leave all other jobs at their original indices.
pub(super) fn order(journal: &Journal, jobs: &mut [ManagedState]) -> Result<(), CommitError> {
    if jobs.iter().filter(|job| waiting(job)).take(2).count() < 2 {
        return Ok(());
    }
    let sequences = journal.create_sequences()?;
    let mut queues = HashMap::new();
    for (index, job) in jobs.iter().enumerate() {
        let Some(create) = job.operations.first() else {
            continue;
        };
        let Some(seq) = sequences.get(&job.job.id) else {
            continue;
        };
        let (last, ready) = queues
            .entry(actor(create.key.as_str()))
            .or_insert((0, Vec::new()));
        if let Some(grant) = seq.grant {
            *last = (*last).max(grant);
        } else if waiting(job) {
            ready.push((seq.accepted, index));
        }
    }

    // A new arrival joins at the tail. A backlogged actor rejoins when
    // granted. A failed attempt to reserve a slot never consumes a turn.
    let mut turns = Vec::new();
    for (last, mut ready) in queues.into_values() {
        ready.sort_unstable();
        if let Some(&(first, _)) = ready.first() {
            let age = last.max(first);
            turns.extend(
                ready
                    .into_iter()
                    .enumerate()
                    .map(|(round, (_, index))| (round, age, index)),
            );
        }
    }
    turns.sort_unstable();
    let mut slots: Vec<_> = turns.iter().map(|&(_, _, index)| index).collect();
    slots.sort_unstable();
    let mut destinations: Vec<_> = (0..jobs.len()).collect();
    for ((_, _, from), &to) in turns.into_iter().zip(&slots) {
        destinations[from] = to;
    }
    for i in slots {
        while destinations[i] != i {
            let to = destinations[i];
            jobs.swap(i, to);
            destinations.swap(i, to);
        }
    }
    Ok(())
}
