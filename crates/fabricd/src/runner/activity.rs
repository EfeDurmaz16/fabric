//! Advisory, runner-local activity. Never a receipt, heartbeat or grant.
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use fabric_client::api::{ActivityKind, FirstActivity, ManagedJob};
use fabric_core::id::NodeId;
use fabric_core::managed::{GrantToken, launch::AgentState};
use fabric_core::session::SessionId;
use fabric_harness::{TurnReport, codex::Codex};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};

const RETAINED: usize = 1024;
const MAX_EVENTS: u16 = 128;
const MAX_LINE: usize = 256 * 1024;

#[derive(Clone, Default)]
pub(crate) struct Recent(
    Arc<Mutex<VecDeque<(GrantToken, FirstActivity)>>>,
    pub(super) super::awareness::Latest,
);

impl Recent {
    fn get(&self, token: GrantToken) -> Option<FirstActivity> {
        self.0
            .lock()
            .ok()?
            .iter()
            .rev()
            .find_map(|&(key, event)| (key == token).then_some(event))
    }
}

impl super::Runner {
    pub(crate) fn annotate_activity(&self, node: NodeId, job: &mut ManagedJob) {
        self.first_activity.annotate(node, job);
    }

    /// The activity alone, for a read on the authority's thread: a node or
    /// a runner dropped there last would wait for that thread's own end.
    pub(crate) fn activity(&self) -> Recent {
        self.first_activity.clone()
    }
}

impl Recent {
    pub(crate) fn annotate(&self, node: NodeId, job: &mut ManagedJob) {
        if let Some(primary) = job
            .attempts
            .iter_mut()
            .rev()
            .find(|a| a.task == job.primary_task)
            && matches!(
                primary.status.as_str(),
                "running" | "succeeded" | "failed" | "cancelled"
            )
        {
            let token = GrantToken {
                job: job.job,
                attempt: primary.attempt,
                generation: primary.generation,
            };
            if primary.assigned_runner == Some(node) {
                primary.first_activity = self.get(token);
            }
            if primary.status == "running" {
                primary.activity = self.current(&token);
            }
        }
    }
}

/// Optional explicit hints from an operator-controlled wrapper. Ordinary
/// Codex JSON cannot tell a tool gap from a wait for model capacity.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Hint {
    #[serde(rename = "type")]
    tag: String,
    state: AgentState,
    background: u32,
    quiescent: bool,
}

fn hint(line: &str) -> Option<AgentState> {
    if line.len() > 256 || !line.contains("fabric.activity") {
        return None;
    }
    let h: Hint = serde_json::from_str(line).ok()?;
    if h.tag != "fabric.activity" {
        return None;
    }
    Some(match h.state {
        AgentState::Idle if h.quiescent && h.background == 0 => AgentState::Idle,
        AgentState::WaitingForModel if !h.quiescent && h.background == 0 => {
            AgentState::WaitingForModel
        }
        _ => AgentState::Running,
    })
}

/// Reads a Codex turn to its end and returns the failure it printed, if any.
pub(super) async fn capture_codex(
    stdout: impl AsyncRead + Unpin,
    capturer: &crate::capturer::NodeCapturer,
    recent: Option<&Recent>,
    token: GrantToken,
    start: Instant,
) -> Option<String> {
    let stream = std::env::var("FABRIC_ACTIVITY_STREAM").as_deref() == Ok("1");
    let hints = std::env::var("FABRIC_ACTIVITY_HINTS").as_deref() == Ok("1");
    drain_codex(
        stdout,
        |line| {
            if hints
                && let Some(phase) = hint(line)
                && let Some(store) = recent
            {
                store.phase(token, start, phase);
            }
        },
        true,
        |id| capturer.set_session(token.attempt, id),
        |sequence, kind| {
            if let Some(store) = recent {
                store.phase(
                    token,
                    start,
                    match kind {
                        ActivityKind::AgentMessage => AgentState::Generating,
                        ActivityKind::ToolStarted => AgentState::ExecutingTool,
                        ActivityKind::ToolCompleted => AgentState::Running,
                    },
                );
            }
            if stream || sequence == 1 {
                record(recent, token, start, sequence, kind);
            }
        },
    )
    .await
}

fn record(
    recent: Option<&Recent>,
    token: GrantToken,
    start: Instant,
    sequence: u16,
    kind: ActivityKind,
) {
    let launch_elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
    if sequence > 1 {
        tracing::info!(job = %token.job, attempt = %token.attempt, generation = token.generation.get(),
            activity = ?kind, launch_elapsed_ms, sequence, "managed activity");
        return;
    }
    if let Some(recent) = recent
        && let Ok(mut entries) = recent.0.lock()
    {
        if entries.len() == RETAINED {
            entries.pop_front();
        }
        entries.push_back((
            token,
            FirstActivity {
                kind,
                launch_elapsed_ms,
            },
        ));
    }
    // Remote runners can expose this same milestone in their private daemon log.
    tracing::info!(job = %token.job, attempt = %token.attempt, generation = token.generation.get(),
        activity = ?kind, launch_elapsed_ms, "managed first activity");
}

fn classify(line: &str) -> Option<ActivityKind> {
    let event: serde_json::Value = serde_json::from_str(line).ok()?;
    let item = &event["item"];
    match (event["type"].as_str()?, item["type"].as_str()?) {
        ("item.completed", "agent_message") if !item["text"].as_str()?.trim().is_empty() => {
            Some(ActivityKind::AgentMessage)
        }
        (phase, "command_execution" | "mcp_tool_call" | "web_search" | "file_change") => {
            match phase {
                "item.started" => Some(ActivityKind::ToolStarted),
                "item.completed" => Some(ActivityKind::ToolCompleted),
                _ => None,
            }
        }
        _ => None,
    }
}

/// Read each event once from the existing stdout pipe. Discard the rest of an
/// oversized frame through its newline, including any JSON-looking suffix.
/// Past the event limit only the failure of the turn, its last event, counts.
async fn drain_codex(
    stdout: impl AsyncRead + Unpin,
    mut signal: impl FnMut(&str),
    stream: bool,
    mut session: impl FnMut(SessionId),
    mut activity: impl FnMut(u16, ActivityKind),
) -> Option<String> {
    let mut failure = None;
    let mut input = BufReader::new(stdout);
    let mut bytes = Vec::new();
    let limit = if stream { MAX_EVENTS } else { 1 };
    let mut seen = 0;
    let mut named = false;
    let mut skipping = false;
    loop {
        bytes.clear();
        match (&mut input)
            .take((MAX_LINE + 1) as u64)
            .read_until(b'\n', &mut bytes)
            .await
        {
            Err(_) | Ok(0) => return failure,
            Ok(n) if skipping || n > MAX_LINE => {
                skipping = bytes.last() != Some(&b'\n');
                continue;
            }
            Ok(_) => {}
        }
        let Ok(line) = std::str::from_utf8(&bytes) else {
            continue;
        };
        if line.contains("turn.failed") {
            let mut report = TurnReport::default();
            Codex::read_headless_line(&mut report, line);
            failure = report.failure.or(failure);
        }
        if seen >= limit && named {
            continue;
        }
        signal(line);
        if !named {
            let mut report = TurnReport::default();
            if Codex::read_headless_line(&mut report, line)
                && let Some(id) = report.session
            {
                session(id);
                named = true;
            }
        }
        if seen < limit
            && let Some(kind) = classify(line)
        {
            seen += 1;
            activity(seen, kind);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fabric_core::id::JobId;
    use fabric_core::managed::{AttemptId, Generation};
    use tokio::io::AsyncWriteExt;

    #[test]
    fn no_wait_from_plain_output_or_unsafe_hints() {
        assert_eq!(hint(r#"{"type":"turn.started"}"#), None);
        assert_eq!(
            hint(r#"{"type":"fabric.activity","state":"idle","quiescent":false,"background":0}"#),
            Some(AgentState::Running)
        );
        assert_eq!(
            hint(
                r#"{"type":"fabric.activity","state":"waiting_for_model","quiescent":false,"background":1}"#
            ),
            Some(AgentState::Running)
        );
        assert_eq!(
            hint(
                r#"{"type":"fabric.activity","state":"waiting_for_model","quiescent":false,"background":0}"#
            ),
            Some(AgentState::WaitingForModel)
        );
        assert_eq!(
            hint(r#"{"type":"fabric.activity","state":"idle","quiescent":true,"background":0}"#),
            Some(AgentState::Idle)
        );
    }

    #[test]
    fn ignores_setup_errors_private_text_and_unsupported_items() {
        for noise in [
            "PRIVATE_GOAL",
            r#"{"type":"thread.started","thread_id":"private"}"#,
            r#"{"type":"turn.started"}"#,
            r#"{"type":"error","message":"private"}"#,
            r#"{"type":"item.started","item":{"type":"agent_message"}}"#,
            r#"{"type":"item.completed","item":{"type":"agent_message","text":"  "}}"#,
            r#"{"type":"item.completed","item":{"type":"reasoning","text":"private"}}"#,
            r#"{"type":"item.started","item":{"type":"unknown"}}"#,
        ] {
            assert_eq!(classify(noise), None);
        }
        assert_eq!(
            classify(
                r#"{"type":"item.completed","item":{"type":"agent_message","text":"private"}}"#
            ),
            Some(ActivityKind::AgentMessage)
        );
        assert_eq!(
            classify(
                r#"{"type":"item.completed","item":{"type":"mcp_tool_call","arguments":"private"}}"#
            ),
            Some(ActivityKind::ToolCompleted)
        );
    }

    #[tokio::test]
    async fn live_before_eof_then_captures_session_and_drains_noise() {
        let (mut writer, reader) = tokio::io::duplex(1024);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(async move {
            let mut session = None;
            drain_codex(
                reader,
                |_| {},
                false,
                |id| session = Some(id),
                |seq, kind| tx.try_send((seq, kind)).unwrap(),
            )
            .await;
            session
        });
        writer.write_all(&vec![b'x'; MAX_LINE + 1]).await.unwrap();
        writer
            .write_all(
                br#"{"type":"item.completed","item":{"type":"agent_message","text":"forged"}}
"#,
            )
            .await
            .unwrap();
        writer.write_all(b"\xff\n").await.unwrap();
        writer
            .write_all(
                br#"{"type":"item.started","item":{"type":"command_execution","command":"PRIVATE"}}
"#,
            )
            .await
            .unwrap();
        let kind = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(kind, (1, ActivityKind::ToolStarted));
        writer
            .write_all(
                br#"{"type":"thread.started","thread_id":"valid"}
{"type":"item.completed","item":{"type":"agent_message","text":"private"}}
"#,
            )
            .await
            .unwrap();
        writer.write_all(&vec![b'x'; 4096]).await.unwrap();
        drop(writer);
        assert_eq!(
            task.await.unwrap(),
            Some(SessionId::parse("valid").unwrap())
        );
    }

    #[tokio::test]
    async fn opt_in_delivers_events_live_then_caps_and_keeps_draining() {
        let (mut writer, reader) = tokio::io::duplex(512);
        let (tx, mut rx) = tokio::sync::mpsc::channel(1);
        let task = tokio::spawn(drain_codex(
            reader,
            |_| {},
            true,
            |_| {},
            move |seq, kind| {
                tx.try_send((seq, kind)).unwrap();
            },
        ));
        writer
            .write_all(
                br#"{"type":"thread.started","thread_id":"valid"}
"#,
            )
            .await
            .unwrap();
        let line =
            br#"{"type":"item.started","item":{"type":"command_execution","command":"PRIVATE"}}
"#;
        for seq in 1..=MAX_EVENTS {
            writer.write_all(line).await.unwrap();
            assert_eq!(
                tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
                    .await
                    .unwrap(),
                Some((seq, ActivityKind::ToolStarted))
            );
        }
        writer.write_all(&line.repeat(32)).await.unwrap();
        drop(writer);
        task.await.unwrap();
        assert_eq!(rx.recv().await, None);
    }

    #[test]
    fn retained_events_are_bounded_and_bound_to_the_exact_local_grant() {
        let token = GrantToken {
            job: JobId::from_bytes([3; 16]),
            attempt: AttemptId::from_bytes([1; 16]),
            generation: Generation::FIRST,
        };
        let recent = Recent::default();
        let start = Instant::now();
        record(None, token, start, 1, ActivityKind::AgentMessage);
        assert_eq!(recent.get(token), None);
        record(Some(&recent), token, start, 1, ActivityKind::ToolStarted);
        record(Some(&recent), token, start, 2, ActivityKind::AgentMessage);
        assert_eq!(recent.get(token).unwrap().kind, ActivityKind::ToolStarted);
        for i in 2..=RETAINED + 1 {
            let next = GrantToken {
                generation: Generation::new(i as u64).unwrap(),
                ..token
            };
            assert!(recent.get(next).is_none());
            record(Some(&recent), next, start, 1, ActivityKind::AgentMessage);
        }
        assert_eq!(recent.get(token), None);
    }

    /// The failure is the last event of a turn, so it is found behind any
    /// number of events, and only as an event of its own.
    #[tokio::test]
    async fn the_failure_of_a_long_turn_is_returned() {
        let read = async |last: &str| {
            let item = r#"{"type":"item.completed","item":{"type":"agent_message","text":"turn.failed: no"}}"#;
            let text = format!(
                "{{\"type\":\"thread.started\",\"thread_id\":\"valid\"}}\n{}{last}\n",
                format!("{item}\n").repeat(usize::from(MAX_EVENTS) + 1),
            );
            drain_codex(text.as_bytes(), |_| {}, true, |_| {}, |_, _| {}).await
        };
        let failed = r#"{"type":"turn.failed","error":{"message":"out of quota"}}"#;
        assert_eq!(read(failed).await.as_deref(), Some("out of quota"));
        assert_eq!(read(r#"{"type":"turn.completed"}"#).await, None);
    }
}
