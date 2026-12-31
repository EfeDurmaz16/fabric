//! Bounded latest-value stream, separate from durable outcomes.
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::activity::Recent;
use fabric_core::managed::{
    GrantToken, HEARTBEAT_INTERVAL_MS,
    launch::{AgentActivity, AgentChild, AgentDecision, AgentPermission, AgentState},
};
use fabric_harness::TurnActivity;
use ring::rand::SecureRandom;
use tokio::sync::oneshot;

const FRESH: Duration = Duration::from_secs(7);
const LIMIT: usize = 1024;

/// How soon a runner beats again for an open question, so that the
/// owner's answer does not wait for the next heartbeat interval.
pub(super) const ASK_AGAIN: Duration = Duration::from_millis(200);

#[derive(Clone, Default)]
pub(super) struct Latest(Arc<Mutex<Index>>);

#[derive(Default)]
struct Index {
    entries: HashMap<GrantToken, Sample>,
    order: VecDeque<GrantToken>,
}

struct Sample {
    seen: Instant,
    value: AgentActivity,
    pending: Option<oneshot::Sender<bool>>,
    /// When a beat with this activity last counted as a whole one.
    counted: Option<Instant>,
}

fn state(value: &str) -> AgentState {
    match value {
        "running" => AgentState::Running,
        "idle" => AgentState::Idle,
        "requires_action" => AgentState::RequiresAction,
        "waiting_for_permission" => AgentState::WaitingForPermission,
        "waiting_for_model" => AgentState::WaitingForModel,
        "waiting_for_input" => AgentState::WaitingForInput,
        "waiting_for_auth" => AgentState::WaitingForAuth,
        "waiting_for_dependency" => AgentState::WaitingForDependency,
        "executing_tool" => AgentState::ExecutingTool,
        "generating" => AgentState::Generating,
        _ => AgentState::Unknown,
    }
}

impl Index {
    fn slot(&mut self, token: GrantToken) -> &mut Sample {
        if !self.entries.contains_key(&token) {
            if self.order.len() == LIMIT
                && let Some(old) = self.order.pop_front()
            {
                self.entries.remove(&old);
            }
            self.order.push_back(token);
        }
        self.entries.entry(token).or_insert_with(|| Sample {
            seen: Instant::now(),
            value: AgentActivity::default(),
            pending: None,
            counted: None,
        })
    }
}

fn stamp(sample: &mut Sample, start: Instant) {
    sample.seen = Instant::now();
    sample.value.seq = sample.value.seq.saturating_add(1);
    sample.value.elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
}

impl Recent {
    pub(super) fn current(&self, token: &GrantToken) -> Option<AgentActivity> {
        let guard = self.1.0.lock().ok()?;
        let entry = guard.entries.get(token)?;
        (entry.seen.elapsed() <= FRESH || entry.pending.is_some()).then(|| entry.value.clone())
    }

    /// Only the runner producing the reports may renew a snapshot.
    pub(super) fn outgoing(&self, token: &GrantToken) -> Option<AgentActivity> {
        self.current(token)
    }

    pub(super) fn observe(&self, token: GrantToken, value: AgentActivity) -> bool {
        if !value.valid() {
            return false;
        }
        let Ok(mut guard) = self.1.0.lock() else {
            return false;
        };
        let slot = guard.slot(token);
        if value.seq < slot.value.seq
            || value.elapsed_ms < slot.value.elapsed_ms
            || (value.seq == slot.value.seq && value != slot.value)
        {
            return false;
        }
        // Retransmission does not make a past hint fresh. A current permission
        // is backed by a live pending request, not just a phase hint.
        if value.seq > slot.value.seq || value.permission.is_some() {
            slot.seen = Instant::now();
        }
        slot.value = value;
        true
    }

    /// Whether this beat only asks for an answer: a question is open, and a
    /// beat of the same grant counted less than an interval ago. `ASK_AGAIN`
    /// is the room for the jitter of a runner that keeps the interval.
    fn asks_again(&self, token: GrantToken, activity: &AgentActivity) -> bool {
        let Ok(mut guard) = self.1.0.lock() else {
            return false;
        };
        let slot = guard.slot(token);
        let interval = Duration::from_millis(HEARTBEAT_INTERVAL_MS).saturating_sub(ASK_AGAIN);
        let again =
            activity.permission.is_some() && slot.counted.is_some_and(|at| at.elapsed() < interval);
        if !again {
            slot.counted = Some(Instant::now());
        }
        again
    }

    pub(super) fn event(&self, token: GrantToken, start: Instant, event: TurnActivity) {
        let Ok(mut guard) = self.1.0.lock() else {
            return;
        };
        let slot = guard.slot(token);
        let value = &mut slot.value;
        if event.kind == "agent" {
            let Some(id) = event.id else { return };
            let child = AgentChild {
                id,
                parent: event.parent,
                state: state(event.state),
            };
            if let Some(old) = value.children.iter_mut().find(|c| c.id == child.id) {
                old.state = child.state;
            } else if value.children.len() < 32
                && child
                    .parent
                    .as_ref()
                    .is_none_or(|parent| value.children.iter().any(|c| &c.id == parent))
            {
                value.children.push(child);
            } else {
                return;
            }
        } else if let Some(owner) = event.parent {
            if let Some(child) = value.children.iter_mut().find(|c| c.id == owner)
                && event.kind != "plan"
            {
                child.state = state(event.state);
            } else {
                return;
            }
        } else if event.kind == "plan" {
            value.plan_done = event.completed;
            value.plan_total = event.total;
        } else {
            if let Some(count) = event.background {
                value.background = count;
            }
            if value.permission.is_none() {
                value.state = state(event.state);
            }
        }
        stamp(slot, start);
    }

    pub(super) fn phase(&self, token: GrantToken, start: Instant, phase: AgentState) {
        let Ok(mut guard) = self.1.0.lock() else {
            return;
        };
        let slot = guard.slot(token);
        if slot.value.permission.is_some() {
            return;
        }
        slot.value.state = phase;
        stamp(slot, start);
    }

    pub(super) async fn ask(&self, token: GrantToken, start: Instant, kind: &str) -> bool {
        let mut random = [0u8; 16];
        if ring::rand::SystemRandom::new().fill(&mut random).is_err() {
            return false;
        }
        let request = format!("{:032x}", u128::from_be_bytes(random));
        let (tx, rx) = oneshot::channel();
        {
            let Ok(mut guard) = self.1.0.lock() else {
                return false;
            };
            let slot = guard.slot(token);
            if slot.pending.is_some() {
                return false;
            }
            slot.value.permission = Some(AgentPermission {
                request: request.clone(),
                kind: kind.to_owned(),
            });
            slot.pending = Some(tx);
            slot.value.state = AgentState::WaitingForPermission;
            stamp(slot, start);
        }
        let _cleanup = Pending {
            store: self,
            token,
            request,
            start,
        };
        matches!(
            tokio::time::timeout(Duration::from_secs(115), rx).await,
            Ok(Ok(true))
        )
    }

    pub(super) fn answer(&self, token: GrantToken, answer: &AgentDecision) {
        let Ok(mut guard) = self.1.0.lock() else {
            return;
        };
        if let Some(sample) = guard.entries.get_mut(&token)
            && sample
                .value
                .permission
                .as_ref()
                .is_some_and(|p| p.request == answer.request)
            && let Some(tx) = sample.pending.take()
        {
            let _ = tx.send(answer.allow);
        }
    }
}

struct Pending<'a> {
    store: &'a Recent,
    token: GrantToken,
    request: String,
    start: Instant,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.store.1.0.lock()
            && let Some(slot) = guard.entries.get_mut(&self.token)
            && slot
                .value
                .permission
                .as_ref()
                .is_some_and(|p| p.request == self.request)
        {
            slot.pending = None;
            slot.value.permission = None;
            slot.value.state = AgentState::Running;
            stamp(slot, self.start);
        }
    }
}

impl super::Runner {
    pub(crate) fn observe_activity(&self, token: GrantToken, activity: AgentActivity) -> bool {
        self.first_activity.observe(token, activity)
    }

    pub(crate) fn asks_again(&self, token: GrantToken, activity: &AgentActivity) -> bool {
        self.first_activity.asks_again(token, activity)
    }

    pub(crate) fn approval_for(
        &self,
        token: GrantToken,
        activity: &AgentActivity,
    ) -> Option<AgentDecision> {
        activity.permission.as_ref()?;
        if std::env::var("FABRIC_ACP_APPROVAL").as_deref() != Ok("1") {
            return None;
        }
        super::approval::read(self.taken.parent()?.parent()?, token, activity)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabric_core::{
        id::JobId,
        managed::{AttemptId, Generation},
    };

    fn grant() -> GrantToken {
        GrantToken {
            job: JobId::from_bytes([1; 16]),
            attempt: AttemptId::from_bytes([2; 16]),
            generation: Generation::FIRST,
        }
    }

    #[test]
    fn replay_cannot_revive_change_or_move_a_sample() {
        let store = Recent::default();
        let token = grant();
        store.phase(token, Instant::now(), AgentState::WaitingForModel);
        let mut event = store.current(&token).unwrap();
        store.1.0.lock().unwrap().slot(token).seen = Instant::now().checked_sub(FRESH).unwrap();
        assert!(store.observe(token, event.clone()));
        assert_eq!(store.current(&token), None);
        assert_eq!(store.outgoing(&token), None);
        event.state = AgentState::Idle;
        assert!(!store.observe(token, event.clone()));
        event.seq += 1;
        assert!(store.observe(token, event.clone()));
        assert_eq!(
            store.current(&GrantToken {
                generation: Generation::new(2).unwrap(),
                ..token
            }),
            None
        );
        event.seq -= 1;
        assert!(!store.observe(token, event));
    }

    #[tokio::test]
    async fn permission_answers_never_cross_generations_or_survive_cancellation() {
        let store = Recent::default();
        let token = grant();
        let ask = || {
            let store = store.clone();
            tokio::spawn(async move { store.ask(token, Instant::now(), "read").await })
        };
        let a = ask();
        tokio::task::yield_now().await;
        let decision = AgentDecision {
            request: store.current(&token).unwrap().permission.unwrap().request,
            allow: true,
        };
        store.answer(
            GrantToken {
                generation: Generation::new(2).unwrap(),
                ..token
            },
            &decision,
        );
        assert!(!store.ask(token, Instant::now(), "edit").await);
        a.abort();
        assert!(a.await.unwrap_err().is_cancelled());
        assert!(store.current(&token).unwrap().permission.is_none());
        let b = ask();
        tokio::task::yield_now().await;
        store.answer(token, &decision);
        let request = store.current(&token).unwrap().permission.unwrap().request;
        assert_ne!(decision.request, request);
        store.answer(
            token,
            &AgentDecision {
                request,
                allow: false,
            },
        );
        assert!(!b.await.unwrap());
    }

    #[test]
    fn a_question_counts_as_a_beat_once_an_interval() {
        let store = Recent::default();
        let token = grant();
        let idle = AgentActivity::default();
        let question = AgentActivity {
            permission: Some(AgentPermission {
                request: "00".repeat(16),
                kind: "read".into(),
            }),
            ..idle.clone()
        };
        assert!(!store.asks_again(token, &question));
        assert!(store.asks_again(token, &question));
        assert!(!store.asks_again(token, &idle));
        assert!(store.asks_again(token, &question));
        // As long ago as a runner that keeps the interval beat.
        let interval = Duration::from_millis(HEARTBEAT_INTERVAL_MS);
        let mut index = store.1.0.lock().unwrap();
        index.slot(token).counted = Instant::now().checked_sub(interval);
        drop(index);
        assert!(!store.asks_again(token, &question));
    }
}
