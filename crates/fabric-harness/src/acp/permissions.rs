//! Bound outstanding user decisions independently of incoming JSON-RPC.
//! Never retain raw request payloads while waiting on the user.

use std::time::Duration;

use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio::task::JoinSet;

use super::activity::{ApprovalHandler, PermissionRequest, Shared};
use super::client::{Cancelled, Outgoing, PermissionPolicy, permission_answer, write_line};

pub(super) struct Approvals {
    pub observer: Shared,
    policy: PermissionPolicy,
    handler: Option<ApprovalHandler>,
    tasks: JoinSet<()>,
    pending: Vec<(Value, oneshot::Sender<()>)>,
}

impl Approvals {
    pub fn new(
        observer: Shared,
        policy: PermissionPolicy,
        handler: Option<ApprovalHandler>,
    ) -> Self {
        Self {
            observer,
            policy,
            handler,
            tasks: JoinSet::new(),
            pending: Vec::new(),
        }
    }

    pub fn cancel(&mut self, id: &Value) {
        if let Some(i) = self.pending.iter().position(|(key, _)| key == id) {
            let _ = self.pending.swap_remove(i).1.send(());
        }
    }

    // None means an asynchronous decision now owns the reply.
    pub fn answer(
        &mut self,
        id: &Value,
        params: &Value,
        cancelled: &Cancelled,
        outgoing: &Outgoing,
    ) -> Option<Value> {
        let deny = || permission_answer(PermissionPolicy::Deny, cancelled, params);
        let Ok(observer) = self.observer.lock() else {
            return Some(deny());
        };
        let request = PermissionRequest::parse(params, observer.preview);
        if let Some(request) = &request {
            observer.permission(request, "waiting_for_permission");
        }
        let Some(handler) = &self.handler else {
            if let Some(request) = &request {
                observer.permission(request, "running");
            }
            return Some(permission_answer(self.policy, cancelled, params));
        };
        let Some(request) = request else {
            return Some(deny());
        };
        let generation = observer.generation;
        while self.tasks.try_join_next().is_some() {}
        self.pending.retain(|(_, sender)| !sender.is_closed());
        if let Some(i) = self.pending.iter().position(|(key, _)| key == id) {
            // A reused outstanding RPC id makes both replies ambiguous.
            let _ = self.pending.swap_remove(i).1.send(());
            return None;
        }
        let refusal = deny();
        let grant = permission_answer(PermissionPolicy::AllowOnce, cancelled, params);
        if !observer.live(&request, generation)
            || self.tasks.len() >= 8
            || cancelled
                .lock()
                .map_or(true, |set| observer.cancelled(&request.session, &set))
            || !(id.is_number() || id.as_str().is_some_and(|s| s.len() <= 256))
            || grant == refusal
        {
            observer.permission(&request, "running");
            return Some(refusal);
        }
        drop(observer);
        let (cancel, cancelled_request) = oneshot::channel();
        self.pending.push((id.clone(), cancel));
        let observer = self.observer.clone();
        let handler = handler.clone();
        let id = id.clone();
        let outgoing = outgoing.clone();
        let cancelled = cancelled.clone();
        self.tasks.spawn(async move {
            let decision = tokio::select! {
                biased;
                _ = cancelled_request => None,
                answer = tokio::time::timeout(Duration::from_mins(2),handler(request.clone())) => answer.ok(),
            };
            let reply = |result: Value| {
                let _ = write_line(&outgoing, &json!({"jsonrpc":"2.0","id":id,"result":result}));
            };
            // Keep the cancellation fence through enqueue, so a later
            // cancellation cannot be written ahead of an earlier grant.
            if let Ok(observer) = observer.lock()
                && observer.live(&request, generation)
                && let Ok(set) = cancelled.lock()
                && !observer.cancelled(&request.session, &set)
            {
                observer.permission(&request, "running");
                if let Some(allow) = decision {
                    reply(if allow { grant } else { refusal });
                    return;
                }
            }
            reply(json!({"outcome":{"outcome":"cancelled"}}));
        });
        None
    }
}
