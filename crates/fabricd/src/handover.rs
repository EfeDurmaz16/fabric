//! Telling machines who manages the jobs when that changes (ADR 0037).
//!
//! Invariant: whatever a node learned of a hand-over it tells every machine
//! it meets afterwards, so a manager that was away hears that it was
//! replaced from the first machine it reaches, whichever that is.

use std::sync::Arc;
use std::time::Duration;

use fabric_core::id::NodeId;
use fabric_core::managed::Succession;
use fabric_net::rpc::Session;
use fabric_net::wire::MAX_MANAGERS;

use crate::managers::Heard;
use crate::node::Node;

/// How long a machine may take to keep what it is told.
const TELL_DEADLINE: Duration = Duration::from_secs(10);

impl Node {
    /// Tells the peer of a new session who manages the lists that changed
    /// hands. Nothing goes out while none did.
    pub(crate) fn tell_managers(&self, session: &Arc<Session>) {
        let known = self.runner.managers.known();
        if known.is_empty() {
            return;
        }
        let session = Arc::clone(session);
        tokio::spawn(async move {
            for some in known.chunks(MAX_MANAGERS) {
                if let Err(error) = session.managers(some.to_vec(), TELL_DEADLINE).await {
                    tracing::info!(peer = %session.peer(), %error, "a machine was not told who manages the jobs; it is at the next session");
                    return;
                }
            }
        });
    }

    /// Tells every machine that is connected now. A node does so whenever
    /// it learns something new, so word of a hand-over passes on without a
    /// new session, and stops where it is known.
    pub(crate) fn tell_open_sessions(&self) {
        for peer in self.peers.snapshot().iter() {
            if let Some(session) = self.open_session(peer.node()) {
                self.tell_managers(&session);
            }
        }
    }

    /// Connects to every paired machine that is not connected. A new
    /// session begins with who manages the lists.
    pub(crate) fn tell_the_others(self: &Arc<Self>) {
        for peer in self.peers.snapshot().iter() {
            let peer = peer.node();
            if self.open_session(peer).is_some() {
                continue;
            }
            let node = Arc::clone(self);
            tokio::spawn(async move {
                if let Err(error) = node.session(peer).await {
                    tracing::info!(%peer, %error, "a machine does not answer; it hears who manages the jobs when it does");
                }
            });
        }
    }

    /// Takes in what `peer` knows. One succession that does not hold says
    /// nothing about the others.
    pub(crate) async fn hear_managers(&self, peer: NodeId, told: Vec<Succession>) {
        for now in told {
            match self.runner.hear(&now).await {
                // The last time it was heard may have ended before the
                // journal had it.
                Ok(Heard::Known) => self.stop_managing(now).await,
                Ok(Heard::New | Heard::Below(_)) => {}
                Err(error) => {
                    tracing::warn!(%peer, list = %now.lineage(), %error, "a hand-over was not taken in");
                }
            }
        }
    }

    /// Tells the journal of this node who manages its jobs.
    pub(crate) async fn stop_managing(&self, now: Succession) {
        if let Err(error) = self.authority.hand_over(now).await {
            tracing::error!(%error, "the journal does not say yet that another machine manages its jobs; it does at the next start");
        }
    }
}
