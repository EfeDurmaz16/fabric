//! Redacted activity from a runner, distinct from a grant or outcome.
use serde::{Deserialize, Serialize};

/// The latest foreground signal. Silence implies no particular kind of wait.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    /// No observation or a gap.
    #[default]
    Unknown,
    /// Foreground work has stopped, possibly with background work.
    Idle,
    /// Foreground work, no more specific phase available.
    Running,
    /// The agent wants user action.
    RequiresAction,
    /// The harness explicitly reported waiting for inference.
    WaitingForModel,
    /// Receiving a response.
    Generating,
    /// A tool is running.
    ExecutingTool,
    /// A decision is pending.
    WaitingForPermission,
    /// A question is pending.
    WaitingForInput,
    /// Sign in is required.
    WaitingForAuth,
    /// An upstream task has not completed.
    WaitingForDependency,
    /// Saving a checkpoint.
    Checkpointing,
    /// Restoring a checkpoint.
    Restoring,
}

/// A pseudonymous session, scoped by the enclosing grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentChild {
    /// Digest of the local session identifier.
    pub id: String,
    /// None for a direct child.
    pub parent: Option<String>,
    /// Last reported foreground state.
    pub state: AgentState,
}

/// An individual pending request. No command or arguments are transmitted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPermission {
    /// Random, non-reusable request nonce.
    pub request: String,
    /// Tool category, never an arbitrary tool name.
    pub kind: String,
}

/// A single permission answer, transported only with a live grant verdict.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDecision {
    /// The nonce to match before delivery.
    pub request: String,
    /// True only for a one-time approval.
    pub allow: bool,
}

/// A replaceable observation. The envelope supplies the exact grant.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentActivity {
    /// Monotonic per grant. Gaps mean intervening samples were not delivered.
    pub seq: u64,
    /// Time from harness launch to the last event.
    pub elapsed_ms: u64,
    /// Foreground state only.
    pub state: AgentState,
    /// Independently running operations reported by the agent.
    pub background: u32,
    /// Child sessions in announcement order.
    pub children: Vec<AgentChild>,
    /// Finished plan entries, if supplied.
    pub plan_done: Option<u32>,
    /// Number of plan entries, if supplied.
    pub plan_total: Option<u32>,
    /// Current approval, if any.
    pub permission: Option<AgentPermission>,
}

fn digest(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

impl AgentActivity {
    /// Bound a peer's snapshot and reject cycles, duplicates and free text.
    #[must_use]
    pub fn valid(&self) -> bool {
        self.seq != 0
            && self.children.len() <= 32
            && match (self.plan_done, self.plan_total) {
                (None, None) => true,
                (Some(done), Some(total)) => done <= total,
                _ => false,
            }
            && self.permission.as_ref().is_none_or(|p| {
                self.state == AgentState::WaitingForPermission
                    && digest(&p.request)
                    && matches!(
                        p.kind.as_str(),
                        "read"
                            | "edit"
                            | "delete"
                            | "move"
                            | "search"
                            | "execute"
                            | "think"
                            | "fetch"
                            | "switch_mode"
                            | "other"
                    )
            })
            && self.children.iter().enumerate().all(|(i, c)| {
                digest(&c.id)
                    && !self.children[..i].iter().any(|x| x.id == c.id)
                    && c.parent
                        .as_ref()
                        .is_none_or(|p| self.children[..i].iter().any(|x| &x.id == p))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hierarchy_requires_known_parents_and_unique_ids() {
        let mut a = AgentActivity {
            seq: 1,
            ..AgentActivity::default()
        };
        let mut child = AgentChild {
            id: "a".repeat(32),
            parent: None,
            state: AgentState::Idle,
        };
        a.children.push(child.clone());
        child.parent = Some(child.id.clone());
        a.children.push(child.clone());
        assert!(!a.valid());
        a.children[1].id = "b".repeat(32);
        assert!(a.valid());
        a.children.reverse();
        assert!(!a.valid());
        a.children.clear();
        a.permission = Some(AgentPermission {
            request: "c".repeat(32),
            kind: "execute".into(),
        });
        assert!(!a.valid());
        a.state = AgentState::WaitingForPermission;
        assert!(a.valid());
        a.permission.as_mut().unwrap().kind = "private text".into();
        assert!(!a.valid());
    }
}
