//! Asking a peer for its head of a job before the job's turn in a
//! catch-up. Nothing on this node changes by a question or its answer.

use std::sync::Arc;
use std::time::Duration;

use fabric_core::id::{Epoch, JobId, NodeId, RecordHash};
use fabric_core::lease::FencingToken;
use fabric_net::rpc::{RpcError, Session};
use fabric_net::wire::{Fenced, Pulled};
use tokio::task::JoinHandle;

use crate::error::NodeError;
use crate::node::{Node, is_transport};
use crate::ops::{SHORT_DEADLINE, answer_error};

/// How many jobs a catch-up has a request out for at once: the job whose
/// turn it is, and questions about the ones after it.
///
/// A peer runs at most `MAX_JOB_WORK` (16) requests at once for this node,
/// its heartbeats and launches among them, and a question about a job the
/// peer keeps locked holds its place until the lock is free. Half of the
/// places stay free for the others.
pub(crate) const ASKED_AT_ONCE: usize = 8;

/// A question for the peer's head of a job. It is given up when dropped.
pub(crate) struct Asked(JoinHandle<Result<Option<RecordHash>, RpcError>>);

impl Asked {
    pub(crate) fn new(
        question: impl Future<Output = Result<Option<RecordHash>, RpcError>> + Send + 'static,
    ) -> Self {
        Self(tokio::spawn(question))
    }

    /// The answer, or `None` when the question ended without one.
    async fn answer(mut self) -> Option<Result<Option<RecordHash>, RpcError>> {
        (&mut self.0).await.ok()
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Asks the peer for its head of a job.
///
/// It is a pull of the records after one that no chain holds, which a peer
/// answers with its head alone. So the answer is as small for a job with
/// thousands of new records as for one with none, and answers side by side
/// do not hold each other up on a slow link. `None` is any other answer.
async fn ask_head(
    session: Arc<Session>,
    token: FencingToken,
) -> Result<Option<RecordHash>, RpcError> {
    let nowhere = RecordHash::of(b"a record no chain holds");
    let answer = session.pull(token, Some(nowhere), SHORT_DEADLINE).await?;
    Ok(match answer {
        Fenced::Answer(Pulled::NotInChain { head }) => Some(head),
        _ => None,
    })
}

impl Node {
    /// Asks `peer` for its head of the job on the session open with it. With
    /// none open it asks nothing: only a job's own turn dials.
    pub(super) fn ask_ahead(self: &Arc<Self>, id: JobId, peer: NodeId) -> Option<Asked> {
        let session = self.open_session(peer)?;
        let node = Arc::clone(self);
        Some(Asked::new(async move {
            ask_head(session, node.token(id).await).await
        }))
    }

    /// The peer's head of the job by the question asked before this turn,
    /// or `None` when only a pull can tell.
    ///
    /// A question that ran out of time is asked again for what is left of
    /// `patience`, counted from the start of the turn. So a job the peer
    /// had locked during the turns before this one gets the whole of it,
    /// and a peer that went silent costs it once and ends the pass. A
    /// question whose session broke says nothing: the pull dials again.
    pub(crate) async fn head_at(
        self: &Arc<Self>,
        id: JobId,
        peer: NodeId,
        asked: Asked,
        patience: Duration,
    ) -> Result<Option<RecordHash>, NodeError> {
        let turn = tokio::time::Instant::now();
        match asked.answer().await {
            Some(Ok(head)) => Ok(head),
            Some(Err(late @ RpcError::Deadline(_))) => {
                let token = self.token(id).await;
                let again = self.call(peer, |session| ask_head(session, token));
                tokio::time::timeout_at(turn + patience, again)
                    .await
                    .unwrap_or_else(|_| Err(answer_error(peer, &late)))
            }
            Some(Err(e)) if !is_transport(&e) => Err(answer_error(peer, &e)),
            Some(Err(_)) | None => Ok(None),
        }
    }

    /// The job at the epoch this node knows, for a question about it.
    async fn token(&self, id: JobId) -> FencingToken {
        let epoch = match self.job(id).await {
            Ok(job) => job.lock().await.ledger().lease().epoch(),
            Err(_) => Epoch::FIRST,
        };
        FencingToken { job_id: id, epoch }
    }
}
