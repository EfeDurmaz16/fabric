//! Advisory slot accounting for consecutive creates in one dispatch pass.
//! Every placement still probes its own requirements and commits on the writer.

use std::time::Duration;

use fabric_core::id::NodeId;
use fabric_core::managed::place::SlotUsage;
use fabric_core::managed::{ManagedEvent, ResourceRef, Transition};
use tokio::sync::watch;
use tokio::time::Instant;

use crate::authority::{Authority, AuthorityError};

/// Never carry hints across dispatch passes or long probes.
const MAX_AGE: Duration = Duration::from_secs(1);

/// A single dispatch pass owns these hints. Dropping it releases the watch.
#[derive(Default)]
pub(crate) struct Slots(Option<Snapshot>);

struct Snapshot {
    nodes: Vec<NodeId>,
    slots: SlotUsage,
    at: Instant,
    commits: watch::Receiver<u64>,
    generation: u64,
}

impl Slots {
    /// Keep the exact candidate set. An absent key in the slot map can
    /// mean an unlimited worker, not that we sampled a new identity.
    pub(crate) async fn read(
        batch: Option<&mut Self>,
        authority: &Authority,
        nodes: Vec<NodeId>,
    ) -> Result<SlotUsage, AuthorityError> {
        let Some(batch) = batch else {
            return sample(authority, nodes).await;
        };
        if let Some(snapshot) = &batch.0
            && snapshot.nodes == nodes
            && snapshot.at.elapsed() < MAX_AGE
            && *snapshot.commits.borrow() == snapshot.generation
        {
            return Ok(snapshot.slots.clone());
        }
        batch.0 = None;
        let commits = authority.commits()?;
        let generation = *commits.borrow();
        let at = Instant::now();
        let slots = sample(authority, nodes.clone()).await?;
        if *commits.borrow() == generation && !slots.is_empty() {
            batch.0 = Some(Snapshot {
                nodes,
                slots: slots.clone(),
                at,
                commits,
                generation,
            });
        }
        Ok(slots)
    }

    /// The writer bumps before replying. Only advance across our exact
    /// grant. Any interleaved mutation forces a fresh read next time.
    pub(super) fn committed(&mut self, transition: &Transition) {
        let Some(mut snapshot) = self.0.take() else {
            return;
        };
        let mut grants = transition.events.iter().filter_map(|event| match event {
            ManagedEvent::AttemptGranted {
                resource: ResourceRef::Node { node },
                ..
            } => Some(*node),
            _ => None,
        });
        let Some(node) = grants.next() else { return };
        if grants.next().is_some()
            || *snapshot.commits.borrow() != snapshot.generation.wrapping_add(1)
        {
            return;
        }
        // Admission can choose another node. Account only for the actual grant.
        if let Some((used, _)) = snapshot.slots.get_mut(&node) {
            *used = used.saturating_add(1);
        }
        snapshot.generation = snapshot.generation.wrapping_add(1);
        self.0 = Some(snapshot);
    }
}

async fn sample(authority: &Authority, nodes: Vec<NodeId>) -> Result<SlotUsage, AuthorityError> {
    authority
        .read_journal(move |journal| match journal {
            Some(journal) => Ok(journal.routing_slots(nodes)?),
            None => Ok(SlotUsage::default()),
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::fixture::{OWN, REMOTE, World};
    use fabric_core::managed::{Observation, PlacementKind};

    #[tokio::test]
    async fn batch_tracks_grants_and_reloads_after_any_other_commit() {
        let world = World::new().reopen_fair();
        let first = world.created("batch-first").await;
        let second = world.created("batch-second").await;
        let authority = &world.authority;
        let mut batch = Slots::default();
        let nodes = vec![REMOTE, OWN];
        let initial = Slots::read(Some(&mut batch), authority, nodes.clone())
            .await
            .unwrap();
        assert_eq!(initial[&REMOTE].0, 0);
        let at = batch.0.as_ref().unwrap().at;
        let state = world.state(first).await;
        let grant = authority
            .observe_authority(
                first,
                Observation::Placed {
                    operation: state.operations[0].id,
                    task: state.job.primary,
                    decision: World::decision(PlacementKind::Initial, REMOTE),
                },
            )
            .await
            .unwrap();
        batch.committed(&grant);
        let next = Slots::read(Some(&mut batch), authority, nodes.clone())
            .await
            .unwrap();
        assert_eq!(next[&REMOTE].0, 1);
        assert_eq!(batch.0.as_ref().unwrap().at, at);
        assert_eq!(next, sample(authority, nodes.clone()).await.unwrap());
        let state = world.state(second).await;
        let refused = authority
            .observe_authority(
                second,
                Observation::Placed {
                    operation: state.operations[0].id,
                    task: state.job.primary,
                    decision: World::decision(PlacementKind::Initial, REMOTE),
                },
            )
            .await
            .unwrap_err();
        assert!(refused.runner_capacity());
        world.created("interleaved").await;
        let refreshed = Slots::read(Some(&mut batch), authority, nodes)
            .await
            .unwrap();
        assert_eq!(refreshed, next);
        assert!(batch.0.as_ref().unwrap().at > at);
        // An unlimited worker has no slot entry and must not inherit another's pressure.
        assert!(
            Slots::read(Some(&mut batch), authority, vec![OWN])
                .await
                .unwrap()
                .is_empty()
        );
        assert!(batch.0.is_none());
    }

    #[tokio::test]
    async fn intervening_grant_does_not_survive_an_aged_or_racing_sample() {
        let world = World::new().reopen_fair();
        let job = world.created("competing").await;
        let mut batch = Slots::default();
        let nodes = vec![REMOTE];
        Slots::read(Some(&mut batch), &world.authority, nodes.clone())
            .await
            .unwrap();
        let at = batch.0.as_ref().unwrap().at;
        batch.0.as_mut().unwrap().at = at - MAX_AGE;
        Slots::read(Some(&mut batch), &world.authority, nodes.clone())
            .await
            .unwrap();
        assert!(batch.0.as_ref().unwrap().at >= at);
        world.granted(job, REMOTE).await;
        let refreshed = Slots::read(Some(&mut batch), &world.authority, nodes)
            .await
            .unwrap();
        assert_eq!(refreshed[&REMOTE].0, 1);
    }
}
