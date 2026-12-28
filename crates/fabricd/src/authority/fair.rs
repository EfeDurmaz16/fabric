//! Round robin by authenticated facade actor, with a separate owner queue.
//! Only a committed initial grant moves an actor behind waiting peers.

use std::collections::HashMap;

use fabric_core::managed::launch::direct_fleet_batch;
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
/// `jobs` needs only the waiting ones: the turns an actor already took
/// come from the journal, which also has them for jobs that ended.
pub(super) fn order(journal: &Journal, jobs: &mut [ManagedState]) -> Result<(), CommitError> {
    if jobs.iter().filter(|job| waiting(job)).take(2).count() < 2 {
        return Ok(());
    }
    let sequences = journal.create_sequences()?;
    let mut queues = HashMap::<_, (u64, Vec<_>)>::new();
    for seq in sequences.values() {
        if let Some(grant) = seq.grant {
            let (last, _) = queues.entry(actor(&seq.key)).or_default();
            *last = (*last).max(grant);
        }
    }
    for (index, job) in jobs.iter().enumerate().filter(|(_, job)| waiting(job)) {
        if let Some(seq) = sequences.get(&job.job.id)
            && seq.grant.is_none()
        {
            let (_, ready) = queues.entry(actor(&seq.key)).or_default();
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
    permute(jobs, &mut destinations);
    Ok(())
}

/// Prioritize tight requirements only within a fixed window of eight
/// sibling keys. A moving window would let a stream of new pinned creates
/// keep passing the same flexible job after every grant or restart.
/// Preserve actor turns and never cross a direct owner batch boundary.
pub(super) fn restricted_first(jobs: &mut [ManagedState]) {
    const WINDOW: usize = 8;
    let mut batches = HashMap::new();
    for (index, job) in jobs.iter().enumerate().filter(|(_, job)| waiting(job)) {
        let key = job.operations[0].key.as_str();
        if let Some(batch) = direct_fleet_batch(key)
            && let Some((_, ordinal)) = key.rsplit_once(':')
            && let Ok(ordinal) = ordinal.parse::<usize>()
        {
            let policy = &job.job.policy.placement;
            let priority = (
                job.automatic_placement().is_some(),
                policy.pin.is_none(),
                policy.platform.is_none(),
            );
            batches
                .entry((batch, ordinal / WINDOW))
                .or_insert_with(Vec::new)
                .push((priority, index));
        }
    }
    let mut destinations = Vec::new();
    for mut siblings in batches.into_values() {
        if siblings.is_sorted() {
            continue;
        }
        if destinations.is_empty() {
            destinations.extend(0..jobs.len());
        }
        let slots = siblings.clone();
        siblings.sort_unstable();
        for ((_, from), (_, to)) in siblings.into_iter().zip(slots) {
            destinations[from] = to;
        }
    }
    permute(jobs, &mut destinations);
}

fn permute(jobs: &mut [ManagedState], destinations: &mut [usize]) {
    for i in 0..destinations.len() {
        while destinations[i] != i {
            let to = destinations[i];
            jobs.swap(i, to);
            destinations.swap(i, to);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::fixture::{REMOTE, World};
    use fabric_core::id::ChunkId;
    use fabric_core::snapshot::Platform;

    #[tokio::test]
    async fn fixed_windows_preserve_actor_positions_even_after_a_grant() {
        let world = World::new();
        let key = |i| format!("direct-fleet-v1:{}:{i}", ChunkId::of(b"slots"));
        let free = world.created(&key(0)).await;
        let facade = world.created("facade:b:job").await;
        let platform = world.created(&key(1)).await;
        let pin = world.created_on(&key(7), Some(REMOTE)).await;
        let late = world.created_on(&key(8), Some(REMOTE)).await;
        let mut jobs = Vec::new();
        for id in [free, facade, platform, pin, late] {
            jobs.push(world.state(id).await);
        }
        jobs[2].job.policy.placement.platform = Some(Platform {
            os: "linux".into(),
            arch: "aarch64".into(),
        });
        restricted_first(&mut jobs);
        let ids = |jobs: &[ManagedState]| jobs.iter().map(|j| j.job.id).collect::<Vec<_>>();
        assert_eq!(ids(&jobs), [pin, facade, platform, free, late]);
        jobs.remove(0);
        restricted_first(&mut jobs);
        assert_eq!(ids(&jobs), [facade, platform, free, late]);
    }
}
