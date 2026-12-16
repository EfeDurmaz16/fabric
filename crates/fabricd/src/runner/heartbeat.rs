//! One cadence per authority. Newly running grants join the next tick,
//! so no grant waits an extra collection window for its neighbours.
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use fabric_core::id::NodeId;
use fabric_core::managed::GrantToken;
use fabric_core::managed::launch::{
    AgentActivity, Heartbeat, HeartbeatAnswer, MAX_HEARTBEAT_ATTEMPTS,
};
use tokio::sync::{Notify, watch};
use tokio::time::{Instant, MissedTickBehavior, interval_at, timeout_at};

use super::{Host, LINK_DEADLINE, Runner};
use crate::node::lock;

#[derive(Default)]
pub(super) struct Batches(Mutex<BTreeMap<Option<NodeId>, Vec<Weak<Grant>>>>);

/// Only the attempt holds a strong reference across awaits. Ending it
/// withdraws the grant even when the authority is still answering.
pub(super) struct Grant {
    token: GrantToken,
    stale: watch::Sender<Option<&'static str>>,
    retry: Arc<Notify>,
    pending: AtomicBool,
}

impl Runner {
    pub(super) fn monitor_grant(
        self: &Arc<Self>,
        to: Option<NodeId>,
        token: GrantToken,
        stale: watch::Sender<Option<&'static str>>,
        retry: Arc<Notify>,
    ) -> Arc<Grant> {
        let grant = Arc::new(Grant {
            token,
            stale,
            retry,
            pending: AtomicBool::new(false),
        });
        let mut groups = lock(&self.beats.0);
        let group = groups.entry(to).or_default();
        group.push(Arc::downgrade(&grant));
        if group.len() == 1 {
            let runner = Arc::downgrade(self);
            let mut ticks = interval_at(Instant::now() + self.heartbeat, self.heartbeat);
            ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
            tokio::spawn(async move {
                loop {
                    let tick = ticks.tick().await;
                    let Some(runner) = runner.upgrade() else {
                        break;
                    };
                    if !runner.beat_due(to, tick + LINK_DEADLINE) {
                        break;
                    }
                }
            });
        }
        grant
    }

    pub(super) fn beat_due(self: &Arc<Self>, to: Option<NodeId>, deadline: Instant) -> bool {
        let mut due = Vec::new();
        {
            let mut groups = lock(&self.beats.0);
            let Some(group) = groups.get_mut(&to) else {
                return false;
            };
            group.retain(|entry| {
                let Some(grant) = entry.upgrade() else {
                    return false;
                };
                if !grant.pending.swap(true, Ordering::Relaxed) {
                    due.push(entry.clone());
                }
                true
            });
            if group.is_empty() {
                groups.remove(&to);
                return false;
            }
        }
        // No slow chunk can delay another. A grant has at most one RPC
        // outstanding, even while its authority is unreachable.
        // An activity envelope binds exactly one grant to a permission
        // decision. Keep ordinary grants batched on the same cadence.
        due.retain(|weak| {
            let Some(grant) = weak.upgrade() else {
                return false;
            };
            let activity = self.first_activity.outgoing(&grant.token);
            if activity.is_none() {
                return true;
            }
            tokio::spawn(Arc::clone(self).send_beat(to, vec![weak.clone()], activity, deadline));
            false
        });
        for chunk in due.chunks(MAX_HEARTBEAT_ATTEMPTS) {
            tokio::spawn(Arc::clone(self).send_beat(to, chunk.to_vec(), None, deadline));
        }
        true
    }

    async fn send_beat(
        self: Arc<Self>,
        to: Option<NodeId>,
        group: Vec<Weak<Grant>>,
        activity: Option<AgentActivity>,
        deadline: Instant,
    ) {
        let attempts: Vec<_> = group
            .iter()
            .filter_map(Weak::upgrade)
            .map(|g| g.token)
            .collect();
        let answer = match self.host.get() {
            Some(host) if !attempts.is_empty() && Instant::now() < deadline => {
                let beat = Heartbeat {
                    attempts,
                    running: true,
                    activity,
                };
                exchange(host.as_ref(), to, beat, deadline).await
            }
            _ => None,
        };
        for grant in group.iter().filter_map(Weak::upgrade) {
            if let Some(answer) = &answer {
                self.heartbeats.fetch_add(1, Ordering::Relaxed);
                // A closed journal may omit a verdict. Never correlate by position.
                let attempt = grant.token.attempt;
                if let Some((_, verdict)) = answer.verdicts.iter().find(|(id, _)| *id == attempt)
                    && verdict.ends_grant()
                {
                    tracing::info!(%attempt, verdict = verdict.name(), "the grant ended; stopping the attempt");
                    let _ = grant.stale.send(Some(verdict.name()));
                    continue;
                }
                if let [(id, verdict)] = answer.verdicts.as_slice()
                    && *id == attempt
                    && verdict.allows()
                    && let Some(decision) = &answer.decision
                {
                    self.first_activity.answer(grant.token, decision);
                }
                // Any answer, including an omitted verdict, lets a waiting
                // report go again. A link error or timeout cannot do so.
                grant.retry.notify_one();
            }
            grant.pending.store(false, Ordering::Relaxed);
        }
    }
}

async fn exchange(
    host: &dyn Host,
    to: Option<NodeId>,
    mut beat: Heartbeat,
    deadline: Instant,
) -> Option<HeartbeatAnswer> {
    if beat.activity.is_some() {
        if let Ok(answer) = timeout_at(deadline, host.heartbeat(to, beat.clone()))
            .await
            .ok()?
        {
            return Some(answer);
        }
        // A legacy peer may reject the extended heartbeat. Retry under
        // the original deadline without accepting a plain decision.
        if Instant::now() >= deadline {
            return None;
        }
        beat.activity = None;
    }
    let mut answer = timeout_at(deadline, host.heartbeat(to, beat))
        .await
        .ok()?
        .ok()?;
    answer.decision = None;
    Some(answer)
}
