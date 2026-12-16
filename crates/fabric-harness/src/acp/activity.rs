//! Observe before enqueueing raw updates: a saturated transcript queue must
//! never lose the idle transition on which a preview prompt is waiting.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use fabric_core::BoxFuture;
use fabric_core::session::SessionId;
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};

use super::client::{SessionUpdate, StopReason};
use crate::{TurnActivity, TurnEvent};

/// A request for one tool invocation. The category is agent-reported,
/// informational only, and cannot authenticate what the tool will do.
#[derive(Clone, Debug)]
pub struct PermissionRequest {
    /// The validated session routing key. Do not publish this value.
    pub session: SessionId,
    /// Digest of the session and tool call ID.
    pub id: String,
    /// Known tool category, or other.
    pub kind: &'static str,
}

/// A positive decision can only select a unique, offered allow-once option.
pub type ApprovalHandler = Arc<dyn Fn(PermissionRequest) -> BoxFuture<'static, bool> + Send + Sync>;

#[derive(Clone, Default)]
pub(super) struct Options {
    pub preview: bool,
    pub handler: Option<ApprovalHandler>,
}

impl std::fmt::Debug for Options {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Options")
            .field("preview", &self.preview)
            .field("handler", &self.handler.is_some())
            .finish()
    }
}

pub(super) type Shared = Arc<Mutex<Observer>>;

#[derive(Default)]
pub(super) struct Observer {
    pub preview: bool,
    pub events: Option<mpsc::Sender<TurnEvent>>,
    root: Option<SessionId>,
    children: HashMap<SessionId, SessionId>,
    plans: HashSet<String>,
    pub completion: Option<oneshot::Sender<StopReason>>,
    started: bool,
    pub current: Option<&'static str>,
    pub generation: u64,
    pub prompting: bool,
}

fn digest(session: &SessionId, kind: &str, id: &str) -> String {
    let mut hash = blake3::Hasher::new();
    hash.update(session.as_str().as_bytes());
    hash.update(&[0]);
    hash.update(kind.as_bytes());
    hash.update(&[0]);
    hash.update(id.as_bytes());
    hash.finalize().to_hex()[..32].to_owned()
}

fn agent_id(session: &SessionId) -> String {
    digest(session, "agent", "")
}

fn state(update: &Value) -> &'static str {
    match update["state"].as_str() {
        Some("idle") => "idle",
        Some("running") => "running",
        Some("requires_action") => "requires_action",
        _ => "unknown",
    }
}

fn count(array: &Value) -> Option<u32> {
    u32::try_from(array.as_array()?.len()).ok()
}

impl Observer {
    pub fn select(&mut self, root: &SessionId) {
        if self.root.as_ref() != Some(root) {
            self.root = Some(root.clone());
            self.children.clear();
            self.plans.clear();
            self.current = None;
        }
    }

    pub fn begin(&mut self, root: &SessionId) {
        self.select(root);
        self.started = false;
        self.prompting = true;
        self.generation = self.generation.wrapping_add(1);
    }

    fn known(&self, session: &SessionId) -> bool {
        self.root.as_ref() == Some(session) || self.children.contains_key(session)
    }

    fn event(
        &self,
        owner: &SessionId,
        kind: &'static str,
        state: &'static str,
        id: Option<String>,
    ) -> TurnActivity {
        TurnActivity {
            kind,
            state,
            id,
            parent: self.children.contains_key(owner).then(|| agent_id(owner)),
            total: None,
            completed: None,
            background: None,
        }
    }

    fn emit(&self, event: TurnActivity) {
        if let Some(tx) = &self.events
            && tx.capacity() > 1
        {
            let _ = tx.try_send(TurnEvent::Activity(event));
        }
    }

    pub fn permission(&self, request: &PermissionRequest, status: &'static str) {
        if self.known(&request.session) && self.prompting {
            self.emit(self.event(
                &request.session,
                "permission",
                status,
                Some(request.id.clone()),
            ));
        }
    }

    pub fn cancelled(&self, session: &SessionId, set: &HashSet<String>) -> bool {
        set.contains(session.as_str())
            || self.root.as_ref().is_none_or(|s| set.contains(s.as_str()))
    }

    pub fn live(&self, request: &PermissionRequest, generation: u64) -> bool {
        self.prompting && self.generation == generation && self.known(&request.session)
    }

    pub fn observe(&mut self, item: &SessionUpdate) {
        let session = &item.session;
        if !self.known(session) {
            return;
        }
        let update = &item.update;
        match update["sessionUpdate"].as_str() {
            Some("state_update") if self.preview => self.snapshot(session, update),
            Some("subagent_update") => self.child(session, update),
            Some("tool_call" | "tool_call_update") => {
                if let Some(id) = update["toolCallId"].as_str() {
                    let status = match update["status"].as_str() {
                        Some("completed" | "failed" | "cancelled") => "running",
                        _ => "executing_tool",
                    };
                    if !self.preview && self.root.as_ref() == Some(session) {
                        self.current = Some(status);
                    }
                    self.emit(self.event(
                        session,
                        "tool",
                        status,
                        Some(digest(session, "tool", id)),
                    ));
                }
            }
            Some("plan" | "plan_update" | "plan_removed") => self.plan(session, update),
            Some("agent_message" | "agent_message_chunk" | "agent_thought_chunk")
                if !self.preview
                    && self.root.as_ref() == Some(session)
                    && self.current != Some("generating") =>
            {
                self.current = Some("generating");
                self.emit(self.event(session, "turn", "generating", None));
            }
            _ => {}
        }
    }

    fn snapshot(&mut self, session: &SessionId, update: &Value) {
        let status = state(update);
        let mut event = if let Some(owner) = self.children.get(session) {
            self.event(owner, "agent", status, Some(agent_id(session)))
        } else {
            self.current = Some(status);
            if self.prompting {
                if matches!(status, "running" | "requires_action") {
                    self.started = true;
                } else if status == "idle"
                    && self.started
                    && let Some(done) = self.completion.take()
                {
                    self.prompting = false;
                    let reason = update["stopReason"].as_str().unwrap_or("unknown");
                    let _ = done.send(StopReason::parse(reason));
                }
            }
            self.event(session, "turn", status, None)
        };
        event.background = count(&update["background"]);
        self.emit(event);
    }

    fn child(&mut self, owner: &SessionId, update: &Value) {
        let Some(child) = update["sessionId"]
            .as_str()
            .and_then(|s| SessionId::parse(s).ok())
        else {
            return;
        };
        if let Some(prior) = self.children.get(&child) {
            if prior != owner || update.get("state").is_none() {
                return;
            }
        } else {
            if self.children.len() >= 32 || self.root.as_ref() == Some(&child) {
                return;
            }
            self.children.insert(child.clone(), owner.clone());
        }
        let snapshot = &update["state"];
        let mut event = self.event(owner, "agent", state(snapshot), Some(agent_id(&child)));
        event.background = count(&snapshot["background"]);
        self.emit(event);
    }

    fn plan(&mut self, session: &SessionId, update: &Value) {
        let plan = update.get("plan").unwrap_or(update);
        let id = digest(session, "plan", plan["planId"].as_str().unwrap_or(""));
        let removed = update["sessionUpdate"] == "plan_removed";
        if removed {
            if !self.plans.remove(&id) {
                return;
            }
        } else if self.plans.len() < 64 {
            self.plans.insert(id.clone());
        }
        let mut event = self.event(session, "plan", "running", Some(id));
        if removed {
            event.total = Some(0);
            event.completed = Some(0);
        } else if let Some(entries) = plan["entries"].as_array() {
            event.total = count(&plan["entries"]);
            event.completed = u32::try_from(
                entries
                    .iter()
                    .filter(|e| e["status"] == "completed")
                    .count(),
            )
            .ok();
        }
        self.emit(event);
    }
}

impl PermissionRequest {
    pub(super) fn parse(params: &Value, preview: bool) -> Option<Self> {
        let session = SessionId::parse(params["sessionId"].as_str()?).ok()?;
        let tool = if preview {
            if params["subject"]["type"] != "tool_call" {
                return None;
            }
            &params["subject"]["toolCall"]
        } else {
            &params["toolCall"]
        };
        let call = tool["toolCallId"].as_str().filter(|s| !s.is_empty())?;
        let kind = [
            "read",
            "edit",
            "delete",
            "move",
            "search",
            "execute",
            "think",
            "fetch",
            "switch_mode",
        ]
        .into_iter()
        .find(|k| Some(*k) == tool["kind"].as_str())
        .unwrap_or("other");
        Some(Self {
            id: digest(&session, "tool", call),
            session,
            kind,
        })
    }
}
