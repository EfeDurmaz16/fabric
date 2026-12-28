//! The stops of cancels, on their way to the nodes that run the attempts.
//!
//! A node that sleeps answers nothing for many seconds, so the dispatch
//! hands each stop over and goes on. [`Carrier::carry`] sends it beside
//! the loop: one stop at a time per node, no node waiting for another.
//! What a stop came to is acted on by the dispatch alone (`settle`), so
//! `Seen` keeps one owner.
//!
//! Invariant: the order for one attempt is grant, launch, stop. The
//! dispatch hands a stop over only where none of its launches is on its
//! way, and after it marked the cancel `Dispatched`. A grant with a cancel
//! pending is not launched (`launchable`), and the cancel stays pending
//! until the dispatch settles the stop's answer or the attempt ends. So a
//! launch never overtakes the stop of its attempt.

use std::collections::BTreeSet;
use std::collections::hash_map::Entry;

use fabric_core::managed::launch::GrantToken;
use tokio::sync::mpsc;

use super::{
    Authority, AuthorityError, CommandKind, Duration, ExitOutcome, HashMap, HashSet, Instant,
    InstructAnswer, InstructRefusal, Instruction, JobId, Link, NodeId, Observation, OperationId,
    OperationMark, OperationStatus, PendingEffect, RETRY, Seen, VecDeque, addressed,
    dispatch_effect, first_done,
};

/// How long a pass goes on dispatching before it looks for cancels
/// accepted since it began. A placement can wait seconds for a silent
/// node; a burst of quick ones is not read for again after each.
const LOOK: Duration = Duration::from_millis(250);

/// One stop: the cancel it is for, and the attempt it ends where that runs.
#[derive(Debug)]
pub(super) struct Stop {
    /// The cancel's job and operation.
    pub key: (JobId, OperationId),
    /// The node the attempt was granted to.
    pub node: NodeId,
    /// The attempt's grant.
    pub token: GrantToken,
    /// The `Stop` it is told.
    pub instruction: Instruction,
}

/// What a stop came to, where that asks for something. A stop its node
/// took asks for nothing: the attempt's end settles the cancel.
#[derive(Debug)]
pub(super) enum Outcome {
    /// It did not reach its node, and the wait before the next try is over.
    Unreached,
    /// The node refused it.
    Refused(InstructRefusal),
}

/// The dispatch's side: where it hands stops over and hears of them.
#[derive(Debug)]
pub(super) struct Stops {
    handed: mpsc::UnboundedSender<Stop>,
    outcomes: mpsc::UnboundedReceiver<(Stop, Outcome)>,
    /// When the pass last read the journal for new cancels.
    looked: Instant,
}

/// The side that sends them.
#[derive(Debug)]
pub(super) struct Carrier {
    handed: mpsc::UnboundedReceiver<Stop>,
    outcomes: mpsc::UnboundedSender<(Stop, Outcome)>,
}

pub(super) fn channel() -> (Stops, Carrier) {
    let (hand, handed) = mpsc::unbounded_channel();
    let (tell, outcomes) = mpsc::unbounded_channel();
    (
        Stops {
            handed: hand,
            outcomes,
            looked: Instant::now(),
        },
        Carrier {
            handed,
            outcomes: tell,
        },
    )
}

impl Carrier {
    /// Sends what is handed over until the dispatch is gone and nothing is
    /// left. One line per node, as `launch_grants` keeps them, but with no
    /// cap on the nodes: some silent ones must not hold up the others.
    pub(super) async fn carry(mut self, authority: &Authority, link: &dyn Link) {
        // A node has a line exactly while a stop to it is on its way.
        let mut lines: HashMap<NodeId, VecDeque<Stop>> = HashMap::new();
        let mut sending = Vec::new();
        let mut open = true;
        while open || !sending.is_empty() {
            tokio::select! {
                handed = self.handed.recv(), if open => match handed {
                    Some(stop) => match lines.entry(stop.node) {
                        Entry::Occupied(waiting) => waiting.into_mut().push_back(stop),
                        Entry::Vacant(idle) => {
                            idle.insert(VecDeque::new());
                            sending.push(Box::pin(send(authority, link, stop)));
                        }
                    },
                    None => open = false,
                },
                (stop, outcome) = first_done(&mut sending) => {
                    match lines.get_mut(&stop.node).and_then(VecDeque::pop_front) {
                        Some(next) => sending.push(Box::pin(send(authority, link, next))),
                        None => drop(lines.remove(&stop.node)),
                    }
                    if let Some(outcome) = outcome {
                        // With the dispatch gone the journal keeps the
                        // cancel unsettled, for the next start to send.
                        let _ = self.outcomes.send((stop, outcome));
                    }
                }
            }
        }
    }
}

/// Sends one stop, if the authority says at that moment that its cancel
/// still waits for it. One that did not reach its node is held for `RETRY`,
/// or until the node opens a session, and its line with it: a node that does
/// not answer is tried once per wait, however many stops wait for it.
async fn send(authority: &Authority, link: &dyn Link, stop: Stop) -> (Stop, Option<Outcome>) {
    let (job, operation) = stop.key;
    // Taken before the send, so a session opened during it counts.
    let returned = link.returned(stop.node);
    let sent = match authority.stop_waits(job, operation).await {
        Ok(true) => {
            let answer = link.instruct(stop.node, stop.token, stop.instruction.clone());
            answer.await.map_err(|e| e.to_string())
        }
        // The attempt ended while the stop waited in line.
        Ok(false) => return (stop, None),
        Err(e) => Err(e.to_string()),
    };
    let outcome = match sent {
        Ok(InstructAnswer::Accepted) => None,
        Ok(InstructAnswer::Refused { reason }) => Some(Outcome::Refused(reason)),
        Err(error) => {
            tracing::warn!(%job, %operation, %error, "the stop did not reach its node; it is sent again");
            let _ = tokio::time::timeout(RETRY, returned).await;
            Some(Outcome::Unreached)
        }
    };
    (stop, outcome)
}

impl Stops {
    /// Hands `stop` over. The caller marked its cancel `Dispatched`, and
    /// has no launch on its way.
    pub(super) fn send(&self, stop: Stop) {
        // The carrier goes only with the loop that calls this.
        let _ = self.handed.send(stop);
    }

    /// The next stop that asks for something.
    pub(super) async fn answered(&mut self) -> Option<(Stop, Outcome)> {
        self.outcomes.recv().await
    }

    /// Settles every outcome that waits, then sends again what is due.
    pub(super) async fn catch_up(&mut self, authority: &Authority, seen: &mut Seen) {
        while let Ok(answered) = self.outcomes.try_recv() {
            settle(authority, seen, answered).await;
        }
        self.send_again(authority, seen).await;
    }

    /// The effects a pass has just read, in the order it takes them.
    pub(super) fn in_order(
        &mut self,
        effects: Vec<PendingEffect>,
    ) -> impl Iterator<Item = PendingEffect> + use<> {
        self.looked = Instant::now();
        let (stops, rest) = first(effects);
        stops.into_iter().chain(rest)
    }

    /// Between two effects of a pass that has worked for `LOOK`: as
    /// [`Stops::catch_up`], and hands over the stops of cancels accepted
    /// since the pass read its effects.
    pub(super) async fn look(&mut self, authority: &Authority, link: &dyn Link, seen: &mut Seen) {
        if self.looked.elapsed() < LOOK {
            return;
        }
        self.catch_up(authority, seen).await;
        let effects = authority
            .read_journal(|journal| match journal {
                Some(journal) => Ok(crate::authority::pending(&crate::authority::job_states(
                    journal,
                    journal.jobs_with_accepted_cancels()?,
                )?)),
                None => Ok(Vec::new()),
            })
            .await;
        self.looked = Instant::now();
        let stops = match effects {
            Ok(effects) => first(effects).0,
            Err(error) => {
                tracing::warn!(%error, "the new cancels could not be read");
                return;
            }
        };
        for stop in stops {
            if let Err(error) = dispatch_effect(authority, link, seen, self, &stop).await {
                tracing::warn!(job = %stop.job, operation = %stop.operation, %error, "a cancel was not dispatched");
            }
        }
    }

    /// Hands over again every stop that did not reach its node, every one
    /// that found it busy and is due, and once per process every one a
    /// previous process left unsettled. With none of these it reads nothing.
    async fn send_again(&self, authority: &Authority, seen: &mut Seen) {
        let now = Instant::now();
        let unreached = &mut seen.unreached;
        seen.busy.retain(|&key, at| {
            let due = *at <= now;
            if due {
                unreached.insert(key);
            }
            !due
        });
        let sweep = !std::mem::replace(&mut seen.swept, true);
        if !sweep && unreached.is_empty() {
            return;
        }
        let read = if sweep {
            authority.list().await
        } else {
            let waiting: BTreeSet<JobId> = unreached.iter().map(|&(job, _)| job).collect();
            authority
                .read_journal(move |journal| match journal {
                    Some(journal) => {
                        crate::authority::job_states(journal, waiting.into_iter().collect())
                    }
                    None => Ok(Vec::new()),
                })
                .await
        };
        let jobs = match read {
            Ok(jobs) => jobs,
            Err(error) => {
                tracing::warn!(%error, "the jobs could not be read");
                seen.retry = true;
                return;
            }
        };
        // A cancel settled since, or whose attempt ended, is not sent again.
        let waiting = std::mem::take(&mut seen.unreached);
        for state in &jobs {
            for op in &state.operations {
                let key = (state.job.id, op.id);
                if is_cancel(op.kind)
                    && matches!(
                        op.status,
                        OperationStatus::Dispatched | OperationStatus::Unknown
                    )
                    && (sweep || waiting.contains(&key))
                    && let Some((node, token, instruction)) = addressed(state, op.id)
                {
                    self.send(Stop {
                        key,
                        node,
                        token,
                        instruction,
                    });
                }
            }
        }
    }

    /// Settles every stop handed over, for a test that drives one pass.
    #[cfg(test)]
    pub(super) async fn finish(self, authority: &Authority, seen: &mut Seen) {
        let Stops {
            handed,
            mut outcomes,
            ..
        } = self;
        drop(handed);
        while let Some(answered) = outcomes.recv().await {
            settle(authority, seen, answered).await;
        }
    }
}

pub(super) fn is_cancel(kind: CommandKind) -> bool {
    matches!(kind, CommandKind::CancelJob | CommandKind::CancelTask)
}

/// `effects` with the cancels taken out to go first, each part in its
/// order. A cancel stays behind an earlier instruction of its own job: a
/// checkpoint asked for before the cancel is still cut before the stop.
fn first(effects: Vec<PendingEffect>) -> (Vec<PendingEffect>, Vec<PendingEffect>) {
    let mut instructed = HashSet::new();
    effects.into_iter().partition(|effect| {
        if matches!(
            effect.kind,
            CommandKind::Checkpoint | CommandKind::Continue | CommandKind::RegisterTask
        ) {
            instructed.insert(effect.job);
        }
        is_cancel(effect.kind) && !instructed.contains(&effect.job)
    })
}

/// Acts on what a stop came to. One that did not reach its node, or that
/// its node answered `Busy`, is sent again, which is safe since a node
/// takes one stop per attempt; it settles nothing. One answered
/// `NotRunning` ends the attempt cancelled here, since nothing of it runs
/// there. Any other refusal fails the cancel. An answer that comes after
/// the attempt ended changes nothing: the domain refuses it.
pub(super) async fn settle(
    authority: &Authority,
    seen: &mut Seen,
    (stop, outcome): (Stop, Outcome),
) {
    let (job, operation) = stop.key;
    let settled: Result<_, AuthorityError> = match outcome {
        Outcome::Unreached => {
            seen.unreached.insert(stop.key);
            return;
        }
        Outcome::Refused(InstructRefusal::Busy { .. }) => {
            seen.busy.insert(stop.key, Instant::now() + RETRY);
            return;
        }
        Outcome::Refused(InstructRefusal::NotRunning) => {
            tracing::info!(%job, %operation, attempt = %stop.token.attempt, "the node runs nothing of the attempt; it ends cancelled");
            authority
                .observe_authority(
                    job,
                    Observation::Exited {
                        attempt: stop.token.attempt,
                        generation: stop.token.generation,
                        outcome: ExitOutcome::Cancelled,
                    },
                )
                .await
        }
        Outcome::Refused(reason) => {
            tracing::info!(%job, %operation, %reason, "the node refused the stop");
            authority
                .mark_authority(job, operation, OperationMark::Failed)
                .await
        }
    };
    if let Err(error) = settled {
        // The attempt ended by another way since; its end settled the cancel.
        tracing::info!(%job, %operation, %error, "the answer to the stop changed nothing");
    }
}

#[cfg(test)]
mod tests;
