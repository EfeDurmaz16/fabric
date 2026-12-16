//! The `Harness` trait and the values that cross it.
//!
//! Invariant: the core drives every harness through this trait alone. It
//! learns whether the binary is installed, hands over a workspace and a
//! session, and gets back a manifest, a restore report or a running process
//! handle. No vendor type crosses the boundary, and no value of these types
//! can describe a process that does not exist.

use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use fabric_core::BoxFuture;
use fabric_core::env::EnvVarName;
use fabric_core::harness::HarnessKind;
use fabric_core::session::SessionId;
use tokio::process::Child;

use crate::error::HarnessError;
use crate::manifest::StateManifest;

/// An installed harness binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Installed {
    /// The binary that was found.
    pub path: PathBuf,
    /// The version it reported, such as `2.1.294`; `None` when the binary
    /// answered `--version` with no version in it.
    pub version: Option<String>,
    /// Its whole `--version` output, trimmed.
    pub raw: String,
}

/// The most characters a model name may have.
pub const MAX_MODEL_NAME_LEN: usize = 128;

/// Why a model name was refused.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelNameError {
    /// The name is empty or longer than `MAX_MODEL_NAME_LEN`.
    #[error("model name must have 1 to {MAX_MODEL_NAME_LEN} characters")]
    Length,
    /// A character outside `[A-Za-z0-9._:/@[]-]`, or a leading `-`.
    #[error("model name has an invalid character at index {index}")]
    BadChar {
        /// Zero-based index of the offending character.
        index: usize,
    },
}

/// A model name passed to a harness, such as `opus` or `o3`: safe on a
/// command line and inside a quoted TOML string.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelName(String);

impl ModelName {
    /// Checks `text` against the rules and wraps it.
    pub fn parse(text: &str) -> Result<Self, ModelNameError> {
        if text.is_empty() || text.chars().count() > MAX_MODEL_NAME_LEN {
            return Err(ModelNameError::Length);
        }
        let bad = text.char_indices().find(|(i, c)| {
            !(c.is_ascii_alphanumeric()
                || matches!(c, '.' | '_' | ':' | '/' | '@' | '[' | ']' | '-'))
                || (*i == 0 && *c == '-')
        });
        if let Some((index, _)) = bad {
            return Err(ModelNameError::BadChar { index });
        }
        Ok(ModelName(text.to_owned()))
    }

    /// The name as given.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// How to start a session, and where its input and output go. A headless
/// run reads its first message from the command line, so it cannot be
/// built without one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Launch {
    /// In the user's terminal: stdin, stdout and stderr are inherited.
    Interactive {
        /// The session to continue; a new one when `None`.
        resume: Option<SessionId>,
        /// A first message to send, when there is one.
        prompt: Option<String>,
    },
    /// Without a terminal: no stdin, stdout and stderr captured on the
    /// handle. An ACP agent speaks its protocol on these pipes, so for it
    /// the protocol client owns them and they are not on the handle.
    Headless {
        /// The session to continue; a new one when `None`.
        resume: Option<SessionId>,
        /// The first message.
        prompt: String,
    },
}

impl Launch {
    /// The session to continue, if any.
    #[must_use]
    pub fn resume(&self) -> Option<&SessionId> {
        match self {
            Launch::Interactive { resume, .. } | Launch::Headless { resume, .. } => resume.as_ref(),
        }
    }

    /// The first message, if any.
    #[must_use]
    pub fn prompt(&self) -> Option<&str> {
        match self {
            Launch::Interactive { prompt, .. } => prompt.as_deref(),
            Launch::Headless { prompt, .. } => Some(prompt),
        }
    }

    /// True for a run without a terminal.
    #[must_use]
    pub fn is_headless(&self) -> bool {
        matches!(self, Launch::Headless { .. })
    }
}

/// A setting a launch can pass to a harness so that a session continues
/// as it ran: what the session needs, not what the node happens to have
/// configured (gate finding F10a).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingName {
    /// The model.
    Model,
    /// The provider that serves the model, such as Codex's `openai`.
    Provider,
    /// The reasoning effort.
    Effort,
    /// The sandbox commands run in.
    Sandbox,
    /// What a sandbox lets commands write beyond the workspace.
    WritableRoots,
    /// Whether a sandbox lets commands reach the network.
    NetworkAccess,
    /// When the harness asks before it runs a command.
    Approval,
    /// Who answers what the harness asks: the user, or a reviewer model.
    Reviewer,
    /// The agent profile the session runs as, such as OpenCode's `build`.
    Agent,
    /// The conversation itself, which a harness whose store cannot travel
    /// (Cursor) leaves on the node that wrote it.
    Chat,
}

impl std::fmt::Display for SettingName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            SettingName::Model => "model",
            SettingName::Provider => "model provider",
            SettingName::Effort => "effort",
            SettingName::Sandbox => "sandbox",
            SettingName::WritableRoots => "writable roots",
            SettingName::NetworkAccess => "network access",
            SettingName::Approval => "approval",
            SettingName::Reviewer => "approvals reviewer",
            SettingName::Agent => "agent",
            SettingName::Chat => "chat",
        })
    }
}

/// Where a setting a launch passed came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The session records it: the last turn ran with it.
    Session,
    /// The adapter was configured with it; it wins over the session.
    Pinned,
}

/// A setting a launch passed to the harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PassedSetting {
    /// Which setting.
    pub name: SettingName,
    /// Its value, as the harness spells it.
    pub value: String,
    /// Where it came from.
    pub origin: Origin,
}

/// The most characters of a recorded value a report shows.
#[cfg(any(
    feature = "claude",
    feature = "codex",
    feature = "cursor",
    feature = "gemini",
    feature = "opencode",
    feature = "pi"
))]
const SHOWN_VALUE_LEN: usize = 64;

/// A setting the session records, or the adapter was configured with
/// (`Origin::Pinned`), that a launch did not pass, so the harness falls
/// back to this node's own configuration for it. A pinned approval policy
/// on a headless Codex launch is one: `codex exec` sets its own.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotCarried {
    /// Which setting.
    pub name: SettingName,
    /// The recorded value, cut to 64 characters with control characters
    /// replaced, because it comes from a file and is printed to a terminal.
    pub value: String,
    /// Why it was not passed.
    pub reason: String,
}

/// `text` as a terminal may show it: cut to 64 characters, with `...`
/// after a cut, and every control character replaced by `?`. Text that
/// comes from a file that travelled goes through this before an error or
/// a note prints it.
#[cfg(any(
    feature = "claude",
    feature = "codex",
    feature = "cursor",
    feature = "gemini",
    feature = "opencode",
    feature = "pi"
))]
pub(crate) fn shown(text: &str) -> String {
    let mut shown: String = text
        .chars()
        .take(SHOWN_VALUE_LEN)
        .map(|c| if c.is_control() { '?' } else { c })
        .collect();
    if text.chars().count() > SHOWN_VALUE_LEN {
        shown.push_str("...");
    }
    shown
}

impl NotCarried {
    /// A setting left out, with its recorded value made safe to print.
    #[cfg(any(
        feature = "claude",
        feature = "codex",
        feature = "cursor",
        feature = "gemini",
        feature = "opencode",
        feature = "pi"
    ))]
    pub(crate) fn new(name: SettingName, value: &str, reason: impl Into<String>) -> Self {
        NotCarried {
            name,
            value: shown(value),
            reason: reason.into(),
        }
    }
}

/// One setting as a session records it, read by an adapter before a resume.
#[cfg(any(feature = "claude", feature = "codex"))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) enum Recorded<T> {
    /// Recorded with a value Fabric carries.
    Carried(T),
    /// Recorded with a value Fabric does not carry.
    NotCarried {
        /// The value as recorded, or its JSON when it is not a string.
        value: String,
        /// Why it is not carried.
        reason: String,
    },
    /// Not recorded: no turn ran yet, or the record leaves the field out.
    #[default]
    Absent,
}

/// What a launch passed to the harness beyond the session, and what the
/// session records that it left out, so the caller can say both.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LaunchSettings {
    /// The settings passed, in the order the harness got them.
    pub passed: Vec<PassedSetting>,
    /// The recorded settings left out, each with why.
    pub not_carried: Vec<NotCarried>,
}

/// Structural progress on a live turn. No agent-supplied labels or content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnActivity {
    /// The observed entity: turn, agent, tool, plan or permission.
    pub kind: &'static str,
    /// Normalized foreground state, or unknown when unconfirmed.
    pub state: &'static str,
    /// Opaque digest identifying the entity within this turn.
    pub id: Option<String>,
    /// Digest of the owning child session. Absent for the root.
    pub parent: Option<String>,
    /// Number of completed plan items, if described.
    pub completed: Option<u32>,
    /// Number of plan items, if described.
    pub total: Option<u32>,
    /// Number of background tasks. Absence means unreported.
    pub background: Option<u32>,
}

/// What an adapter that speaks to its harness over a protocol on its
/// stdio says about the turn a launch started, as the turn goes on
/// (`Running::take_turn`). An ACP agent is one: its standard output is
/// the protocol, so the caller cannot read the turn from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEvent {
    /// The session the turn runs in, once the harness has opened or
    /// continued it. A new session is known only then, after `release`.
    Session(SessionId),
    /// Best-effort structural progress, never a permission grant.
    Activity(TurnActivity),
    /// The turn ended: its session, its answer, and why it failed when it
    /// did. Nothing follows it.
    Ended(TurnReport),
}

/// The events of the turn a launch started, in order (`TurnEvent`).
#[derive(Debug)]
pub struct TurnFeed {
    events: tokio::sync::mpsc::Receiver<TurnEvent>,
}

impl TurnFeed {
    /// A feed and the sender its adapter's driver writes to.
    #[cfg(feature = "acp")]
    pub(crate) fn channel() -> (tokio::sync::mpsc::Sender<TurnEvent>, Self) {
        // Progress leaves one slot for Ended even if nobody consumes the feed.
        let (sender, events) = tokio::sync::mpsc::channel(128);
        (sender, TurnFeed { events })
    }

    /// The next event; `None` once the driver is gone, after `Ended` or
    /// when the handle was dropped before `release`.
    pub async fn next(&mut self) -> Option<TurnEvent> {
        self.events.recv().await
    }
}

/// A harness process this node started, in a process group of its own.
/// Only this crate builds one, from a child it spawned, so the pid is
/// real and is also the process group id.
///
/// Every launch starts held: a trampoline, which waits before it execs
/// the harness, so nothing of the harness runs before the caller has
/// recorded it with the node (issue #17), and a harness wired to the
/// user's terminal never touches it before its group owns it. The handle
/// comes back while the trampoline still starts, so the caller records the
/// pid meanwhile, makes the group the terminal's foreground group when
/// `takes_terminal` says so, then calls `release`, which lets the harness
/// start as soon as the trampoline is ready (`process::spawn`). Dropping a
/// handle that is still held kills its group: nothing of the harness ran,
/// and nothing else could let it go on. A handle whose trampoline the
/// caller has reaped already signals nothing.
pub struct Running {
    pid: NonZeroU32,
    session: Option<SessionId>,
    child: Child,
    held: bool,
    terminal: bool,
    /// The trampoline's hold, which `release` ends and which opens a
    /// driver's gate once the harness may run.
    hold: crate::process::Hold,
    turn: Option<TurnFeed>,
    settings: LaunchSettings,
    version: Option<crate::version::HarnessVersion>,
}

impl std::fmt::Debug for Running {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Running")
            .field("pid", &self.pid)
            .field("session", &self.session)
            .field("held", &self.held)
            .field("terminal", &self.terminal)
            .field("turn", &self.turn.is_some())
            .field("settings", &self.settings)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // A trampoline its caller has reaped already led its group alone,
        // since nothing of the harness ran, so the group went with it, and
        // its id may name another process's group by now. `id` is `None`
        // once the child has been waited for.
        if self.held && self.child.id().is_some() {
            crate::process::kill_held_group(self.pid);
        }
    }
}

impl Running {
    /// Wraps a child that `process::spawn` started held in a new process
    /// group.
    #[cfg(any(
        feature = "acp",
        feature = "claude",
        feature = "codex",
        feature = "cursor",
        feature = "gemini",
        feature = "opencode",
        feature = "pi"
    ))]
    pub(crate) fn new(session: Option<SessionId>, spawned: crate::process::Spawned) -> Self {
        Running {
            pid: spawned.pid,
            session,
            child: spawned.child,
            held: true,
            terminal: spawned.wiring == crate::process::Wiring::Terminal,
            hold: spawned.hold,
            turn: None,
            settings: LaunchSettings::default(),
            version: None,
        }
    }

    /// Opens `gate` once `release` lets the harness run, and hands `turn`
    /// to the caller (`take_turn`). A hold that fails closes the gate
    /// unopened.
    #[cfg(feature = "acp")]
    pub(crate) fn with_driver(
        mut self,
        gate: tokio::sync::oneshot::Sender<()>,
        turn: TurnFeed,
    ) -> Self {
        self.hold.open_on_release(gate);
        self.turn = Some(turn);
        self
    }

    /// Waits until a trampoline held by a stop has stopped or its hold
    /// failed; at once for any other.
    #[cfg(all(
        test,
        any(
            feature = "acp",
            feature = "claude",
            feature = "codex",
            feature = "opencode",
            feature = "pi"
        )
    ))]
    pub(crate) async fn hold_settled(&self) {
        self.hold.settled().await;
    }

    /// Names the session the process continues, once it is known.
    #[cfg(feature = "acp")]
    pub(crate) fn set_session(&mut self, session: SessionId) {
        self.session = Some(session);
    }

    /// Records the version the launch asked of the binary it started.
    #[cfg(any(feature = "codex", feature = "gemini", feature = "opencode"))]
    pub(crate) fn with_version(mut self, version: Option<crate::version::HarnessVersion>) -> Self {
        self.version = version;
        self
    }

    /// The version the binary reported when the launch asked it, in the
    /// directory and environment it then started it in, before it
    /// started: the version that now runs the session. `None` when the
    /// launch did not ask, as on a new session. A Codex resume writes no
    /// version into the rollout, so the node keeps this one as the
    /// session's known writer (`Codex::with_known_writer`).
    #[must_use]
    pub fn version(&self) -> Option<&crate::version::HarnessVersion> {
        self.version.as_ref()
    }

    /// Records what the launch passed and left out.
    #[cfg(any(
        feature = "claude",
        feature = "codex",
        feature = "cursor",
        feature = "gemini",
        feature = "opencode",
        feature = "pi"
    ))]
    pub(crate) fn with_settings(mut self, settings: LaunchSettings) -> Self {
        self.settings = settings;
        self
    }

    /// What the launch passed to the harness beyond the session, and what
    /// the session records that it left out.
    #[must_use]
    pub fn settings(&self) -> &LaunchSettings {
        &self.settings
    }

    /// True until `release`: the harness waits before its exec.
    #[must_use]
    pub fn is_held(&self) -> bool {
        self.held
    }

    /// True when the harness is wired to the user's terminal
    /// (`Launch::Interactive`), so the caller makes its group the
    /// terminal's foreground group before `release`.
    #[must_use]
    pub fn takes_terminal(&self) -> bool {
        self.terminal
    }

    /// Lets the harness start; the trampoline then execs it. Call it once
    /// the node has recorded the pid and, when `takes_terminal`, the group
    /// is the terminal's foreground group. It may come before the
    /// trampoline is ready: a headless or ACP harness's trampoline reads
    /// the line this writes whenever its shell gets to it, and a terminal
    /// harness's group is continued once its trampoline has stopped. A
    /// harness released already is left alone.
    ///
    /// It fails when the trampoline is gone, ended before its stop, did not
    /// stop within its deadline, or could not be continued; its group is
    /// then killed and the harness never ran. A hold that fails after a
    /// release that was kept kills the group the same way, and the caller
    /// sees the trampoline's end where it would have seen the harness's.
    ///
    /// An ACP agent gets its first message only now: the adapter's driver
    /// waits for this before the handshake, then opens or continues the
    /// session and sends the prompt, and tells the caller through
    /// `take_turn`.
    pub fn release(&mut self) -> Result<(), HarnessError> {
        self.hold.release()?;
        self.held = false;
        Ok(())
    }

    /// The events of the turn the launch started, for an adapter that
    /// drives its harness over a protocol (an ACP agent); `None` for one
    /// whose turn its caller reads from the harness's own output, and
    /// once taken.
    pub fn take_turn(&mut self) -> Option<TurnFeed> {
        self.turn.take()
    }

    /// The process id, which is also the id of the process group the
    /// process leads.
    #[must_use]
    pub fn pid(&self) -> NonZeroU32 {
        self.pid
    }

    /// The session the process continues: known at launch, except for a
    /// new ACP session, which the turn's feed names once the agent runs.
    #[must_use]
    pub fn session(&self) -> Option<&SessionId> {
        self.session.as_ref()
    }

    /// The child process. Its stdout and stderr are set for a
    /// `Launch::Headless` run, except for an ACP agent, whose pipes the
    /// protocol client holds (`AcpHarness::launch_acp` returns that client).
    pub fn child_mut(&mut self) -> &mut Child {
        &mut self.child
    }
}

/// The most bytes of a turn's answer a report holds: the longest line a
/// headless Claude or Codex run prints its answer on, which the CLI reads
/// whole or not at all. An ACP agent's answer arrives in chunks, of any
/// number, so its driver keeps the first `MAX_ANSWER` bytes and counts
/// the rest in `TurnReport::answer_left_out`.
pub const MAX_ANSWER: usize = 16 * 1024 * 1024;

/// What a headless run printed about its turn, as its adapter reads it
/// line by line (`ClaudeCode::read_headless_line`,
/// `Codex::read_headless_line`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TurnReport {
    /// The session the harness says the turn ran in.
    pub session: Option<SessionId>,
    /// The last answer of the turn, at most `MAX_ANSWER` bytes.
    pub answer: Option<String>,
    /// Bytes of the answer left out after its first `MAX_ANSWER`, which
    /// only an ACP agent's driver counts; zero when nothing was.
    pub answer_left_out: u64,
    /// Why the turn failed, when the harness says it did.
    pub failure: Option<String>,
}

impl TurnReport {
    /// Takes `text` as the session the turn ran in. Returns true when it
    /// names a valid session other than the one already held; an id that
    /// does not parse is logged and left out.
    #[cfg(any(
        feature = "claude",
        feature = "codex",
        feature = "cursor",
        feature = "gemini",
        feature = "opencode",
        feature = "pi"
    ))]
    pub(crate) fn note_session(&mut self, text: Option<&str>) -> bool {
        let Some(text) = text else {
            return false;
        };
        match SessionId::parse(text) {
            Ok(session) if self.session.as_ref() != Some(&session) => {
                self.session = Some(session);
                true
            }
            Ok(_) => false,
            Err(e) => {
                tracing::warn!(error = %e, "a headless run named a session id that is not valid");
                false
            }
        }
    }
}

/// How faithfully a continuation carries a session on, from highest. The
/// four names are the stored names of the managed continuation's
/// `Fidelity` (`fabric_core::managed::package` on the M5 branch, ADR 0024)
/// and of the Portable Session Format (ADR 0029); this crate declares what
/// an adapter can reach (`Harness::fidelity`) and what a restore reached
/// (`Restored::fidelity`) in the same words, so nobody keeps two
/// vocabularies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Fidelity {
    /// The adapter restores the captured session and the harness continues
    /// it under the same session id.
    NativeSession,
    /// The harness continues the captured conversation in a new session of
    /// its own: the state was imported, or replayed, and the id changed.
    /// `Restored::session` names the new one.
    NewNativeSessionWithPackage,
    /// Only the workspace is restored; the harness starts a new session
    /// with no transcript, because its store cannot be carried.
    WorkspaceOnly,
    /// The harness cannot be carried at all; the adapter refuses with a
    /// reason. Never a declared ceiling of an adapter that exists.
    Unsupported,
}

impl Fidelity {
    /// The stored name: `native_session`, `new_native_session_with_package`,
    /// `workspace_only` or `unsupported`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Fidelity::NativeSession => "native_session",
            Fidelity::NewNativeSessionWithPackage => "new_native_session_with_package",
            Fidelity::WorkspaceOnly => "workspace_only",
            Fidelity::Unsupported => "unsupported",
        }
    }
}

impl std::fmt::Display for Fidelity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// What a restore placed on this node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Restored {
    /// The manifest that was restored.
    pub manifest: StateManifest,
    /// Every file that was placed or found already equal, in order.
    pub placed: Vec<PathBuf>,
    /// The session the harness continues on this node: the manifest's,
    /// unless the harness minted a new id when the adapter handed it the
    /// state (OpenCode's `import`), in which case the node records this
    /// one and the next capture takes it.
    pub session: SessionId,
    /// What this restore reached: `NativeSession` when `session` is the
    /// manifest's and the harness reads the placed files as its own;
    /// `NewNativeSessionWithPackage` when the id changed. Never above the
    /// adapter's `Harness::fidelity`.
    pub fidelity: Fidelity,
}

/// An agent that can be captured, restored and started (ADR 0006).
///
/// `capture` and `restore` copy files on a blocking thread. Dropping their
/// future (a timeout, a Ctrl-C) does not stop that copy, so a caller must
/// await them to completion and must not `launch` the same session until
/// they have returned: a restore still renaming files over a transcript
/// would race the harness that appends to it.
pub trait Harness: Send + Sync {
    /// Which harness this is.
    fn kind(&self) -> HarnessKind;

    /// The highest fidelity this adapter reaches for a session it captures
    /// and restores, declared once per adapter and true before any
    /// refusal: the node, the README table and a client can say it without
    /// running anything. A restore reports what it actually reached in
    /// `Restored::fidelity`, which is never above this.
    fn fidelity(&self) -> Fidelity;

    /// Finds the binary and its version; `None` when it is not installed.
    fn detect(&self) -> BoxFuture<'_, Result<Option<Installed>, HarnessError>>;

    /// Copies everything `session` needs to continue into `out`, redacted,
    /// and writes the manifest there. The harness must not be running.
    /// `out` belongs to the capture: a file in it that the new manifest
    /// does not list, such as one an earlier capture left, is removed.
    fn capture<'a>(
        &'a self,
        workspace: &'a Path,
        session: &'a SessionId,
        out: &'a Path,
    ) -> BoxFuture<'a, Result<StateManifest, HarnessError>>;

    /// Records that the capture which produced `manifest` has left this
    /// node. The core calls it once the snapshot that holds the capture is
    /// published. Until then restore treats this node's rewritable files
    /// as never having left, so a failed publish followed by a restore of
    /// an older snapshot cannot overwrite them. Confirming twice is a no-op.
    fn confirm_departure<'a>(
        &'a self,
        manifest: &'a StateManifest,
    ) -> BoxFuture<'a, Result<(), HarnessError>>;

    /// Places a captured state tree where this harness expects it on this
    /// node. Refuses a workspace or home other than the ones captured
    /// (ADR 0011), any file outside the places the adapter itself
    /// captures, and a restore while the harness writes the same session.
    fn restore<'a>(
        &'a self,
        workspace: &'a Path,
        state: &'a Path,
    ) -> BoxFuture<'a, Result<Restored, HarnessError>>;

    /// Starts the harness in `workspace` with `env`, minus the markers of
    /// any Claude Code or Codex session this process runs under, so the
    /// harness never acts as that session's child (ADR 0006).
    fn launch<'a>(
        &'a self,
        workspace: &'a Path,
        launch: Launch,
        env: &'a [(EnvVarName, String)],
    ) -> BoxFuture<'a, Result<Running, HarnessError>>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_names_are_plain_tokens() {
        for good in [
            "opus",
            "o3",
            "claude-opus-4-1[1m]",
            "gpt-5.1-codex",
            "us.anthropic.x:0",
        ] {
            assert!(ModelName::parse(good).is_ok(), "{good}");
        }
        for bad in ["", "-p", "a b", "a\"b", "a\\b", "a=b", "x\n"] {
            assert!(ModelName::parse(bad).is_err(), "{bad:?}");
        }
    }

    /// A recorded value is printed to the user's terminal, and it comes
    /// from a file that travelled, so an escape sequence in it must not
    /// reach the terminal and a long one is cut.
    #[cfg(any(
        feature = "claude",
        feature = "codex",
        feature = "opencode",
        feature = "pi"
    ))]
    #[test]
    fn a_value_left_out_is_shown_without_control_characters_and_cut() {
        let left = NotCarried::new(SettingName::Model, "a\u{1b}[2Jb\nc", "why");
        assert_eq!(left.value, "a?[2Jb?c");
        let long = "m".repeat(SHOWN_VALUE_LEN + 1);
        let left = NotCarried::new(SettingName::Model, &long, "why");
        assert_eq!(left.value, format!("{}...", "m".repeat(SHOWN_VALUE_LEN)));
    }
}
