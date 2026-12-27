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

    /// Tells every paired machine, connecting to those it can.
    pub(crate) fn tell_managers_everywhere(self: &Arc<Self>) {
        for peer in self.peers.snapshot().iter() {
            let peer = peer.node();
            if let Some(session) = self.open_session(peer) {
                self.tell_managers(&session);
                continue;
            }
            // A new session begins with it.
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
            if let Err(error) = self.runner.hear(&now).await {
                tracing::warn!(%peer, list = %now.lineage(), %error, "a hand-over was not taken in");
            }
        }
    }
}
