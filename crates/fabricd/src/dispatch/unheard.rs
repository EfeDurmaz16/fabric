//! Finds out when a silent runner answers again, so a launch it may never
//! have received can be sent to it once more.
//!
//! Invariant: nothing here sends a launch or holds up the dispatch. One
//! task per silent peer pings it, first after [`FIRST_WAIT`] and then ever
//! less often up to [`LONGEST_WAIT`], and ends when the peer answers or
//! when no attempt waits for that peer any more. An answer to a ping says
//! only that the peer can be asked; what became of the attempt is for the
//! peer's launch answer to say.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;

use fabric_core::id::NodeId;
use tokio::task::{AbortHandle, JoinSet};

use super::RETRY;
use crate::launch::Link;

const FIRST_WAIT: Duration = RETRY;
const LONGEST_WAIT: Duration = Duration::from_secs(30);

pub(super) struct Probes {
    link: Arc<dyn Link>,
    tasks: JoinSet<NodeId>,
    peers: HashMap<NodeId, AbortHandle>,
    /// The first and the longest wait before a ping.
    waits: (Duration, Duration),
}

impl Probes {
    pub(super) fn new(link: Arc<dyn Link>) -> Self {
        Self {
            link,
            tasks: JoinSet::new(),
            peers: HashMap::new(),
            waits: (FIRST_WAIT, LONGEST_WAIT),
        }
    }

    /// Probes exactly `silent`: a peer already probed keeps its pace.
    pub(super) fn keep(&mut self, silent: &BTreeSet<NodeId>) {
        self.peers.retain(|peer, task| {
            let keep = silent.contains(peer);
            if !keep {
                task.abort();
            }
            keep
        });
        for &peer in silent {
            self.peers.entry(peer).or_insert_with(|| {
                let link = Arc::clone(&self.link);
                let (mut wait, longest) = self.waits;
                self.tasks.spawn(async move {
                    loop {
                        tokio::time::sleep(wait).await;
                        if link.answers(peer).await {
                            return peer;
                        }
                        wait = (wait * 2).min(longest);
                    }
                })
            });
        }
    }

    /// The next probed peer that answers; pends while none is probed.
    pub(super) async fn answered(&mut self) -> NodeId {
        while let Some(ended) = self.tasks.join_next_with_id().await {
            let id = match &ended {
                Ok((id, _)) => *id,
                Err(error) => error.id(),
            };
            self.peers.retain(|_, task| task.id() != id);
            if let Ok((_, peer)) = ended {
                return peer;
            }
        }
        std::future::pending().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launch::fixture::{FakeLink, OTHER, REMOTE};

    #[tokio::test]
    async fn a_silent_peer_is_asked_ever_less_often_until_it_answers() {
        let link = Arc::new(FakeLink::new());
        *link.silent_pings.lock().unwrap() = 4;
        let mut probes = Probes::new(link.clone());
        probes.waits = (Duration::from_millis(2), Duration::from_millis(8));
        let silent = BTreeSet::from([REMOTE]);
        probes.keep(&silent);
        probes.keep(&silent);
        let start = tokio::time::Instant::now();
        assert_eq!(probes.answered().await, REMOTE);
        // By one task, however often it is kept.
        assert!(start.elapsed() >= Duration::from_millis(2 + 4 + 8 + 8 + 8));
        assert_eq!(*link.pings.lock().unwrap(), vec![REMOTE; 5]);
    }

    #[tokio::test]
    async fn a_peer_nothing_waits_for_is_left_alone() {
        let link = Arc::new(FakeLink::new());
        let mut probes = Probes::new(link.clone());
        probes.waits = (Duration::from_millis(2), Duration::from_millis(8));
        probes.keep(&BTreeSet::from([REMOTE]));
        probes.keep(&BTreeSet::from([OTHER]));
        assert_eq!(probes.answered().await, OTHER);
        assert_eq!(*link.pings.lock().unwrap(), vec![OTHER]);
    }
}
