//! Every message of the client API (ADR 0018), as it crosses the socket.
//!
//! Invariant: a message parses into types that cannot hold an illegal
//! value: ids in their one text form, epochs of at least one, pids above
//! zero, a harness program that is a bare name, and a refusal reason that
//! agrees with its kind. Field names, tags and shapes are the wire
//! contract; `protocol/fixtures` holds an example of each, and the
//! TypeScript SDK reads the same files. What may change without bumping
//! [`API_VERSION`] is the compatibility rule of ADR 0018: new ops, new
//! optional fields, new event kinds and new refusal reasons, which a
//! reader skips or reads as `Unrecognized`.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::net::SocketAddr;
use std::num::{NonZeroU16, NonZeroU32};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use fabric_core::git::GitOid;
use fabric_core::harness::HarnessKind;
use fabric_core::id::{
    EnvSpecId, Epoch, EventId, JobId, MoveId, NodeId, RecordHash, ReviewCandidateId, SnapshotId,
};
use fabric_core::managed::review_diff::LeftOut;
use fabric_core::managed::{
    AttemptId, AttemptStatus, EventSeq, Generation, JobState, ManagedState, OperationId,
    OperationKey, TaskId, TaskKind, TaskState, WorkRevision,
};
use fabric_core::session::SessionId;
use fabric_core::version::HarnessVersion;
use serde::{Deserialize, Serialize};

use crate::text;

/// The version of the client API this crate speaks; a node answers only
/// the same number. 2 since PR 5 (2026-11-08): the closed set of harness
/// kinds grew by `opencode`, `pi`, `gemini_cli` and `cursor_agent`.
pub const API_VERSION: u32 = 2;

/// Maximum number of selections the owner accepts in one review diff request.
pub const MAX_REVIEW_BATCH: usize = 128;

/// The client's first frame on a connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    /// The api version the client speaks.
    pub api: u32,
    /// The client's name and version, such as `fabric/0.1.0`, for the node's log.
    pub client: String,
}

/// The node's answer to a hello.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HelloAnswer {
    /// The node speaks the client's api version; the client sends its request next.
    Welcome(Welcome),
    /// The node speaks another api version and closes the connection.
    Incompatible {
        /// The api version the node speaks.
        api: u32,
        /// The node's software version.
        node_version: String,
    },
}

/// What a node says about itself when it accepts a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    /// The api version the node speaks, equal to the client's.
    pub api: u32,
    /// The node's id.
    #[serde(with = "text")]
    pub node: NodeId,
    /// The node's software version.
    pub node_version: String,
    /// Every op the node serves, by name, then every optional request
    /// field it applies, such as `env.roots.cargo_home`; a client sends no
    /// other (ADR 0018, Compatibility).
    pub capabilities: Vec<String>,
}

impl Welcome {
    /// Whether the node lists `capability`, an op's name or a field's.
    #[must_use]
    pub fn lists(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|name| name == capability)
    }

    /// Whether the node lists `op` among the ops it serves.
    #[must_use]
    pub fn serves(&self, op: Op) -> bool {
        self.lists(op.name())
    }
}

/// The name of each request, which is also the kind of its reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Op {
    /// [`Request::NodeId`].
    NodeId,
    /// [`Request::NodeAdd`].
    NodeAdd,
    /// [`Request::NodeList`].
    NodeList,
    /// [`Request::NodePing`].
    NodePing,
    /// [`Request::JobNew`].
    JobNew,
    /// [`Request::JobList`].
    JobList,
    /// [`Request::JobStatus`].
    JobStatus,
    /// [`Request::JobLog`].
    JobLog,
    /// [`Request::JobRun`].
    JobRun,
    /// [`Request::JobResume`].
    JobResume,
    /// [`Request::JobSuspend`].
    JobSuspend,
    /// [`Request::JobMove`].
    JobMove,
    /// [`Request::JobSteal`].
    JobSteal,
    /// [`Request::JobDecide`].
    JobDecide,
    /// [`Request::Doctor`].
    Doctor,
    /// [`Request::HarnessStarted`].
    HarnessStarted,
    /// [`Request::HarnessSession`].
    HarnessSession,
    /// [`Request::HarnessExited`].
    HarnessExited,
    /// [`Request::LaunchCheck`].
    LaunchCheck,
    /// [`Request::ManagedCreate`].
    ManagedCreate,
    /// [`Request::ManagedCancel`].
    ManagedCancel,
    /// [`Request::ManagedStatus`].
    ManagedStatus,
    /// [`Request::ManagedList`].
    ManagedList,
    /// [`Request::JobRepair`].
    JobRepair,
    /// [`Request::JobExport`].
    JobExport,
    /// [`Request::ManagedNote`].
    ManagedNote,
    /// [`Request::ManagedCheckpoint`].
    ManagedCheckpoint,
    /// [`Request::ManagedContinue`].
    ManagedContinue,
    /// [`Request::ManagedInspect`].
    ManagedInspect,
    /// [`Request::ManagedWait`].
    ManagedWait,
    /// [`Request::ManagedDrain`].
    ManagedDrain,
    /// [`Request::ManagedPlacementPlan`].
    ManagedPlacementPlan,
    /// [`Request::ManagedSubmit`].
    ManagedSubmit,
    /// [`Request::ManagedSubmitGroup`].
    ManagedSubmitGroup,
    /// Reserve a checkpoint consumer plan.
    ManagedConsumerPlan,
    /// Admit a reserved checkpoint consumer.
    ManagedConsumerAdmit,
    /// Preview an accepted result on the local owner node.
    ManagedReviewPreview,
    /// Compare an acknowledged child with its target on the local owner node.
    ManagedReviewDiff,
    /// Compare multiple exact selections on the local owner node.
    ManagedReviewBatchDiff,
    /// Approve one exact clean Git review.
    ManagedReviewApprove,
    /// [`Request::ManagedImport`].
    ManagedImport,
    /// [`Request::FacadeMint`].
    FacadeMint,
    /// [`Request::FacadeRevoke`].
    FacadeRevoke,
    /// [`Request::FacadeCall`].
    FacadeCall,
    /// [`Request::ManagedRegister`].
    ManagedRegister,
    /// [`Request::JobExportPsf`].
    JobExportPsf,
    /// [`Request::Gc`].
    Gc,
    /// [`Request::Inspect`].
    Inspect,
    /// [`Request::AuditExport`].
    AuditExport,
    /// [`Request::ManagedSupersede`].
    ManagedSupersede,
    /// [`Request::ManagedRecover`].
    ManagedRecover,
    /// [`Request::NodeInvite`].
    NodeInvite,
    /// [`Request::NodeJoin`].
    NodeJoin,
    /// [`Request::NodeRemove`].
    NodeRemove,
    /// [`Request::NodeStop`].
    NodeStop,
    /// [`Request::Backup`].
    Backup,
    /// [`Request::Takeover`].
    Takeover,
    /// [`Request::NodeClose`].
    NodeClose,
    /// [`Request::NodeTunnel`].
    NodeTunnel,
}

impl Op {
    /// Every op of this api version.
    pub const ALL: [Op; 59] = [
        Op::NodeId,
        Op::NodeAdd,
        Op::NodeList,
        Op::NodePing,
        Op::JobNew,
        Op::JobList,
        Op::JobStatus,
        Op::JobLog,
        Op::JobRun,
        Op::JobResume,
        Op::JobSuspend,
        Op::JobMove,
        Op::JobSteal,
        Op::JobDecide,
        Op::Doctor,
        Op::HarnessStarted,
        Op::HarnessSession,
        Op::HarnessExited,
        Op::LaunchCheck,
        Op::ManagedCreate,
        Op::ManagedCancel,
        Op::ManagedStatus,
        Op::ManagedList,
        Op::JobRepair,
        Op::JobExport,
        Op::ManagedNote,
        Op::ManagedCheckpoint,
        Op::ManagedContinue,
        Op::ManagedInspect,
        Op::ManagedWait,
        Op::ManagedDrain,
        Op::ManagedPlacementPlan,
        Op::ManagedSubmit,
        Op::ManagedSubmitGroup,
        Op::ManagedConsumerPlan,
        Op::ManagedConsumerAdmit,
        Op::ManagedReviewPreview,
        Op::ManagedReviewDiff,
        Op::ManagedReviewBatchDiff,
        Op::ManagedReviewApprove,
        Op::ManagedImport,
        Op::FacadeMint,
        Op::FacadeRevoke,
        Op::FacadeCall,
        Op::ManagedRegister,
        Op::JobExportPsf,
        Op::Gc,
        Op::Inspect,
        Op::AuditExport,
        Op::ManagedSupersede,
        Op::ManagedRecover,
        Op::NodeInvite,
        Op::NodeJoin,
        Op::NodeRemove,
        Op::NodeStop,
        Op::NodeClose,
        Op::NodeTunnel,
        Op::Backup,
        Op::Takeover,
    ];

    /// The op's name on the wire: the request's `op` and the reply's `kind`.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Op::NodeId => "node_id",
            Op::NodeAdd => "node_add",
            Op::NodeList => "node_list",
            Op::NodePing => "node_ping",
            Op::JobNew => "job_new",
            Op::JobList => "job_list",
            Op::JobStatus => "job_status",
            Op::JobLog => "job_log",
            Op::JobRun => "job_run",
            Op::JobResume => "job_resume",
            Op::JobSuspend => "job_suspend",
            Op::JobMove => "job_move",
            Op::JobSteal => "job_steal",
            Op::JobDecide => "job_decide",
            Op::Doctor => "doctor",
            Op::HarnessStarted => "harness_started",
            Op::HarnessSession => "harness_session",
            Op::HarnessExited => "harness_exited",
            Op::LaunchCheck => "launch_check",
            Op::ManagedCreate => "managed_create",
            Op::ManagedCancel => "managed_cancel",
            Op::ManagedStatus => "managed_status",
            Op::ManagedList => "managed_list",
            Op::JobRepair => "job_repair",
            Op::JobExport => "job_export",
            Op::ManagedNote => "managed_note",
            Op::ManagedCheckpoint => "managed_checkpoint",
            Op::ManagedContinue => "managed_continue",
            Op::ManagedInspect => "managed_inspect",
            Op::ManagedWait => "managed_wait",
            Op::ManagedDrain => "managed_drain",
            Op::ManagedPlacementPlan => "managed_placement_plan",
            Op::ManagedSubmit => "managed_submit",
            Op::ManagedSubmitGroup => "managed_submit_group",
            Op::ManagedConsumerPlan => "managed_consumer_plan",
            Op::ManagedConsumerAdmit => "managed_consumer_admit",
            Op::ManagedReviewPreview => "managed_review_preview",
            Op::ManagedReviewDiff => "managed_review_diff",
            Op::ManagedReviewBatchDiff => "managed_review_batch_diff",
            Op::ManagedReviewApprove => "managed_review_approve",
            Op::ManagedImport => "managed_import",
            Op::FacadeMint => "facade_mint",
            Op::FacadeRevoke => "facade_revoke",
            Op::FacadeCall => "facade_call",
            Op::ManagedRegister => "managed_register",
            Op::JobExportPsf => "job_export_psf",
            Op::Gc => "gc",
            Op::Inspect => "inspect",
            Op::AuditExport => "audit_export",
            Op::ManagedSupersede => "managed_supersede",
            Op::ManagedRecover => "managed_recover",
            Op::NodeInvite => "node_invite",
            Op::NodeJoin => "node_join",
            Op::NodeRemove => "node_remove",
            Op::NodeStop => "node_stop",
            Op::Backup => "backup",
            Op::Takeover => "takeover",
            Op::NodeClose => "node_close",
            Op::NodeTunnel => "node_tunnel",
        }
    }
}

impl fmt::Display for Op {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The harness kinds as the client API writes them: `{ "kind": "claude_code" }`,
/// `{ "kind": "codex" }`, `{ "kind": "acp", "program": ..., "args": [...] }`,
/// and since api 2 `{ "kind": "opencode" }`, `{ "kind": "pi" }`,
/// `{ "kind": "gemini_cli" }` and `{ "kind": "cursor_agent" }`.
///
/// A field this client does not know is refused, not skipped: a harness
/// says what a client launches, and a client that dropped a field would
/// launch something else and report the harness without it, which the
/// node records as the job's (ADR 0018, Compatibility, rule 2).
#[derive(Serialize, Deserialize)]
#[serde(
    remote = "HarnessKind",
    tag = "kind",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub(crate) enum HarnessDef {
    // Written with braces so serde refuses a field next to the tag; it
    // skips any field of a unit variant.
    ClaudeCode {},
    Codex {},
    Acp {
        program: fabric_core::harness::ProgramName,
        args: Vec<String>,
    },
    #[serde(rename = "opencode")]
    OpenCode {},
    Pi {},
    GeminiCli {},
    CursorAgent {},
}

/// Reads a field that has a default, taking `null` as absent: ADR 0018
/// says readers accept `null` for an optional field, and serde's
/// `default` covers only a missing key, so `"roots": null` was refused
/// while `"env": null` read (review finding on PR #13).
fn null_as_default<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(d)?.unwrap_or_default())
}

/// Whether every result of a batch holds every folder it names.
fn none_left_out(results: &[LeftOut]) -> bool {
    results.iter().all(LeftOut::is_empty)
}

/// Whether a count is zero, for a count written only when it is not.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's `skip_serializing_if` passes the field by reference"
)]
fn is_zero(count: &u64) -> bool {
    *count == 0
}

/// A harness kind in the client API's form, for an optional field.
mod harness_option {
    use fabric_core::harness::HarnessKind;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct Wire(#[serde(with = "super::HarnessDef")] HarnessKind);

    #[derive(Serialize)]
    struct WireRef<'a>(#[serde(with = "super::HarnessDef")] &'a HarnessKind);

    #[expect(
        clippy::ref_option,
        reason = "serde's `with` passes the field by reference"
    )]
    pub(super) fn serialize<S: Serializer>(
        value: &Option<HarnessKind>,
        s: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_ref().map(WireRef).serialize(s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<HarnessKind>, D::Error> {
        Ok(Option::<Wire>::deserialize(d)?.map(|wire| wire.0))
    }
}

/// A harness in a refusal reason, boxed so the reason stays small.
mod boxed_harness {
    use fabric_core::harness::HarnessKind;
    use serde::{Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(kind: &HarnessKind, s: S) -> Result<S::Ok, S::Error> {
        super::HarnessDef::serialize(kind, s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Box<HarnessKind>, D::Error> {
        Ok(Box::new(super::HarnessDef::deserialize(d)?))
    }
}

/// A harness or a goal a request names. The node records it, and a
/// client later passes it to a process as arguments, so text holding a
/// NUL, which no argument can, is refused here rather than recorded for a
/// launch that cannot happen (review finding on PR #13). Only requests
/// are checked: a reply carries what a node already recorded, which a
/// client must still be able to read.
mod launchable {
    use fabric_core::harness::HarnessKind;
    use serde::{Deserialize, Deserializer, Serializer};

    pub(super) fn serialize<S: Serializer>(kind: &HarnessKind, s: S) -> Result<S::Ok, S::Error> {
        super::HarnessDef::serialize(kind, s)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<HarnessKind, D::Error> {
        checked(super::HarnessDef::deserialize(d)?)
    }

    /// Text passed to a process as one argument.
    pub(super) fn argument<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        let text = String::deserialize(d)?;
        refuse_nul("the goal", &text)?;
        Ok(text)
    }

    fn checked<E: serde::de::Error>(kind: HarnessKind) -> Result<HarnessKind, E> {
        if let HarnessKind::Acp { args, .. } = &kind {
            args.iter()
                .try_for_each(|arg| refuse_nul("an ACP argument", arg))?;
        }
        Ok(kind)
    }

    fn refuse_nul<E: serde::de::Error>(what: &str, text: &str) -> Result<(), E> {
        if text.contains('\0') {
            return Err(E::custom(format_args!(
                "{what} holds a NUL, which no process argument can"
            )));
        }
        Ok(())
    }

    /// A harness in an optional field.
    pub(super) mod option {
        use fabric_core::harness::HarnessKind;
        use serde::{Deserializer, Serializer};

        #[expect(
            clippy::ref_option,
            reason = "serde's `with` passes the field by reference"
        )]
        pub(in super::super) fn serialize<S: Serializer>(
            value: &Option<HarnessKind>,
            s: S,
        ) -> Result<S::Ok, S::Error> {
            super::super::harness_option::serialize(value, s)
        }

        pub(in super::super) fn deserialize<'de, D: Deserializer<'de>>(
            d: D,
        ) -> Result<Option<HarnessKind>, D::Error> {
            super::super::harness_option::deserialize(d)?
                .map(super::checked)
                .transpose()
        }
    }
}

/// The owner-selected inputs and execution intent fixed by a reservation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedConsumerPlan {
    /// The first member of the unordered child set.
    #[serde(with = "text")]
    pub child_a: JobId,
    /// The second, distinct member of the unordered child set.
    #[serde(with = "text")]
    pub child_b: JobId,
    /// The starting snapshot shared by both child checkpoint lineages.
    #[serde(with = "text")]
    pub base: SnapshotId,
    /// The consumer's goal.
    #[serde(deserialize_with = "launchable::argument")]
    pub goal: String,
    /// The consumer's harness.
    #[serde(with = "launchable")]
    pub harness: HarnessKind,
    /// The consumer's acceptance criteria.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub acceptance: Vec<String>,
    /// The consumer's execution policy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<ManagedPolicy>,
}

/// An exact, authority-acknowledged result selected by the local owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedConsumerSelection {
    /// The child job.
    #[serde(with = "text")]
    pub job: JobId,
    /// The attempt that produced the result.
    #[serde(with = "text")]
    pub attempt: AttemptId,
    /// The grant's generation.
    #[serde(with = "text")]
    pub generation: Generation,
    /// The acknowledged output snapshot.
    #[serde(with = "text")]
    pub result: SnapshotId,
}

/// Reserve a plan before selecting the input grants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedConsumerPlanRequest {
    /// The owner's operation key reserved for the downstream job.
    pub operation_key: OperationKey,
    /// The immutable precommitted plan.
    pub plan: ManagedConsumerPlan,
}

/// Admit or replay a reserved consumer. The daemon assembles the source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedConsumerAdmitRequest {
    /// The owner's precommitted operation key.
    pub operation_key: OperationKey,
    /// The original plan, compared to the reservation.
    pub plan: ManagedConsumerPlan,
    /// The two exact results, in either order.
    pub inputs: [ManagedConsumerSelection; 2],
}

/// Preview one current accepted result against an existing local target snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedReviewPreviewRequest {
    /// The pinned snapshot from which the child started.
    #[serde(with = "text")]
    pub base: SnapshotId,
    /// The exact target to compare with the child result.
    #[serde(with = "text")]
    pub target: SnapshotId,
    /// The selected child's exact grant and acknowledged result.
    pub input: ManagedConsumerSelection,
}

/// How the local preview workspace is laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedReviewFormat {
    /// Separate `base`, `target` and `child` workspaces.
    Plain,
    /// A detached `checkout` and a separate `child` workspace.
    Git,
}

/// Whether the local review found a conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ManagedReviewStatus {
    /// No conflicts were found in the preview.
    Ready,
    /// Conflicts remain available to inspect in the review workspace.
    Conflicted,
}

/// The confirmed provenance in a review report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedReviewSelection {
    /// The child job.
    #[serde(with = "text")]
    pub job: JobId,
    /// The attempt that produced the result.
    #[serde(with = "text")]
    pub attempt: AttemptId,
    /// The grant's generation.
    #[serde(with = "text")]
    pub generation: Generation,
    /// The acknowledged output snapshot.
    #[serde(with = "text")]
    pub result: SnapshotId,
}

impl From<ManagedConsumerSelection> for ManagedReviewSelection {
    fn from(selection: ManagedConsumerSelection) -> Self {
        Self {
            job: selection.job,
            attempt: selection.attempt,
            generation: selection.generation,
            result: selection.result,
        }
    }
}

/// A local preview report. The provenance is stable across preview directories.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedReviewPreviewResult {
    /// The exact initial snapshot of the chosen attempt.
    #[serde(with = "text")]
    pub base: SnapshotId,
    /// The exact comparison target.
    #[serde(with = "text")]
    pub target: SnapshotId,
    /// Job, attempt and result acknowledged on this authority.
    pub input: ManagedReviewSelection,
    /// Which scratch checkout layout this preview uses.
    pub format: ManagedReviewFormat,
    /// Whether there are conflicts to inspect.
    pub status: ManagedReviewStatus,
    /// Number of distinct conflicting paths.
    #[serde(with = "text")]
    pub conflict_count: u64,
    /// The first conflicting paths in order, capped at 32 entries.
    pub conflict_paths: Vec<fabric_core::path::RelPath>,
    /// The private directory created on this node.
    pub directory: SystemPath,
    /// Exact clean Git candidate, absent for plain or conflicted previews.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<ManagedReviewCandidate>,
}

/// The tree and target commit a clean Git preview identified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedReviewCandidate {
    /// Stable, versioned digest of the selection and verified tree.
    #[serde(with = "text")]
    pub id: ReviewCandidateId,
    /// The Git commit of the pinned review target.
    pub target_commit: GitOid,
    /// The exact staged Git tree.
    pub staged_tree: GitOid,
}

/// Explicitly approve an exact clean Git candidate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManagedReviewApproveRequest {
    /// Owner operation key for retry.
    pub operation_key: OperationKey,
    /// The original exact source and immutable target.
    pub preview: ManagedReviewPreviewRequest,
    /// Expected candidate digest taken from the preview.
    #[serde(with = "text")]
    pub candidate: ReviewCandidateId,
}

/// Exact provenance echoed in a diff or approval reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedReviewApprovalPreview {
    /// The child's starting snapshot.
    #[serde(with = "text")]
    pub base: SnapshotId,
    /// The immutable target snapshot reviewed.
    #[serde(with = "text")]
    pub target: SnapshotId,
    /// The selected source result and grant.
    pub input: ManagedReviewSelection,
}

impl From<ManagedReviewPreviewRequest> for ManagedReviewApprovalPreview {
    fn from(preview: ManagedReviewPreviewRequest) -> Self {
        Self {
            base: preview.base,
            target: preview.target,
            input: preview.input.into(),
        }
    }
}

/// A recorded owner approval of an exact Git tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedReviewApproval {
    /// Permanent approval identity.
    #[serde(with = "text")]
    pub approval: OperationId,
    /// The key under which this was approved.
    pub operation_key: OperationKey,
    /// The exact original source and immutable target.
    pub preview: ManagedReviewApprovalPreview,
    /// The candidate approved by the owner.
    pub candidate: ManagedReviewCandidate,
    /// Unix milliseconds when the approval was recorded.
    pub approved_ms: u64,
    /// Whether this answer was replayed from the journal.
    pub replayed: bool,
}

/// Upper bound on the number of entries in one managed submission transaction.
pub const MAX_SUBMIT_GROUP: usize = 100;

/// A managed submission whose source snapshot is already known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotSubmit {
    /// The same key used for individual retries.
    pub operation_key: OperationKey,
    /// Goal as passed to the harness.
    #[serde(deserialize_with = "launchable::argument")]
    pub goal: String,
    /// Primary harness.
    #[serde(with = "launchable")]
    pub harness: HarnessKind,
    /// Conditions for accepting the work.
    pub acceptance: Vec<String>,
    /// Immutable source for this job.
    #[serde(with = "text")]
    pub snapshot: SnapshotId,
    /// Policy understood by nodes advertising this operation, including platform.
    pub policy: Option<ManagedPolicy>,
}

/// Durable identity returned without loading the mutable job projection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Admission {
    /// The caller's operation key.
    pub operation_key: OperationKey,
    /// The job created by this operation.
    #[serde(with = "text")]
    pub job: JobId,
    /// Whether a prior answer was returned.
    pub replayed: bool,
}

/// What a client asks a node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// This node's id and listening address.
    NodeId,
    /// Pairs a peer, at an address when this node can dial it.
    NodeAdd {
        /// The peer.
        #[serde(with = "text")]
        node: NodeId,
        /// Where it listens, `host:port`; absent for a peer behind a NAT that only dials in.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        addr: Option<String>,
    },
    /// The paired peers.
    NodeList,
    /// Dials a peer and pings it.
    NodePing {
        /// The peer.
        #[serde(with = "text")]
        node: NodeId,
    },
    /// Opens a one-time invite for another machine (ADR 0033), closing the
    /// one before. A node that listens on loopback opens a port other
    /// machines reach first; the caller keeps that address for its next start.
    NodeInvite {
        /// Where the other machine dials this node, `host:port`; absent for
        /// the addresses of this machine's networks.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        addr: Option<String>,
        /// How long the invite stays open, in milliseconds; absent, or longer
        /// than the node allows, for the longest it allows.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ttl_ms: Option<u64>,
        /// `addr` is the end of a tunnel to this node, so no port is opened
        /// to the network (ADR 0035). The caller keeps the reply's `listen`
        /// for the next start, because the tunnel leads there.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        tunnel: bool,
    },
    /// Pairs this node and the one that made the code with each other.
    NodeJoin {
        /// The code that node's invite gave.
        code: JoinCode,
    },
    /// Unpairs a node and ends its connection. It can run nothing here from
    /// then on.
    NodeRemove {
        /// The node to unpair.
        #[serde(with = "text")]
        node: NodeId,
    },
    /// Undoes what [`Request::NodeInvite`] opened: closes the open invite
    /// and every listener other machines reach. Live connections go on until
    /// they end. The caller keeps the change for the next start.
    NodeClose,
    /// Opens an SSH connection from this node to another machine and leads a
    /// port of this machine's loopback through it (ADR 0035), or finds the
    /// one there is. It answers once the connection is up. A join over that
    /// port keeps the connection for that peer; without one it ends.
    NodeTunnel {
        /// The machine, as the user names it to `ssh`.
        destination: String,
        /// The port the other node listens on, on its loopback.
        remote_port: u16,
    },
    /// Ends the node's own process once this is answered, so a client never
    /// has to signal a pid that may belong to another program by now.
    NodeStop {
        /// Stop though jobs run here; without it that is refused as
        /// [`Reason::JobsRunning`].
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        force: bool,
    },
    /// Chooses the machine that keeps a copy of this node's list of managed
    /// jobs, ends that choice, or only says how it stands (ADR 0037).
    Backup {
        /// The paired node to choose.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        to: Option<NodeId>,
        /// End the choice; not together with `to`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        off: bool,
    },
    /// Makes this node the manager of the jobs it keeps a copy of. Without
    /// `go` it changes nothing and says what a takeover would do.
    Takeover {
        /// The kind of takeover the user agreed to. One agreed to as
        /// planned is refused when the last manager does not answer any
        /// more.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        go: Option<TakeoverKind>,
    },
    /// Makes a job from a repository, rooted at `~/fabric/jobs/<id>/work`.
    JobNew {
        /// The repository to clone, an absolute path on the node; a
        /// relative one would name a repository relative to wherever the
        /// node was started.
        repo: SystemPath,
        /// The goal in the user's words, which a client passes to Claude
        /// Code or Codex as an argument, so it holds no NUL.
        #[serde(deserialize_with = "launchable::argument")]
        goal: String,
        /// The harness the job starts under.
        #[serde(with = "launchable")]
        harness: HarnessKind,
    },
    /// Every job this node knows.
    JobList,
    /// One job's state on this node.
    JobStatus {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// One job's ledger.
    JobLog {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// Checks the job may run here and answers what to launch.
    JobRun {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The environment the caller launches the harness in. The node
        /// measures nothing for this request; it keeps the environment, as
        /// it keeps every one a local client sends, for work no client asks
        /// for, such as a peer's pull of the job.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<ClientEnv>,
        /// Launch although a connected peer did not say whether it has the
        /// job (added 2026-12-29). Sent only to a node that lists
        /// `job_run.ignore_silent_peer`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ignore_silent_peer: bool,
    },
    /// Pulls the job if another node owns it, restores it if needed, and answers what to launch.
    JobResume {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The node that holds the job, when this node has never seen it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        on: Option<NodeId>,
        /// A harness to use instead of the job's.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "launchable::option"
        )]
        harness: Option<HarnessKind>,
        /// Waive the preflight refusals that can be waived.
        force: bool,
        /// The caller's environment; the node's own when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<ClientEnv>,
        /// As for [`Request::JobRun`]; `force` does not imply it. Sent only
        /// to a node that lists `job_resume.ignore_silent_peer`.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        ignore_silent_peer: bool,
    },
    /// Stops the harness, snapshots the workspace and records the suspend.
    JobSuspend {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The caller's environment; the node's own when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<ClientEnv>,
    },
    /// Moves the job to a peer by the cooperative move protocol.
    JobMove {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The target.
        #[serde(with = "text")]
        to: NodeId,
        /// Waive the preflight refusals that can be waived.
        force: bool,
        /// The caller's environment; the node's own when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<ClientEnv>,
    },
    /// Takes the job without the owner's consent (ADR 0003, The steal).
    JobSteal {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The user's reason, or empty.
        reason: String,
        /// Without it, the node refuses with what the steal would do.
        force: bool,
    },
    /// Records the user's decision on the job's work in its ledger.
    JobDecide {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// What the user decided.
        decision: Decision,
        /// The user's words, or empty.
        note: String,
    },
    /// This node's facts, or their comparison with a peer's.
    Doctor {
        /// The peer to compare with.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        peer: Option<NodeId>,
        /// The job a move would carry, for the rows that depend on it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        job: Option<JobId>,
        /// The caller's environment; the node's own when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<ClientEnv>,
    },
    /// The client launched the planned harness; the node records it and appends `Resumed`.
    HarnessStarted {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The epoch the plan was made under.
        epoch: Epoch,
        /// The harness process, which leads its own process group.
        pid: NonZeroU32,
        /// The harness that runs.
        #[serde(with = "launchable")]
        harness: HarnessKind,
        /// The session it continues or created, when known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
        /// The session the plan continues; a new one when absent. A
        /// headless turn of an earlier launch can name its session while
        /// this launch runs its setup steps, and the node then refuses this
        /// one. Sent only to a node that lists `harness_started.planned`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        planned: Option<SessionId>,
        /// The version the launch asked of the harness it started, in the
        /// workspace and environment it started it in, when it asked: the
        /// newest known to have run that session, which a later resume of
        /// it must not go below. Sent only to a node that lists
        /// `harness_started.version`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        version: Option<HarnessVersion>,
    },
    /// The harness named the session it runs after it started, as `codex exec` does.
    HarnessSession {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The epoch the plan was made under.
        epoch: Epoch,
        /// The harness process, as registered.
        pid: NonZeroU32,
        /// The harness that runs.
        #[serde(with = "launchable")]
        harness: HarnessKind,
        /// The session it named.
        session: SessionId,
    },
    /// The harness exited.
    HarnessExited {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The process that exited.
        pid: NonZeroU32,
    },
    /// Whether a launch plan still holds, asked before any setup step
    /// under the tree lock, so a launch whose plan another launch overtook
    /// refuses before it writes to the workspace.
    LaunchCheck {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The epoch the plan was made under.
        epoch: Epoch,
        /// The ledger head the plan was made at.
        #[serde(with = "text")]
        head: RecordHash,
        /// The harness the plan launches.
        #[serde(with = "launchable")]
        harness: HarnessKind,
        /// The session the plan continues; a new one when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<SessionId>,
    },
    /// Makes a managed job from a repository (ADR 0019). The same
    /// operation key with the same request gets the same answer, before
    /// and after a node restart; with another request it is refused.
    ManagedCreate {
        /// The caller's name for this command; a retry after a lost answer sends it again.
        operation_key: OperationKey,
        /// The repository, an absolute path on the node.
        repo: SystemPath,
        /// The goal in the user's words.
        #[serde(deserialize_with = "launchable::argument")]
        goal: String,
        /// The harness the primary task runs under.
        #[serde(with = "launchable")]
        harness: HarnessKind,
        /// What the work must satisfy, in the user's words (M5); empty when
        /// the caller gave none.
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "null_as_default"
        )]
        acceptance: Vec<String>,
        /// The job's policy (M5); every field takes its default when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy: Option<ManagedPolicy>,
    },
    /// Makes a managed job from a source that is not a repository on this
    /// node (M5): a git revision, a snapshot, a directory the node imports
    /// first, or nothing. `managed_create` keeps its required `repo` for a
    /// repository, so api 1 stays additive; this op carries the rest.
    ManagedSubmit {
        /// The caller's name for this command.
        operation_key: OperationKey,
        /// The goal in the user's words.
        #[serde(deserialize_with = "launchable::argument")]
        goal: String,
        /// The harness the primary task runs under.
        #[serde(with = "launchable")]
        harness: HarnessKind,
        /// What the work must satisfy, in the user's words.
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "null_as_default"
        )]
        acceptance: Vec<String>,
        /// Where the workspace comes from.
        source: ManagedSource,
        /// The job's policy; every field takes its default when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        policy: Option<ManagedPolicy>,
    },
    /// Admit already prepared snapshot jobs together. No directory imports.
    ManagedSubmitGroup {
        /// Between one and [`MAX_SUBMIT_GROUP`] creates in admission order.
        jobs: Vec<SnapshotSubmit>,
    },
    /// Cancels a managed job, or one task of it (M5). With a live attempt
    /// the cancel is accepted and dispatched to stop it.
    ManagedCancel {
        /// The caller's name for this command.
        operation_key: OperationKey,
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The revision the caller expects the job to be at, as a decimal
        /// string; checked when given.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        expected_revision: Option<WorkRevision>,
        /// Why, for the job's history.
        reason: String,
        /// The task to cancel; the whole job when absent (M5).
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        task: Option<TaskId>,
    },
    /// Records a note on a managed job's history (M5): a decision with its
    /// reason, a question, or an answer.
    ManagedNote {
        /// The caller's name for this command.
        operation_key: OperationKey,
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The revision the caller expects the job to be at; checked when given.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        expected_revision: Option<WorkRevision>,
        /// The note.
        note: NoteWire,
    },
    /// Registers a build or test task under a task of a managed job, with
    /// the program it runs (M5, the launch path). With a live attempt of
    /// the parent the node that runs it is asked to spawn the task; with
    /// none the task rides in the parent's next launch.
    ManagedRegister {
        /// The caller's name for this command.
        operation_key: OperationKey,
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The revision the caller expects the job to be at; checked when given.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        expected_revision: Option<WorkRevision>,
        /// The task it is registered under.
        #[serde(with = "text")]
        parent: TaskId,
        /// The caller's label for it.
        label: String,
        /// `build` or `test`.
        class: RegisterClass,
        /// What it runs.
        program: ProgramWire,
    },
    /// Takes a checkpoint cut of the job's live attempt (M5); the attempt
    /// goes on afterwards.
    ManagedCheckpoint {
        /// The caller's name for this command.
        operation_key: OperationKey,
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The revision the caller expects the job to be at; checked when given.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        expected_revision: Option<WorkRevision>,
    },
    /// The planned handoff (M5): a quiescence and a cut of the live
    /// attempt, a placement, and a new attempt at the fidelity achieved.
    ManagedContinue {
        /// The caller's name for this command.
        operation_key: OperationKey,
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The revision the caller expects the job to be at; checked when given.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        expected_revision: Option<WorkRevision>,
        /// The fidelities this continuation may achieve; the job's
        /// allowance when absent. Never empty.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fidelity: Option<Vec<FidelityName>>,
        /// The one node the new attempt may be placed on, when the caller pins one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        pin: Option<NodeId>,
    },
    /// Owner-only, replay-safe yield of one exact attempt to a queued job.
    ManagedPreempt {
        /// The job that will yield its slot.
        #[serde(with = "text")]
        job: JobId,
        /// Only this running generation may be interrupted.
        #[serde(with = "text")]
        attempt: AttemptId,
        /// A queued create pinned to the same one-slot runner.
        #[serde(with = "text")]
        urgent: JobId,
        /// The operator has checked for side effects outside Fabric.
        replay_safe: bool,
    },
    /// A planned handoff between Claude Code and Codex.
    ManagedContinueWithHarness {
        /// The caller's name for this command.
        operation_key: OperationKey,
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The revision the caller expects the job to be at; checked when given.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        expected_revision: Option<WorkRevision>,
        /// The fidelities this continuation may achieve; the job's
        /// allowance when absent. Never empty.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        fidelity: Option<Vec<FidelityName>>,
        /// The one node the new attempt may be placed on, when the caller pins one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        pin: Option<NodeId>,
        /// The other harness to start from a work package.
        #[serde(with = "launchable")]
        target_harness: HarnessKind,
    },
    /// The operator takes the grant away from an `unknown` attempt and
    /// grants nothing (ADR 0028): its covered writes are refused from now
    /// on, and the job waits with no live attempt.
    ManagedSupersede {
        /// The caller's name for this command.
        operation_key: OperationKey,
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The revision the caller expects the job to be at; checked when given.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        expected_revision: Option<WorkRevision>,
        /// The `unknown` attempt; the job's live attempt when absent.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        attempt: Option<AttemptId>,
        /// Why, for the history.
        reason: String,
    },
    /// The operator recovers an `unknown` attempt (ADR 0028), whatever
    /// the job's recovery policy: its grant is taken and the task is placed
    /// again as a failover from an acknowledged checkpoint, never on the
    /// unavailable node.
    ManagedRecover {
        /// The caller's name for this command.
        operation_key: OperationKey,
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The revision the caller expects the job to be at; checked when given.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        expected_revision: Option<WorkRevision>,
        /// The `unknown` attempt; the job's live attempt when absent.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        attempt: Option<AttemptId>,
        /// The acknowledged checkpoint to start from; the job's newest when absent.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        from: Option<SnapshotId>,
        /// Why, for the history.
        reason: String,
    },
    /// Everything the journal holds about one managed job (M5; the read
    /// surface ADR 0022 carried): the job, its placements, continuations,
    /// notes, provider operations, blockers and residuals. Writes nothing
    /// and asks no worker.
    ManagedInspect {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// Wait until one of `jobs` changed in the journal, then answer. Reads
    /// and writes nothing: the client reads what changed itself. The node
    /// ends the wait after 10 s at most, and answers at once when too many
    /// clients wait already.
    ManagedWait {
        /// The jobs to wait for. Empty means every job.
        #[serde(with = "text::list")]
        jobs: Vec<JobId>,
        /// `changes` of an earlier answer. A change after it ends the wait,
        /// also one from before this request. Without it the node answers
        /// at once, so a client asks once, reads its jobs, then waits.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        seen: Option<u64>,
        /// How long to wait, in milliseconds.
        wait_ms: u32,
    },
    /// Change or read the local authority's admission barrier on a runner.
    ManagedDrain {
        /// The runner under maintenance.
        #[serde(with = "text")]
        node: NodeId,
        /// The operator's explicit action.
        action: DrainAction,
    },
    /// Previews initial placement for an existing managed job without recording a decision.
    ManagedPlacementPlan {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// Reserve one checkpoint consumer plan on the local owner socket.
    ManagedConsumerPlan(Box<ManagedConsumerPlanRequest>),
    /// Launch a checkpoint consumer using two exact selected results.
    ManagedConsumerAdmit(Box<ManagedConsumerAdmitRequest>),
    /// Materialize a local preview of one acknowledged child result.
    ManagedReviewPreview(Box<ManagedReviewPreviewRequest>),
    /// Compare plain snapshots without materializing a review directory.
    ManagedReviewDiff {
        /// Exact selection checked by the local authority.
        request: Box<ManagedReviewPreviewRequest>,
        /// Remaining bytes for text excerpts across changed paths, capped at 1 MiB.
        edit_budget: u32,
    },
    /// Compare up to [`MAX_REVIEW_BATCH`] selections in request order.
    ManagedReviewBatchDiff {
        /// Exact selections to recheck together before returning the changes.
        requests: Vec<ManagedReviewPreviewRequest>,
        /// One shared byte budget for excerpts across all selections, capped at 1 MiB.
        edit_budget: u32,
    },
    /// Approve an exact clean Git review through the local owner socket.
    ManagedReviewApprove(Box<ManagedReviewApproveRequest>),
    /// Captures a directory on this node into a snapshot a managed job can
    /// start from, leaving the directory untouched (M5).
    ManagedImport {
        /// The directory, an absolute path on the node.
        path: SystemPath,
        /// The workspace paths that may leave the node in the snapshot
        /// although they look like secrets; empty by default.
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "null_as_default"
        )]
        export_allowlist: Vec<String>,
        /// A snapshot this node made of an earlier copy of the directory.
        /// Then `path` holds a list of all its files at `.fabric/list` and
        /// only the files whose bytes that snapshot may lack. The node
        /// refuses the request unless it can make the same snapshot as from
        /// the whole directory. Needs `managed_import.known`.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        known: Option<SnapshotId>,
    },
    /// Mints a facade token on this node's authority (ADR 0027): the
    /// bearer comes back once and is never stored.
    FacadeMint {
        /// Who acts under the token: 1 to 64 characters of `[A-Za-z0-9._-]`.
        actor: String,
        /// The jobs the token may act on.
        jobs: JobScopeWire,
        /// The nodes the token may pin or place on.
        resources: ResourceScopeWire,
        /// When the token stops working, in Unix milliseconds.
        expires_ms: u64,
    },
    /// Revokes a facade token by its id; immediate for new messages, and an
    /// open watch under it ends within one delivery.
    FacadeRevoke {
        /// The token.
        token_id: String,
    },
    /// Sends one facade message (docs/facade-protocol.md) to the authority
    /// node named, over the node link, and answers with the authority's
    /// answer unchanged. This node's own id names its own authority.
    FacadeCall {
        /// The authority node.
        #[serde(with = "text")]
        authority: NodeId,
        /// The facade message, as the client wrote it.
        message: serde_json::Value,
    },
    /// One managed job.
    ManagedStatus {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// Every managed job.
    ManagedList,
    /// Applies the fork rule of ADR 0003 to a job frozen after a fork:
    /// takes the peer's chain when it wins, keeping this node's ledger
    /// whole beside it and pinning the snapshots only that ledger names,
    /// and lifts the freeze; or lifts it when the chains no longer fork.
    /// When this node's chain wins, the job stays frozen until the peer
    /// has taken it.
    JobRepair {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// Captures an orphan workspace of the job, one this node does not
    /// own at the current tenure, into a snapshot that is not the job's
    /// head, and pins it with its whole bundle chain (ADR 0003, Orphans).
    JobExport {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// A workspace a restore set aside under `orphan/` beside the
        /// job's root; the workspace at the job's root when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<SystemPath>,
        /// The client's environment for the tools the capture measures.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        env: Option<ClientEnv>,
    },
    /// Writes the job's latest snapshot as a Portable Session Format v1
    /// container (ADR 0029): the manifest naming the revision, the cache
    /// rows and what was left behind, and the captured harness state as
    /// one attachment. No workspace byte and no secret goes into it, and
    /// nothing in the job changes.
    JobExportPsf {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The container directory to create; it must not exist.
        dir: SystemPath,
    },
    /// The whole managed state of one job, or of one of its attempts, as
    /// the journal holds it (ADR 0031): the `inspect --json` schema in
    /// docs/observability.md. Writes nothing.
    Inspect {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// One attempt of the job, which narrows the attempts, the
        /// generations, the evidence, the provider operations and the
        /// last report to it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        attempt: Option<AttemptId>,
    },
    /// One page of the journal's audit rows made in `[since_ms, until_ms)`,
    /// in the audit order, after the cursor `after` (ADR 0031). No row
    /// carries an event body, a raw evidence ref, a provider locator,
    /// target or reason, or an idempotency key. Writes nothing.
    AuditExport {
        /// Unix milliseconds, inclusive; the journal's start when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since_ms: Option<u64>,
        /// Unix milliseconds, exclusive; no end when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        until_ms: Option<u64>,
        /// The `next` of the page before; the first page when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
    },
    /// Reports what crashed or ended work left on this node, and removes
    /// it when `remove` is set (docs/concepts/residuals.md, ADR 0030). The
    /// live set (the tenures this node owns, the managed attempts the
    /// journal holds live, the jobs an operation runs on now) is never
    /// touched. A provider resource is removed only through `worker`, and
    /// only with an approval in `approvals` given for this call and that
    /// one resource; no approval is ever stored.
    Gc {
        /// Remove what the report lists; a dry run when false.
        remove: bool,
        /// One fresh approval per provider resource to remove.
        #[serde(
            default,
            skip_serializing_if = "Vec::is_empty",
            deserialize_with = "null_as_default"
        )]
        approvals: Vec<GcApproval>,
        /// The provider worker the approved removals go through.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worker: Option<GcWorker>,
    },
}

/// An approval for one provider resource, given for one `gc` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcApproval {
    /// The create that made the resource.
    #[serde(with = "text")]
    pub operation: OperationId,
    /// The reference the worker resolves to a grant for `sandbox.destroy`
    /// on that resource alone; never stored, never sent for another.
    pub approval: String,
}

/// The provider worker a `gc` call removes approved resources through:
/// `<program> --profile <profile>`, then `--config <config>` when given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcWorker {
    /// The worker's program.
    pub program: SystemPath,
    /// The capability profile it serves.
    pub profile: String,
    /// Its configuration file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<SystemPath>,
}

/// Every capability a node of this api version lists in its welcome, in
/// order: its ops, then the optional request fields it applies
/// ([`Request::FIELDS`]), then the roots of a client's environment.
#[must_use]
pub fn capabilities() -> Vec<&'static str> {
    Op::ALL
        .iter()
        .map(|op| op.name())
        .chain(Request::FIELDS)
        .chain(Roots::capabilities())
        .collect()
}

impl Request {
    /// The optional fields of requests a node lists as `<op>.<field>` once
    /// it applies them; a node that does not know one ignores it.
    pub const FIELDS: [&'static str; 10] = [
        "harness_started.planned",
        "harness_started.version",
        "managed_submit.policy.platform",
        "managed_create.policy.platform",
        "managed_consumer_plan.plan.policy.platform",
        "managed_consumer_admit.plan.policy.platform",
        "managed_import.known",
        "job_run.ignore_silent_peer",
        "job_resume.ignore_silent_peer",
        "node_invite.tunnel",
    ];

    /// The capabilities, beyond its op, a node must list for this request
    /// to mean what it says: with an environment, one for every root this
    /// client knows, set or not. A root the client sets must reach the
    /// tool, and one it leaves unset must be removed from the tool's
    /// environment, never the daemon's own; a node that does not know a
    /// root does neither, so without the check an older node would measure
    /// with its own value in place of the client's and nobody would know
    /// (review findings on PR #13).
    #[must_use]
    pub fn needs(&self) -> Vec<&'static str> {
        let mut needs = Vec::new();
        if self.env().is_some() {
            needs.extend(Roots::capabilities());
        }
        if let Request::HarnessStarted {
            planned, version, ..
        } = self
        {
            if planned.is_some() {
                needs.push(Self::FIELDS[0]);
            }
            if version.is_some() {
                needs.push(Self::FIELDS[1]);
            }
        }
        // An older node would open a port to the network instead.
        if let Request::NodeInvite { tunnel: true, .. } = self {
            needs.push(Self::FIELDS[6]);
        }
        // Older daemons ignore optional fields. Never let one drop a hard
        // placement constraint. Facade messages have their own strict parser.
        let requirement = match self {
            Request::ManagedSubmit { policy, .. } => Some((policy, Self::FIELDS[2])),
            Request::ManagedCreate { policy, .. } => Some((policy, Self::FIELDS[3])),
            Request::ManagedConsumerPlan(p) => Some((&p.plan.policy, Self::FIELDS[4])),
            Request::ManagedConsumerAdmit(p) => Some((&p.plan.policy, Self::FIELDS[5])),
            _ => None,
        };
        if let Some((Some(policy), capability)) = requirement
            && policy.platform.is_some()
        {
            needs.push(capability);
        }
        // An older daemon would take the few files for the whole directory.
        // Named, not numbered: a wrong number would let it.
        if let Request::ManagedImport { known: Some(_), .. } = self {
            needs.push("managed_import.known");
        }
        match self {
            Request::JobRun {
                ignore_silent_peer: true,
                ..
            } => needs.push("job_run.ignore_silent_peer"),
            Request::JobResume {
                ignore_silent_peer: true,
                ..
            } => needs.push("job_resume.ignore_silent_peer"),
            _ => {}
        }
        needs
    }

    /// The caller's environment, when the request carries one.
    #[must_use]
    pub fn env(&self) -> Option<&ClientEnv> {
        match self {
            Request::JobRun { env, .. }
            | Request::JobResume { env, .. }
            | Request::JobSuspend { env, .. }
            | Request::JobMove { env, .. }
            | Request::JobExport { env, .. }
            | Request::Doctor { env, .. } => env.as_ref(),
            Request::NodeId
            | Request::NodeAdd { .. }
            | Request::NodeList
            | Request::NodePing { .. }
            | Request::NodeInvite { .. }
            | Request::NodeJoin { .. }
            | Request::NodeRemove { .. }
            | Request::NodeStop { .. }
            | Request::Backup { .. }
            | Request::Takeover { .. }
            | Request::NodeClose
            | Request::NodeTunnel { .. }
            | Request::JobNew { .. }
            | Request::JobList
            | Request::JobStatus { .. }
            | Request::JobLog { .. }
            | Request::JobSteal { .. }
            | Request::JobDecide { .. }
            | Request::HarnessStarted { .. }
            | Request::HarnessSession { .. }
            | Request::HarnessExited { .. }
            | Request::LaunchCheck { .. }
            | Request::ManagedCreate { .. }
            | Request::ManagedCancel { .. }
            | Request::ManagedStatus { .. }
            | Request::ManagedList
            | Request::ManagedSubmit { .. }
            | Request::ManagedSubmitGroup { .. }
            | Request::ManagedConsumerPlan(_)
            | Request::ManagedConsumerAdmit(_)
            | Request::ManagedReviewPreview(_)
            | Request::ManagedReviewDiff { .. }
            | Request::ManagedReviewBatchDiff { .. }
            | Request::ManagedReviewApprove(_)
            | Request::ManagedNote { .. }
            | Request::ManagedRegister { .. }
            | Request::ManagedCheckpoint { .. }
            | Request::ManagedContinue { .. }
            | Request::ManagedPreempt { .. }
            | Request::ManagedContinueWithHarness { .. }
            | Request::ManagedSupersede { .. }
            | Request::ManagedRecover { .. }
            | Request::ManagedInspect { .. }
            | Request::ManagedWait { .. }
            | Request::ManagedDrain { .. }
            | Request::ManagedPlacementPlan { .. }
            | Request::ManagedImport { .. }
            | Request::FacadeMint { .. }
            | Request::FacadeRevoke { .. }
            | Request::FacadeCall { .. }
            | Request::JobRepair { .. }
            | Request::JobExportPsf { .. }
            | Request::Gc { .. }
            | Request::Inspect { .. }
            | Request::AuditExport { .. } => None,
        }
    }

    /// The request's op.
    #[must_use]
    pub fn op(&self) -> Op {
        match self {
            Request::NodeId => Op::NodeId,
            Request::NodeAdd { .. } => Op::NodeAdd,
            Request::NodeList => Op::NodeList,
            Request::NodePing { .. } => Op::NodePing,
            Request::NodeInvite { .. } => Op::NodeInvite,
            Request::NodeJoin { .. } => Op::NodeJoin,
            Request::NodeRemove { .. } => Op::NodeRemove,
            Request::NodeStop { .. } => Op::NodeStop,
            Request::Backup { .. } => Op::Backup,
            Request::Takeover { .. } => Op::Takeover,
            Request::NodeClose => Op::NodeClose,
            Request::NodeTunnel { .. } => Op::NodeTunnel,
            Request::JobNew { .. } => Op::JobNew,
            Request::JobList => Op::JobList,
            Request::JobStatus { .. } => Op::JobStatus,
            Request::JobLog { .. } => Op::JobLog,
            Request::JobRun { .. } => Op::JobRun,
            Request::JobResume { .. } => Op::JobResume,
            Request::JobSuspend { .. } => Op::JobSuspend,
            Request::JobMove { .. } => Op::JobMove,
            Request::JobSteal { .. } => Op::JobSteal,
            Request::JobDecide { .. } => Op::JobDecide,
            Request::Doctor { .. } => Op::Doctor,
            Request::HarnessStarted { .. } => Op::HarnessStarted,
            Request::HarnessSession { .. } => Op::HarnessSession,
            Request::HarnessExited { .. } => Op::HarnessExited,
            Request::LaunchCheck { .. } => Op::LaunchCheck,
            Request::ManagedCreate { .. } => Op::ManagedCreate,
            Request::ManagedCancel { .. } => Op::ManagedCancel,
            Request::ManagedStatus { .. } => Op::ManagedStatus,
            Request::ManagedList => Op::ManagedList,
            Request::JobRepair { .. } => Op::JobRepair,
            Request::JobExport { .. } => Op::JobExport,
            Request::ManagedNote { .. } => Op::ManagedNote,
            Request::ManagedCheckpoint { .. } => Op::ManagedCheckpoint,
            Request::ManagedPreempt { .. }
            | Request::ManagedContinue { .. }
            | Request::ManagedContinueWithHarness { .. } => Op::ManagedContinue,
            Request::ManagedSupersede { .. } => Op::ManagedSupersede,
            Request::ManagedRecover { .. } => Op::ManagedRecover,
            Request::ManagedInspect { .. } => Op::ManagedInspect,
            Request::ManagedWait { .. } => Op::ManagedWait,
            Request::ManagedDrain { .. } => Op::ManagedDrain,
            Request::ManagedPlacementPlan { .. } => Op::ManagedPlacementPlan,
            Request::ManagedSubmit { .. } => Op::ManagedSubmit,
            Request::ManagedSubmitGroup { .. } => Op::ManagedSubmitGroup,
            Request::ManagedConsumerPlan(_) => Op::ManagedConsumerPlan,
            Request::ManagedConsumerAdmit(_) => Op::ManagedConsumerAdmit,
            Request::ManagedReviewPreview(_) => Op::ManagedReviewPreview,
            Request::ManagedReviewDiff { .. } => Op::ManagedReviewDiff,
            Request::ManagedReviewBatchDiff { .. } => Op::ManagedReviewBatchDiff,
            Request::ManagedReviewApprove(_) => Op::ManagedReviewApprove,
            Request::ManagedImport { .. } => Op::ManagedImport,
            Request::FacadeMint { .. } => Op::FacadeMint,
            Request::FacadeRevoke { .. } => Op::FacadeRevoke,
            Request::FacadeCall { .. } => Op::FacadeCall,
            Request::ManagedRegister { .. } => Op::ManagedRegister,
            Request::JobExportPsf { .. } => Op::JobExportPsf,
            Request::Gc { .. } => Op::Gc,
            Request::Inspect { .. } => Op::Inspect,
            Request::AuditExport { .. } => Op::AuditExport,
        }
    }
}

/// The environment of the client a request runs for (ADR 0018, The
/// client's environment).
///
/// A node measures facts, picks carry keys and finds harnesses with the
/// tools this environment names, not with its own: a cache is carried or
/// rebuilt by the toolchain the user's shell runs. A root it does not set
/// is unset for the request, never the node's.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientEnv {
    /// The directories of the client's `PATH`, in order.
    pub path: Vec<PathDir>,
    /// The tool roots the client's environment sets.
    #[serde(default, deserialize_with = "null_as_default")]
    pub roots: Roots,
}

impl ClientEnv {
    /// The environment of this process, as [`ClientEnv::from_vars`] reads it.
    ///
    /// # Errors
    ///
    /// As [`ClientEnv::from_vars`].
    pub fn current() -> Result<Self, EnvError> {
        Self::from_vars(|name| std::env::var_os(name))
    }

    /// The environment whose variables `var` reads: its `PATH` without the
    /// entries that are not absolute, such as `.`, an empty one or a
    /// relative one, which would name a directory of the node's choosing,
    /// and each root it sets to an absolute path. Every entry and root it
    /// keeps is kept as written, `//`, `..` and a trailing `/` included, so
    /// the node finds the tools the client's shell finds.
    ///
    /// # Errors
    ///
    /// An absolute `PATH` entry or root that is not UTF-8: the socket
    /// carries text, and leaving it out would have the node measure
    /// without it.
    pub fn from_vars(var: impl Fn(&str) -> Option<OsString>) -> Result<Self, EnvError> {
        let mut path = Vec::new();
        if let Some(value) = var("PATH") {
            for dir in std::env::split_paths(&value) {
                // An entry split from `PATH` holds no `:`.
                if let Some(dir) = system_path("PATH", dir.as_os_str())?
                    .and_then(|dir| PathDir::from_system(dir).ok())
                {
                    path.push(dir);
                }
            }
        }
        let root = |name: &'static str| match var(name) {
            Some(value) => system_path(name, &value),
            None => Ok(None),
        };
        Ok(Self {
            path,
            roots: Roots {
                cargo_home: root(Roots::CARGO_HOME)?,
                rustup_home: root(Roots::RUSTUP_HOME)?,
                pnpm_home: root(Roots::PNPM_HOME)?,
                xdg_data_home: root(Roots::XDG_DATA_HOME)?,
            },
        })
    }

    /// The `PATH` value to run a tool with.
    #[must_use]
    pub fn path_var(&self) -> OsString {
        let dirs: Vec<&str> = self.path.iter().map(PathDir::as_str).collect();
        dirs.join(":").into()
    }
}

/// `value` of the variable `var` as a [`SystemPath`]; `None` when it is not absolute.
fn system_path(var: &'static str, value: &OsStr) -> Result<Option<SystemPath>, EnvError> {
    if value.as_bytes().first() != Some(&b'/') {
        return Ok(None);
    }
    let text = value.to_str().ok_or_else(|| EnvError {
        var,
        value: value.to_owned(),
    })?;
    // The kernel keeps NUL out of every variable, so an absolute UTF-8 value parses.
    Ok(SystemPath::parse(text).ok())
}

/// A variable of the client's environment that names an absolute path
/// that is not UTF-8, which the client API cannot carry.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "{var} names {}, which is not UTF-8, and the client API carries only UTF-8 paths; rename it or take it out of {var}",
    value.to_string_lossy()
)]
pub struct EnvError {
    /// The variable.
    pub var: &'static str,
    /// The path it names; for `PATH`, the one entry.
    pub value: OsString,
}

/// An absolute path as the operating system resolves it: text that
/// starts with `/` and holds no NUL.
///
/// Unlike the core's [`AbsPath`](fabric_core::path::AbsPath), the one text
/// form of a path Fabric itself writes, it keeps `//`, `.`, `..`, a
/// trailing `/`, a `.git` component and any Unicode form, because the
/// kernel reads it, not Fabric: a tool root or a `PATH` directory names
/// the directory the client's shell names. A relative path is refused,
/// since it would name a directory of the node's choosing.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SystemPath(String);

impl SystemPath {
    /// Checks `text` against the rules and wraps it.
    pub fn parse(text: &str) -> Result<Self, String> {
        if !text.starts_with('/') {
            return Err(format!("{text:?} is not an absolute path"));
        }
        if text.contains('\0') {
            return Err(format!("{text:?} holds a NUL"));
        }
        Ok(Self(text.to_owned()))
    }

    /// The path's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The path.
    #[must_use]
    pub fn as_path(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl AsRef<Path> for SystemPath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

impl fmt::Display for SystemPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for SystemPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SystemPath({:?})", self.0)
    }
}

impl<'de> Deserialize<'de> for SystemPath {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// One directory of a `PATH`: a [`SystemPath`] without a `:`, which would
/// split it in two.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct PathDir(SystemPath);

impl PathDir {
    /// Checks `text` against the rules and wraps it.
    pub fn parse(text: &str) -> Result<Self, String> {
        Self::from_system(SystemPath::parse(text)?)
    }

    /// `dir` as a `PATH` directory, unless it holds a `:`.
    fn from_system(dir: SystemPath) -> Result<Self, String> {
        if dir.as_str().contains(':') {
            return Err(format!(
                "{:?} holds a `:`, which separates PATH entries",
                dir.as_str()
            ));
        }
        Ok(Self(dir))
    }

    /// The directory's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Debug for PathDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PathDir({:?})", self.as_str())
    }
}

impl<'de> Deserialize<'de> for PathDir {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// The tool roots a node takes from a client's environment: the closed
/// set of variables that decide where the tools it measures keep their
/// state. A root that is absent is unset for the request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Roots {
    /// `CARGO_HOME`: where cargo keeps its registry and rustup its proxies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_home: Option<SystemPath>,
    /// `RUSTUP_HOME`: where rustup keeps its toolchains.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rustup_home: Option<SystemPath>,
    /// `PNPM_HOME`: where pnpm lives, and its store when it is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pnpm_home: Option<SystemPath>,
    /// `XDG_DATA_HOME`: where pnpm keeps its store when `PNPM_HOME` is unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xdg_data_home: Option<SystemPath>,
}

impl Roots {
    /// The variable `cargo_home` stands for.
    pub const CARGO_HOME: &str = "CARGO_HOME";
    /// The variable `rustup_home` stands for.
    pub const RUSTUP_HOME: &str = "RUSTUP_HOME";
    /// The variable `pnpm_home` stands for.
    pub const PNPM_HOME: &str = "PNPM_HOME";
    /// The variable `xdg_data_home` stands for.
    pub const XDG_DATA_HOME: &str = "XDG_DATA_HOME";

    /// Every root with its capability and its variable, set or not.
    fn each(&self) -> [(&'static str, &'static str, Option<&SystemPath>); 4] {
        [
            (
                "env.roots.cargo_home",
                Self::CARGO_HOME,
                self.cargo_home.as_ref(),
            ),
            (
                "env.roots.rustup_home",
                Self::RUSTUP_HOME,
                self.rustup_home.as_ref(),
            ),
            (
                "env.roots.pnpm_home",
                Self::PNPM_HOME,
                self.pnpm_home.as_ref(),
            ),
            (
                "env.roots.xdg_data_home",
                Self::XDG_DATA_HOME,
                self.xdg_data_home.as_ref(),
            ),
        ]
    }

    /// Every root with its variable, set or not, so a tool run for the
    /// client gets each one set to the client's value or removed.
    #[must_use]
    pub fn vars(&self) -> [(&'static str, Option<&SystemPath>); 4] {
        self.each().map(|(_, var, value)| (var, value))
    }

    /// The capability a node lists for each root it applies,
    /// `env.roots.<field>`; a client sends an environment only to a node
    /// that lists every root the client knows.
    #[must_use]
    pub fn capabilities() -> [&'static str; 4] {
        Self::default().each().map(|(capability, _, _)| capability)
    }
}

/// A user's decision on a job's work (ADR 0016, Decisions as ledger events).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    /// `fabric job approve`.
    Approve,
    /// `fabric job reject`.
    Reject,
}

/// What a frame from the node says once it welcomed the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Answer {
    /// A step of the command, sent as it happens; more frames follow.
    Event {
        /// The step.
        event: Event,
    },
    /// The command succeeded; the last frame.
    Done {
        /// Its result.
        reply: Reply,
    },
    /// The command was refused or failed; the last frame.
    Refused {
        /// Why.
        refusal: Refusal,
    },
}

/// The result of a request; its kind is the request's op.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reply {
    /// For [`Request::NodeId`].
    NodeId(NodeIdentity),
    /// For [`Request::NodeAdd`].
    NodeAdd(Paired),
    /// For [`Request::NodeList`].
    NodeList(PeerList),
    /// For [`Request::NodePing`].
    NodePing(Pong),
    /// For [`Request::NodeInvite`].
    NodeInvite(Invited),
    /// For [`Request::NodeJoin`].
    NodeJoin(Paired),
    /// For [`Request::NodeRemove`].
    NodeRemove(Unpaired),
    /// For [`Request::NodeStop`].
    NodeStop(Stopping),
    /// For [`Request::Backup`].
    Backup(BackupState),
    /// For [`Request::Takeover`].
    Takeover(Takeover),
    /// For [`Request::NodeClose`].
    NodeClose(Closed),
    /// For [`Request::NodeTunnel`].
    NodeTunnel(Tunneled),
    /// For [`Request::JobNew`].
    JobNew(JobCreated),
    /// For [`Request::JobList`].
    JobList(JobList),
    /// For [`Request::JobStatus`].
    JobStatus(Box<JobStatus>),
    /// For [`Request::JobLog`].
    JobLog(JobLog),
    /// For [`Request::JobRun`]: what to launch.
    JobRun(RunPlan),
    /// For [`Request::JobResume`]: what to launch.
    JobResume(RunPlan),
    /// For [`Request::JobSuspend`].
    JobSuspend(Suspended),
    /// For [`Request::JobMove`]: the job's lease once the move is decided.
    JobMove(Lease),
    /// For [`Request::JobSteal`]: the job's lease once stolen.
    JobSteal(Lease),
    /// For [`Request::JobDecide`].
    JobDecide(Decided),
    /// For [`Request::Doctor`].
    Doctor {
        /// The facts, or the comparison.
        report: DoctorReport,
    },
    /// For [`Request::HarnessStarted`].
    HarnessStarted(Registered),
    /// For [`Request::HarnessSession`].
    HarnessSession(SessionRecorded),
    /// For [`Request::HarnessExited`].
    HarnessExited,
    /// For [`Request::LaunchCheck`]: the plan still holds.
    LaunchCheck,
    /// For [`Request::ManagedCreate`].
    ManagedCreate(Box<ManagedOperation>),
    /// For [`Request::ManagedCancel`].
    ManagedCancel(Box<ManagedOperation>),
    /// For [`Request::ManagedStatus`].
    ManagedStatus(Box<ManagedJob>),
    /// For [`Request::ManagedList`].
    ManagedList(ManagedJobs),
    /// For [`Request::JobRepair`].
    JobRepair(Repaired),
    /// For [`Request::JobExport`].
    JobExport(Exported),
    /// For [`Request::ManagedNote`].
    ManagedNote(Box<ManagedOperation>),
    /// For [`Request::ManagedCheckpoint`].
    ManagedCheckpoint(Box<ManagedOperation>),
    /// For [`Request::ManagedContinue`].
    ManagedContinue(Box<ManagedOperation>),
    /// For [`Request::ManagedSupersede`].
    ManagedSupersede(Box<ManagedOperation>),
    /// For [`Request::ManagedRecover`].
    ManagedRecover(Box<ManagedOperation>),
    /// For [`Request::ManagedInspect`].
    ManagedInspect(Box<Inspection>),
    /// For [`Request::ManagedWait`].
    ManagedWait(Waited),
    /// For [`Request::ManagedDrain`].
    ManagedDrain(DrainReport),
    /// For [`Request::ManagedPlacementPlan`].
    ManagedPlacementPlan(Box<PlacementPlan>),
    /// For [`Request::ManagedSubmitGroup`]. Emitted only after commit.
    ManagedSubmitGroup {
        /// The durable identities in request order.
        jobs: Vec<Admission>,
    },
    /// For [`Request::ManagedSubmit`].
    ManagedSubmit(Box<ManagedOperation>),
    /// The plan was reserved.
    ManagedConsumerPlan,
    /// The consumer was admitted or replayed.
    ManagedConsumerAdmit(Box<ManagedOperation>),
    /// The local review's provenance, status and path.
    ManagedReviewPreview(Box<ManagedReviewPreviewResult>),
    /// Owner-only comparison of the target and acknowledged child.
    ManagedReviewDiff {
        /// The exact selection the authority compared.
        selection: ManagedReviewApprovalPreview,
        /// All changed paths, or none when the caller needs a materialized preview.
        changes: Option<Vec<fabric_core::managed::review_diff::Change>>,
        /// Folders the result names but does not hold, also without `changes`.
        /// Absent when there are none, and from a node before this field.
        #[serde(
            default,
            skip_serializing_if = "LeftOut::is_empty",
            deserialize_with = "null_as_default"
        )]
        left_out: LeftOut,
    },
    /// Owner-only comparisons with shared object verification.
    ManagedReviewBatchDiff {
        /// Exact selections in request order.
        selections: Vec<ManagedReviewApprovalPreview>,
        /// One list per selection, or explicit null for individual comparisons.
        /// An omitted field is a malformed response, never a fallback.
        #[serde(deserialize_with = "Deserialize::deserialize")]
        changes: Option<Vec<Vec<fabric_core::managed::review_diff::Change>>>,
        /// One entry per selection, or absent as in [`Reply::ManagedReviewDiff`].
        #[serde(
            default,
            skip_serializing_if = "none_left_out",
            deserialize_with = "null_as_default"
        )]
        left_out: Vec<LeftOut>,
    },
    /// The locally recorded approval or its exact replay.
    ManagedReviewApprove(Box<ManagedReviewApproval>),
    /// For [`Request::ManagedImport`].
    ManagedImport(Imported),
    /// For [`Request::FacadeMint`].
    FacadeMint(Minted),
    /// For [`Request::FacadeRevoke`].
    FacadeRevoke(Revoked),
    /// For [`Request::FacadeCall`].
    FacadeCall(FacadeEnvelope),
    /// For [`Request::ManagedRegister`].
    ManagedRegister(Box<ManagedOperation>),
    /// For [`Request::JobExportPsf`].
    JobExportPsf(PsfExported),
    /// For [`Request::Gc`].
    Gc(GcReport),
    /// For [`Request::Inspect`].
    Inspect(Box<InspectReport>),
    /// For [`Request::AuditExport`].
    AuditExport(AuditPage),
}

impl Reply {
    /// The op this reply answers.
    #[must_use]
    pub fn op(&self) -> Op {
        match self {
            Reply::NodeId(_) => Op::NodeId,
            Reply::NodeAdd(_) => Op::NodeAdd,
            Reply::NodeList(_) => Op::NodeList,
            Reply::NodePing(_) => Op::NodePing,
            Reply::NodeInvite(_) => Op::NodeInvite,
            Reply::NodeJoin(_) => Op::NodeJoin,
            Reply::NodeRemove(_) => Op::NodeRemove,
            Reply::NodeStop(_) => Op::NodeStop,
            Reply::Backup(_) => Op::Backup,
            Reply::Takeover(_) => Op::Takeover,
            Reply::NodeClose(_) => Op::NodeClose,
            Reply::NodeTunnel(_) => Op::NodeTunnel,
            Reply::JobNew(_) => Op::JobNew,
            Reply::JobList(_) => Op::JobList,
            Reply::JobStatus(_) => Op::JobStatus,
            Reply::JobLog(_) => Op::JobLog,
            Reply::JobRun(_) => Op::JobRun,
            Reply::JobResume(_) => Op::JobResume,
            Reply::JobSuspend(_) => Op::JobSuspend,
            Reply::JobMove(_) => Op::JobMove,
            Reply::JobSteal(_) => Op::JobSteal,
            Reply::JobDecide(_) => Op::JobDecide,
            Reply::Doctor { .. } => Op::Doctor,
            Reply::HarnessStarted(_) => Op::HarnessStarted,
            Reply::HarnessSession(_) => Op::HarnessSession,
            Reply::HarnessExited => Op::HarnessExited,
            Reply::LaunchCheck => Op::LaunchCheck,
            Reply::ManagedCreate(_) => Op::ManagedCreate,
            Reply::ManagedCancel(_) => Op::ManagedCancel,
            Reply::ManagedStatus(_) => Op::ManagedStatus,
            Reply::ManagedList(_) => Op::ManagedList,
            Reply::JobRepair(_) => Op::JobRepair,
            Reply::JobExport(_) => Op::JobExport,
            Reply::ManagedNote(_) => Op::ManagedNote,
            Reply::ManagedCheckpoint(_) => Op::ManagedCheckpoint,
            Reply::ManagedContinue(_) => Op::ManagedContinue,
            Reply::ManagedSupersede(_) => Op::ManagedSupersede,
            Reply::ManagedRecover(_) => Op::ManagedRecover,
            Reply::ManagedInspect(_) => Op::ManagedInspect,
            Reply::ManagedWait(_) => Op::ManagedWait,
            Reply::ManagedDrain(_) => Op::ManagedDrain,
            Reply::ManagedPlacementPlan(_) => Op::ManagedPlacementPlan,
            Reply::ManagedSubmit(_) => Op::ManagedSubmit,
            Reply::ManagedSubmitGroup { .. } => Op::ManagedSubmitGroup,
            Reply::ManagedConsumerPlan => Op::ManagedConsumerPlan,
            Reply::ManagedConsumerAdmit(_) => Op::ManagedConsumerAdmit,
            Reply::ManagedReviewPreview(_) => Op::ManagedReviewPreview,
            Reply::ManagedReviewDiff { .. } => Op::ManagedReviewDiff,
            Reply::ManagedReviewBatchDiff { .. } => Op::ManagedReviewBatchDiff,
            Reply::ManagedReviewApprove(_) => Op::ManagedReviewApprove,
            Reply::ManagedImport(_) => Op::ManagedImport,
            Reply::FacadeMint(_) => Op::FacadeMint,
            Reply::FacadeRevoke(_) => Op::FacadeRevoke,
            Reply::FacadeCall(_) => Op::FacadeCall,
            Reply::ManagedRegister(_) => Op::ManagedRegister,
            Reply::JobExportPsf(_) => Op::JobExportPsf,
            Reply::Gc(_) => Op::Gc,
            Reply::Inspect(_) => Op::Inspect,
            Reply::AuditExport(_) => Op::AuditExport,
        }
    }
}

/// What a fork repair did (ADR 0003, Forks).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Repaired {
    /// The peer whose chain the job had forked from.
    #[serde(with = "text")]
    pub peer: NodeId,
    /// What became of the two chains.
    pub outcome: RepairOutcome,
}

/// What became of two chains of a job a fork had frozen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RepairOutcome {
    /// One chain holds the other, so they no longer fork, and the freeze
    /// is lifted; records the peer holds beyond this node's come with the
    /// next catch-up.
    Unforked,
    /// The peer's chain won by the fork rule: this node took it, kept its
    /// own ledger whole at `kept`, pinned the snapshots only that ledger
    /// published, and lifted the freeze.
    Adopted {
        /// The epoch of the chain taken.
        epoch: Epoch,
        /// Where the ledger this node held is kept.
        kept: PathBuf,
        /// The snapshots only the kept ledger named, now pinned.
        #[serde(with = "text::list")]
        orphans: Vec<SnapshotId>,
    },
    /// A kind of outcome this client does not know; a newer node sent it.
    #[serde(other)]
    Unrecognized,
}

/// What an orphan export captured and pinned (ADR 0003, Orphans).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exported {
    /// The snapshot, which the job's ledger does not name.
    #[serde(with = "text")]
    pub snapshot: SnapshotId,
    /// The workspace it was captured from.
    pub root: PathBuf,
    /// It and each bundle base it needs, all pinned.
    #[serde(with = "text::list")]
    pub chain: Vec<SnapshotId>,
}

/// What a Portable Session Format export wrote (ADR 0029).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PsfExported {
    /// The container directory.
    pub dir: PathBuf,
    /// The document digest: sha256 of `manifest.json`, lowercase hex.
    pub digest: String,
    /// The fidelity the document offers, as the format spells it.
    pub fidelity: String,
    /// The snapshot the document names as its bundle head.
    #[serde(with = "text")]
    pub snapshot: SnapshotId,
    /// The attachments written, by name.
    pub attachments: Vec<String>,
    /// The workspace paths left behind on this node, which the reader must recreate.
    pub left_behind: Vec<String>,
}

/// What `gc` found and did (docs/concepts/residuals.md, ADR 0030).
///
/// Each list is sorted by kind, then by where the item is, so two reports
/// of the same state are equal. A kind, a state or a reason this client
/// does not know is kept as its text: the set grows with what Fabric makes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    /// Whether this call removed what it found, or only reported it.
    pub removing: bool,
    /// What the live set holds: never removed, never listed as a residual.
    pub live: Vec<GcLive>,
    /// What crashed or ended work left, with its label.
    pub residuals: Vec<GcResidual>,
    /// What gc found and keeps, and why: preserved by design, busy, or
    /// not classified.
    pub kept: Vec<GcKept>,
}

impl GcReport {
    /// Whether nothing was found to remove.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.residuals.is_empty()
    }
}

/// Whose an item is: the job, and the tenure (`epoch`, standalone) or the
/// attempt and its generation (managed) it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcLabel {
    /// The job.
    #[serde(with = "text")]
    pub job: JobId,
    /// The standalone tenure, when the item belongs to one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub epoch: Option<Epoch>,
    /// The node that made the item, when its label names one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub node: Option<NodeId>,
    /// The managed task.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub task: Option<TaskId>,
    /// The managed attempt.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub attempt: Option<AttemptId>,
    /// The attempt's generation.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub generation: Option<Generation>,
}

/// One member of the live set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcLive {
    /// `tenure` (a standalone job this node owns at `label.epoch`),
    /// `moving` (a standalone job a move this node started holds until its
    /// target decides), `busy` (an operation runs on the job), `attempt`
    /// (a managed attempt the journal holds `granted`, `running` or
    /// `unknown`, at any generation) or `launch` (an attempt this node's
    /// runner runs now).
    pub holds: String,
    /// Whose.
    pub label: GcLabel,
}

/// Something crashed or ended work left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcResidual {
    /// `harness_state_next`, `harness_state_old`, `restore_staging`,
    /// `harness_group`, `harness_record`, `launch_record`, `launch_group`,
    /// `restored_state`, `captured_state`, `work_package` or
    /// `provider_resource` (docs/concepts/residuals.md).
    pub kind: String,
    /// Its path, for a file or a directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// The process group's leader, for a harness or a launch group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<NonZeroU32>,
    /// The create that made it, for a provider resource.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub operation: Option<OperationId>,
    /// The worker's locator of it, as the journal holds it, for a provider resource.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    /// Whose.
    pub label: GcLabel,
    /// `found` (a dry run), `removed`, `failed`, or `approval_required`
    /// (a provider resource no approval was given for in this call).
    pub state: String,
    /// Why it failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Something gc found and keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcKept {
    /// What it is, as for a residual, or `taken_record`, `departed_copy`,
    /// `orphan_copy` or `unknown`.
    pub kind: String,
    /// Its path, for a file or a directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    /// The create that made it, for a provider resource.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub operation: Option<OperationId>,
    /// Whose, when that can be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<GcLabel>,
    /// `preserved` (kept by design: a departed or orphan copy, a taken
    /// record), `busy` (an operation runs on the job), `moving` (a move
    /// holds the job), `only_copy` (the only harness state the job has),
    /// `unlabeled` (no label gc can read), `other_node` (a label naming
    /// another node), `unknown_job` (a job this node does not hold),
    /// `unknown_attempt` (an attempt the journal here does not hold),
    /// `unlocated` (a provider create with no locator), `unreadable` (a
    /// record of the job gc could not read) or `unidentified` (a recorded
    /// pid whose start time could not be read).
    pub reason: String,
}

/// An owner-local runner maintenance action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DrainAction {
    /// Stop new grants without changing existing attempts.
    Cordon,
    /// Read the current barrier and blockers without writing.
    Status,
    /// Allow new grants again.
    Resume,
    /// Request an exact attempt's planned continuation while cordoned.
    Evacuate {
        /// The source attempt the operator saw.
        #[serde(with = "text")]
        attempt: AttemptId,
        /// A paired runner or the authority.
        #[serde(with = "text")]
        to: NodeId,
    },
}

/// A managed attempt that may still occupy a runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainBlocker {
    /// The managed job.
    #[serde(with = "text")]
    pub job: JobId,
    /// The attempt that may still be on the runner.
    #[serde(with = "text")]
    pub attempt: AttemptId,
    /// Its state or why an automatic handoff was skipped.
    pub reason: String,
}

/// How a [`Request::ManagedWait`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waited {
    /// The mark to pass as `seen` next time. It means nothing by itself.
    #[serde(with = "text")]
    pub changes: u64,
    /// Whether one of the jobs may have changed. `false` when the time is
    /// over, for the first request without `seen`, and when the node has no
    /// place for one more waiting client.
    pub changed: bool,
}

/// A single authority's view, never proof a host is empty globally.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainReport {
    /// The runner.
    #[serde(with = "text")]
    pub node: NodeId,
    /// Whether new grants are blocked.
    pub cordoned: bool,
    /// Static slot ceiling on this authority, absent if unset or on older nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured_slots: Option<NonZeroU16>,
    /// The first blocking attempts.
    pub blockers: Vec<DrainBlocker>,
    /// Further blockers that did not fit.
    pub left_out: u32,
    /// A continuation was accepted for this job, not necessarily completed.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub requested: Option<JobId>,
}

impl DrainReport {
    /// Open slots before load, resource and eligibility checks. Pending
    /// claims count even when the list of blockers is truncated.
    pub fn estimated_available_slots(&self) -> Option<usize> {
        if self.cordoned {
            return Some(0);
        }
        let slots = usize::from(self.configured_slots?.get());
        Some(
            slots
                .saturating_sub(self.blockers.len())
                .saturating_sub(self.left_out as usize),
        )
    }
}

/// A managed job as the client API shows it (ADR 0019).
///
/// Counters travel as canonical decimal strings, so a JavaScript reader
/// never rounds one. A state or status this client does not know is kept
/// as its text: the set grows with the campaigns that add executors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedJob {
    /// The job.
    #[serde(with = "text")]
    pub job: JobId,
    /// Its revision: one per committed change.
    #[serde(with = "text")]
    pub revision: WorkRevision,
    /// The generation of its latest grant, or `1` before any.
    #[serde(with = "text")]
    pub generation: Generation,
    /// `active`, `finished` or `cancelled`.
    pub state: String,
    /// The goal in the user's words.
    pub goal: String,
    /// The harness its primary task runs under.
    #[serde(with = "HarnessDef")]
    pub harness: HarnessKind,
    /// Its primary task.
    #[serde(with = "text")]
    pub primary_task: TaskId,
    /// Its tasks, in the order they were registered.
    pub tasks: Vec<ManagedTask>,
    /// Its attempts, in the order they were granted.
    pub attempts: Vec<ManagedAttempt>,
}

/// One task of a managed job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedTask {
    /// The task.
    #[serde(with = "text")]
    pub task: TaskId,
    /// The task that registered it; absent for the primary task.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub parent: Option<TaskId>,
    /// A child task's label; absent for the primary task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// `open`, `succeeded`, `failed` or `cancelled`.
    pub state: String,
    /// `build`, `test`, `harness` or `opaque` (M5); absent from a node
    /// before M5, which ran every task as a harness.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// The task's last receipt (M5), when an executor reported one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<ReceiptWire>,
    /// What a build or test task runs (M5, the launch path); absent for
    /// a harness task, which runs through its adapter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub program: Option<ProgramWire>,
}

/// The class of a task a client registers: a build or a test (M5, the
/// launch path). A harness task is the job's own, and an opaque one is
/// never registered by a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RegisterClass {
    /// A build: an interrupted one is restarted, never resumed.
    Build,
    /// A test: an interrupted one is recorded interrupted, never passed.
    Test,
}

impl From<RegisterClass> for fabric_core::managed::TaskClass {
    fn from(class: RegisterClass) -> Self {
        match class {
            RegisterClass::Build => fabric_core::managed::TaskClass::Build,
            RegisterClass::Test => fabric_core::managed::TaskClass::Test,
        }
    }
}

/// What a build or test task runs, as the client API writes it
/// (docs/facade-protocol.md, "Launch path"): the command and its
/// arguments, the directory under the attempt's root, and the variables
/// of the node's environment it may see. The node checks it again
/// (`Program::check`) before anything is recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProgramWire {
    /// The command and its arguments; never empty.
    pub argv: Vec<String>,
    /// Where it runs, relative to the attempt's root; the root when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<fabric_core::path::RelPath>,
    /// The variables of the node's environment it may see.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "null_as_default"
    )]
    pub env_allowlist: Vec<fabric_core::env::EnvVarName>,
}

impl From<ProgramWire> for fabric_core::managed::Program {
    fn from(wire: ProgramWire) -> Self {
        fabric_core::managed::Program {
            argv: wire.argv,
            cwd: wire.cwd,
            env_allowlist: wire.env_allowlist,
        }
    }
}

impl From<&fabric_core::managed::Program> for ProgramWire {
    fn from(program: &fabric_core::managed::Program) -> Self {
        ProgramWire {
            argv: program.argv.clone(),
            cwd: program.cwd.clone(),
            env_allowlist: program.env_allowlist.clone(),
        }
    }
}

/// A structured milestone from a managed harness. Contains no harness text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    /// A completed, nonempty message from the agent.
    AgentMessage,
    /// The harness reported starting a tool.
    ToolStarted,
    /// A completed tool was seen before any start or message.
    ToolCompleted,
}

/// Best-effort metadata for the first meaningful event seen on this runner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstActivity {
    /// What the harness reported.
    pub kind: ActivityKind,
    /// Monotonic milliseconds since the runner began launching the harness.
    pub launch_elapsed_ms: u64,
}

/// One attempt of a managed job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedAttempt {
    /// The attempt.
    #[serde(with = "text")]
    pub attempt: AttemptId,
    /// The task it runs.
    #[serde(with = "text")]
    pub task: TaskId,
    /// The generation of its grant.
    #[serde(with = "text")]
    pub generation: Generation,
    /// `granted`, `running`, `succeeded`, `failed`, `cancelled`,
    /// `checkpointed`, `lost` or `unknown`.
    pub status: String,
    /// Fabric node named in the grant. Assignment alone does not establish launch.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub assigned_runner: Option<NodeId>,
    /// Sequence of the first accepted running observation for this grant, when inspected.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub running_observation_seq: Option<EventSeq>,
    /// Recent local activity, only on owner inspection. Never journal evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_activity: Option<FirstActivity>,
    /// Latest fresh runner snapshot for this exact grant. No completion evidence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<fabric_core::managed::launch::AgentActivity>,
    /// The snapshot this attempt started from, when recorded.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub initial_checkpoint: Option<SnapshotId>,
    /// The snapshot a checkpointed attempt left.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub snapshot: Option<SnapshotId>,
}

/// The answer to a managed command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedOperation {
    /// The operation the command became.
    #[serde(with = "text")]
    pub operation: OperationId,
    /// The caller's key for it.
    pub operation_key: OperationKey,
    /// Whether the key was seen before and this is its first answer again.
    pub replayed: bool,
    /// The job as it is now.
    pub job: ManagedJob,
}

/// Every managed job a node's authority holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedJobs {
    /// The jobs, oldest first.
    pub jobs: Vec<ManagedJob>,
    /// How many of the oldest jobs are left out so the rest fit in one
    /// answer; absent when none is. `managed_status` answers for any job.
    #[serde(
        default,
        skip_serializing_if = "is_zero",
        deserialize_with = "null_as_default"
    )]
    pub left_out: u64,
}

/// Where a managed job's workspace comes from, as the client API writes it (M5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ManagedSource {
    /// A repository on the node; local socket only, never over the facade.
    Repository {
        /// Its absolute path.
        path: SystemPath,
    },
    /// A published snapshot.
    Snapshot {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
    },
    /// A git repository at an exact revision.
    Git {
        /// The URI: https, ssh, git+ssh or file, with no userinfo.
        uri: String,
        /// The commit, 40 or 64 lowercase hex characters.
        commit: String,
    },
    /// No source: the workspace starts empty.
    Empty,
    /// A directory on the node, imported into a snapshot first; local socket only.
    Directory {
        /// Its absolute path.
        path: SystemPath,
    },
}

/// How a continuation may carry a session (ADR 0024), from highest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FidelityName {
    /// The same native session, on a node with the same harness and layout.
    NativeSession,
    /// A new native session started from the work package.
    NewNativeSessionWithPackage,
    /// The workspace alone; an explicit opt-in.
    WorkspaceOnly,
}

impl FidelityName {
    /// Every fidelity a policy can allow, from highest.
    pub const ALL: [FidelityName; 3] = [
        FidelityName::NativeSession,
        FidelityName::NewNativeSessionWithPackage,
        FidelityName::WorkspaceOnly,
    ];

    /// The name on the wire.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            FidelityName::NativeSession => "native_session",
            FidelityName::NewNativeSessionWithPackage => "new_native_session_with_package",
            FidelityName::WorkspaceOnly => "workspace_only",
        }
    }
}

/// A secret a job's tasks need by name (ADR 0025), resolved on the node
/// that runs them and never carried by the job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretRefWire {
    /// `[A-Z0-9_]{1,64}`.
    pub name: String,
    /// `any` or `current`: which attempts may read it.
    pub attempt: String,
    /// The resource kinds that may resolve it; `node` in M5.
    pub resource_kinds: Vec<String>,
}

/// Parse the exact OS and architecture reported by a runner. Each component
/// fits the 64 byte platform field of the node protocol.
pub fn parse_platform(text: &str) -> Result<fabric_core::snapshot::Platform, &'static str> {
    let valid = |part: &str| {
        (1..=64).contains(&part.len())
            && part
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    };
    let (os, arch) = text
        .split_once('/')
        .filter(|(os, arch)| valid(os) && valid(arch))
        .ok_or("expected os/arch such as linux/x86_64 or macos/aarch64")?;
    Ok(fabric_core::snapshot::Platform {
        os: os.into(),
        arch: arch.into(),
    })
}

fn read_platform<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    let text = Option::<String>::deserialize(d)?;
    if let Some(value) = &text {
        parse_platform(value).map_err(serde::de::Error::custom)?;
    }
    Ok(text)
}

/// A managed job's policy as the client API writes it (M5): every field
/// optional, each taking its default on the node.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagedPolicy {
    /// How long a quiescence may take, 1000 to 600000 ms; 30000 by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drain_budget_ms: Option<u32>,
    /// The fidelities a continuation may achieve; never empty when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_fidelity: Option<Vec<FidelityName>>,
    /// The secrets the job's tasks need; at most 32.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Vec<SecretRefWire>>,
    /// Workspace paths that may leave the node although they look like secrets; at most 256.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub export_allowlist: Option<Vec<String>>,
    /// The free disk a node needs to run the job; 2 GiB by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_bytes: Option<u64>,
    /// Exact runner OS and architecture, such as `linux/x86_64`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_platform"
    )]
    pub platform: Option<String>,
    /// The one node the job may run on; written as `null` when none, so
    /// the slot is visible, as docs/facade-protocol.md asks.
    #[serde(default, with = "text::option")]
    pub pin: Option<NodeId>,
    /// What the authority does when an attempt's node goes silent (ADR
    /// 0028); `block` by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<RecoveryName>,
}

/// A job's recovery policy by its name on the wire (ADR 0028).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecoveryName {
    /// The job waits for an operator with its state visible.
    Block,
    /// The authority restarts from an acknowledged checkpoint by itself.
    RestartFromAcknowledged,
    /// As above, or from the job's source snapshot when it has no checkpoint.
    RestartFromSource,
}

/// A note on a managed job's history (ADR 0024). On the wire it is an
/// object with one key naming its kind, `decision`, `question` or
/// `answer`; a reader skips a key it does not know beside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NoteWire {
    /// A decision, with the reason it was taken.
    Decision {
        /// What was decided.
        what: String,
        /// Why; never empty.
        reason: String,
    },
    /// A question left open.
    Question {
        /// The question.
        text: String,
    },
    /// An answer to a question recorded at `question`.
    Answer {
        /// The revision the question was recorded at.
        #[serde(with = "text")]
        question: WorkRevision,
        /// The answer.
        text: String,
    },
}

impl<'de> Deserialize<'de> for NoteWire {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Decision {
            what: String,
            reason: String,
        }
        #[derive(Deserialize)]
        struct Question {
            text: String,
        }
        #[derive(Deserialize)]
        struct AnswerBody {
            #[serde(with = "text")]
            question: WorkRevision,
            text: String,
        }
        #[derive(Deserialize)]
        struct Keys {
            #[serde(default)]
            decision: Option<Decision>,
            #[serde(default)]
            question: Option<Question>,
            #[serde(default)]
            answer: Option<AnswerBody>,
        }
        let keys = Keys::deserialize(d)?;
        match (keys.decision, keys.question, keys.answer) {
            (Some(d), None, None) => Ok(NoteWire::Decision {
                what: d.what,
                reason: d.reason,
            }),
            (None, Some(q), None) => Ok(NoteWire::Question { text: q.text }),
            (None, None, Some(a)) => Ok(NoteWire::Answer {
                question: a.question,
                text: a.text,
            }),
            _ => Err(serde::de::Error::custom(
                "a note is exactly one of decision, question or answer",
            )),
        }
    }
}

/// One recorded note with the revision it was recorded at.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoteAt {
    /// The revision.
    #[serde(with = "text")]
    pub revision: WorkRevision,
    /// The note.
    #[serde(flatten)]
    pub note: NoteWire,
}

/// A task receipt as the client API shows it (ADR 0023). Statuses and
/// classes this client does not know are kept as text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptWire {
    /// `running`, `exited`, `interrupted`, `checkpointed` or `blocked`.
    pub status: String,
    /// The exit code, for `exited`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit: Option<i32>,
    /// Whether the task was cut short; an interrupted test never passed.
    pub interrupted: bool,
    /// The snapshot a `checkpointed` receipt left.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub snapshot: Option<SnapshotId>,
    /// Why a `blocked` receipt is blocked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One reason a node ranked where it did (ADR 0026): a bare name, or an
/// object with the value compared, such as `{ "load": 120 }` with the
/// 1-minute load in thousandths. A reason this client does not know is
/// kept as it came, as is every field of one it knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RankWire {
    /// `current_healthy`, `bundle_chain`, `workspace` or `identity`.
    Named(String),
    /// A reason with the value compared, keyed by its name.
    Detailed(serde_json::Map<String, serde_json::Value>),
}

/// One reason a node was excluded (ADR 0026): a bare name, or an object
/// with the values compared. A reason this client does not know is kept
/// as it came.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ExclusionWire {
    /// `no_answer`.
    Named(String),
    /// A reason with the values compared, keyed by its name.
    Detailed(serde_json::Map<String, serde_json::Value>),
}

/// A node's verdict in a placement: an object with one key, `eligible`
/// or `excluded`; a reader skips a key it does not know beside it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VerdictWire {
    /// It may run the job; its rank reasons, in order.
    Eligible {
        /// Why it ranks where it does.
        rank: Vec<RankWire>,
    },
    /// It may not; every reason.
    Excluded {
        /// Why not.
        reasons: Vec<ExclusionWire>,
    },
}

impl<'de> Deserialize<'de> for VerdictWire {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Eligible {
            rank: Vec<RankWire>,
        }
        #[derive(Deserialize)]
        struct Excluded {
            reasons: Vec<ExclusionWire>,
        }
        #[derive(Deserialize)]
        struct Keys {
            #[serde(default)]
            eligible: Option<Eligible>,
            #[serde(default)]
            excluded: Option<Excluded>,
        }
        match Keys::deserialize(d)? {
            Keys {
                eligible: Some(e),
                excluded: None,
            } => Ok(VerdictWire::Eligible { rank: e.rank }),
            Keys {
                eligible: None,
                excluded: Some(x),
            } => Ok(VerdictWire::Excluded { reasons: x.reasons }),
            _ => Err(serde::de::Error::custom(
                "a verdict is exactly one of eligible or excluded",
            )),
        }
    }
}

/// One node a placement considered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateWire {
    /// The node.
    #[serde(with = "text")]
    pub node: NodeId,
    /// Its verdict.
    pub verdict: VerdictWire,
}

/// One placement decision as the journal recorded it (ADR 0026).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementWire {
    /// The event that recorded it.
    #[serde(with = "text")]
    pub seq: EventSeq,
    /// `initial`, `planned_handoff` or `failover`.
    pub kind: String,
    /// The node chosen; `null` when the job was parked.
    #[serde(with = "text::option")]
    pub chosen: Option<NodeId>,
    /// Every candidate, eligible ones first in rank order.
    pub candidates: Vec<CandidateWire>,
}

/// Measurement from a registered node that replied to a placement probe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementMeasurement {
    /// The node's OS.
    pub os: String,
    /// The node's architecture.
    pub arch: String,
    /// Free disk bytes as an unsigned decimal string.
    #[serde(with = "text")]
    pub free_disk_bytes: u64,
    /// One-minute load in thousandths, or null if unavailable.
    pub load_1m_milli: Option<u32>,
    /// When the authority received the answer, in Unix milliseconds.
    pub measured_at_ms: u64,
}

/// One registered node considered in a live placement preview.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementPlanCandidate {
    /// The node and the placement policy's verdict.
    #[serde(flatten)]
    pub candidate: CandidateWire,
    /// Time spent probing the node, in milliseconds.
    pub probe_ms: u32,
    /// The measurement, or null if the node did not answer.
    pub measurement: Option<PlacementMeasurement>,
}

/// Live preview of initial placement for an existing managed job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlacementPlan {
    /// The job.
    #[serde(with = "text")]
    pub job: JobId,
    /// The authority revision the preview used.
    #[serde(with = "text")]
    pub revision: WorkRevision,
    /// Decision time in Unix milliseconds.
    pub decided_at_ms: u64,
    /// The best eligible registered node, or null when none qualify.
    #[serde(with = "text::option")]
    pub recommended: Option<NodeId>,
    /// Registered nodes considered, eligible ones first in rank order.
    pub candidates: Vec<PlacementPlanCandidate>,
}

/// One continuation as the journal recorded it (ADR 0024).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContinuationWire {
    /// The new attempt.
    #[serde(with = "text")]
    pub attempt: AttemptId,
    /// The attempt it continued.
    #[serde(with = "text")]
    pub from: AttemptId,
    /// The fidelity achieved: `native_session`, `new_native_session_with_package` or `workspace_only`.
    pub achieved: String,
    /// The work package's digest, as 64 lowercase hex, when one was built.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
}

/// One provider operation as the journal holds it (ADR 0021, ADR 0022).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderOperationWire {
    /// The operation.
    #[serde(with = "text")]
    pub operation: OperationId,
    /// The attempt it was dispatched under.
    #[serde(with = "text")]
    pub attempt: AttemptId,
    /// The generation it was dispatched under.
    #[serde(with = "text")]
    pub generation: Generation,
    /// The worker profile.
    pub profile: String,
    /// The action.
    pub action: String,
    /// `create`, `mutate` or `destroy`.
    pub effect: String,
    /// Where it is in the reconciliation state machine.
    pub status: String,
    /// The resource it acts on or made, as the worker names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    /// The operation it cleans up after, for a cleanup.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub cleans: Option<OperationId>,
    /// `effect` or `cleanup` (M5, the provider read surface); absent from
    /// a node before it, which a reader takes as `effect` unless `cleans` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purpose: Option<String>,
    /// The resource Fabric sent the action to, as the bridge names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// The scope its last absent answer searched, as canonical JSON.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub searched: Option<String>,
    /// Why the owner abandoned it; set exactly when it is `abandoned`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub abandon_reason: Option<String>,
}

/// One reason no replacement attempt may be granted (ADR 0022).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockerWire {
    /// `create_unresolved`, `exec_may_run` or `stop_not_confirmed`.
    pub kind: String,
    /// The provider operation.
    #[serde(with = "text")]
    pub operation: OperationId,
    /// Its status.
    pub status: String,
}

/// A provider resource that may still exist (ADR 0022).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResidualWire {
    /// The create that made it.
    #[serde(with = "text")]
    pub creating: OperationId,
    /// The create's status.
    pub status: String,
    /// Where the resource is, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locator: Option<String>,
    /// The scope the create's last absent attach searched, when it has no locator.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub searched: Option<String>,
}

/// A selected producer result in an inspection reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointConsumerInputWire {
    /// The child job.
    #[serde(with = "text")]
    pub job: JobId,
    /// The attempt that produced the result.
    #[serde(with = "text")]
    pub attempt: AttemptId,
    /// The grant's generation.
    #[serde(with = "text")]
    pub generation: Generation,
    /// The acknowledged output snapshot.
    #[serde(with = "text")]
    pub result: SnapshotId,
}

/// The exact input binding of a consumer, exposed by owner inspection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointConsumerWire {
    /// The starting snapshot shared by the two child jobs.
    #[serde(with = "text")]
    pub base: SnapshotId,
    /// The assembled snapshot used to start this consumer.
    #[serde(with = "text")]
    pub source: SnapshotId,
    /// The selected child outputs ordered by job ID.
    pub inputs: [CheckpointConsumerInputWire; 2],
}

/// Everything the journal holds about one managed job (M5): the body of
/// `managed_inspect` and of the facade's `inspection`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inspection {
    /// The job, each task with its class and last receipt.
    pub job: ManagedJob,
    /// Whether the job waits for a placement: active, primary open, no attempt.
    pub parked: bool,
    /// Its placement decisions, oldest first.
    pub placements: Vec<PlacementWire>,
    /// Its continuations, oldest first.
    pub continuations: Vec<ContinuationWire>,
    /// Its notes, oldest first.
    pub notes: Vec<NoteAt>,
    /// Its provider operations.
    pub provider_operations: Vec<ProviderOperationWire>,
    /// What blocks a replacement attempt.
    pub blockers: Vec<BlockerWire>,
    /// Provider resources that may still exist.
    pub residuals: Vec<ResidualWire>,
    /// The admitted inputs, returned only by owner-local `managed_inspect`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_consumer: Option<CheckpointConsumerWire>,
}

/// The version of the `inspect` schema; a field is only ever added.
pub const INSPECT_SCHEMA: u32 = 1;

/// The most operations, and the most evidence rows, one `inspect` reply
/// carries: the newest ones, so the reply stays well under the frame limit
/// however long the job has run.
pub const INSPECT_ROWS: u32 = 1_000;

/// The whole managed state of a job, or of one attempt (ADR 0031): the
/// body of `inspect`. Every list is oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InspectReport {
    /// Authority creation time in Unix milliseconds, absent on older nodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_ms: Option<u64>,
    /// Observed bridge operation timestamps, omitted without bridge activity.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub provider_times: Vec<ProviderTiming>,
    /// [`INSPECT_SCHEMA`].
    pub schema: u32,
    /// The attempt the report is narrowed to, when one was asked for.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub attempt: Option<AttemptId>,
    /// The job, its tasks with their last receipts, its placements
    /// (`placements`), its continuations (`continuations`), notes, provider
    /// operations, blockers and residuals, as `managed_inspect` shows them.
    #[serde(flatten)]
    pub inspection: Inspection,
    /// Every attempt with where it runs and what granted it.
    pub attempts: Vec<AttemptRecord>,
    /// One row per generation: the grant that made it and what it superseded.
    pub generations: Vec<GenerationRecord>,
    /// The job's newest operations, accepted or rejected, oldest first: at
    /// most [`INSPECT_ROWS`]; `fabric audit export` holds every one.
    pub operations: Vec<OperationRecord>,
    /// How many older operations `operations` leaves out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub operations_omitted: u64,
    /// The newest evidence rows (checkpoints and exits), oldest first: at
    /// most [`INSPECT_ROWS`].
    pub evidence: Vec<EvidenceRecord>,
    /// How many older evidence rows `evidence` leaves out.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub evidence_omitted: u64,
    /// The newest event a report recorded, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_report: Option<ReportRecord>,
}

/// The authority's observation window for one bridge operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderTiming {
    /// The provider operation.
    #[serde(with = "text")]
    pub operation: OperationId,
    /// Its attempt generation.
    pub generation: u64,
    /// Unix milliseconds at dispatch.
    pub dispatched_ms: u64,
    /// Unix milliseconds at the latest recorded update, possibly still in progress.
    pub updated_ms: u64,
}

/// An attempt as `inspect` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttemptRecord {
    /// The attempt.
    #[serde(with = "text")]
    pub attempt: AttemptId,
    /// Its task.
    #[serde(with = "text")]
    pub task: TaskId,
    /// Its generation.
    pub generation: u64,
    /// `granted`, `running`, `succeeded`, `failed`, `cancelled`,
    /// `checkpointed`, `lost` or `unknown`.
    pub status: String,
    /// The node it runs on.
    #[serde(with = "text")]
    pub node: NodeId,
    /// The operation that granted it.
    #[serde(with = "text")]
    pub granted_by: OperationId,
    /// The snapshot it started from, 64 lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_checkpoint: Option<String>,
    /// The newest checkpoint it left, 64 lowercase hex.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_checkpoint: Option<String>,
    /// Unix milliseconds when the granting command was accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_ms: Option<u64>,
    /// Unix milliseconds of the preceding generation's end, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_end_ms: Option<u64>,
    /// Unix milliseconds of the first accepted running observation, if recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_running_ms: Option<u64>,
    /// Unix milliseconds of its grant.
    pub granted_ms: u64,
    /// Unix milliseconds of its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_ms: Option<u64>,
}

/// One generation of a job: the grant that made it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenerationRecord {
    /// The generation.
    pub generation: u64,
    /// Its attempt.
    #[serde(with = "text")]
    pub attempt: AttemptId,
    /// The operation that granted it.
    #[serde(with = "text")]
    pub granted_by: OperationId,
    /// That operation's kind: `create_job`, `start_attempt` or `continue`.
    pub granted_by_kind: String,
    /// The generation this grant ended, for every grant after the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<u64>,
}

/// An operation as `inspect` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationRecord {
    /// The operation.
    #[serde(with = "text")]
    pub operation: OperationId,
    /// The caller's key.
    pub operation_key: String,
    /// The command's kind, as the journal names it.
    pub kind: String,
    /// `accepted`, `dispatched`, `succeeded`, `failed`, `cancelled`,
    /// `rejected` or `unknown`.
    pub status: String,
    /// The job's revision after it; absent for a rejected one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    /// The refusal code of a rejected one, as `managed_refused` names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
    /// Unix milliseconds of its acceptance or rejection.
    pub accepted_ms: u64,
    /// Unix milliseconds of its last change.
    pub updated_ms: u64,
}

/// An evidence row as `inspect` shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceRecord {
    /// The event that recorded it.
    pub seq: u64,
    /// `checkpoint` or `exit`.
    pub kind: String,
    /// The attempt it is evidence of.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub attempt: Option<AttemptId>,
    /// The job's revision then.
    pub revision: u64,
    /// What it refers to: a snapshot id, or how the attempt exited.
    #[serde(rename = "ref")]
    pub reference: String,
    /// Its digest, 64 lowercase hex: a snapshot's, or a cut's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Unix milliseconds of its event.
    pub at_ms: u64,
}

/// The newest event a report recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportRecord {
    /// Its sequence number.
    pub seq: u64,
    /// The event kind, for example `attempt_observed` or `receipts_recorded`.
    pub kind: String,
    /// The attempt it names.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub attempt: Option<AttemptId>,
    /// Unix milliseconds of its commit.
    pub at_ms: u64,
}

/// One page of `audit_export`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditPage {
    /// The rows, in the audit order.
    pub records: Vec<AuditRecord>,
    /// The cursor of the next page; absent on the last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// One audit row (ADR 0031). Digests are 64 lowercase hex; times are
/// Unix milliseconds. The order is `at_ms`, then the type in the order
/// below, then the row's id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AuditRecord {
    /// A command the authority accepted or rejected.
    Operation {
        /// When.
        at_ms: u64,
        /// The operation.
        #[serde(with = "text")]
        operation: OperationId,
        /// The job it named.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        job: Option<JobId>,
        /// The command's kind.
        kind: String,
        /// `accept` or `reject`.
        decision: String,
        /// Its status now.
        status: String,
        /// The refusal code of a rejected one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        refusal: Option<String>,
        /// SHA-256 of the caller's idempotency key.
        key_digest: String,
    },
    /// An event of the job's chain, without its body.
    Event {
        /// When.
        at_ms: u64,
        /// Its sequence number.
        seq: u64,
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The revision of its batch.
        revision: u64,
        /// The operation whose command made it.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        operation: Option<OperationId>,
        /// The event kind.
        kind: String,
        /// Its digest.
        digest: String,
        /// The previous event's digest; absent for a job's first.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prev_digest: Option<String>,
    },
    /// A checkpoint or exit evidence row.
    Evidence {
        /// When its event was recorded.
        at_ms: u64,
        /// That event.
        seq: u64,
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The attempt.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        attempt: Option<AttemptId>,
        /// `checkpoint` or `exit`.
        kind: String,
        /// SHA-256 of its ref.
        ref_digest: String,
        /// Its own digest, when it has one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        digest: Option<String>,
    },
    /// An effect asked of a provider over the bridge.
    ProviderOperation {
        /// When it was dispatched.
        at_ms: u64,
        /// The operation.
        #[serde(with = "text")]
        operation: OperationId,
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The task.
        #[serde(with = "text")]
        task: TaskId,
        /// The attempt.
        #[serde(with = "text")]
        attempt: AttemptId,
        /// The generation.
        generation: u64,
        /// The worker profile.
        profile: String,
        /// The action.
        action: String,
        /// `create`, `mutate` or `destroy`.
        effect_class: String,
        /// `effect` or `cleanup`.
        purpose: String,
        /// Its status.
        status: String,
        /// The worker's answer code, when it is a code.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        /// `none`, `applied`, `pending` or `unknown`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effect: Option<String>,
        /// The journal's digest of its locator.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        locator_key: Option<String>,
    },
}

/// Exact jobs and operations for a scoped mint. Both fields are required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScopedGrantWire {
    /// Operation allowlist, with an empty list granting no rights.
    pub allow: Vec<fabric_core::managed::facade::FacadeOperation>,
    /// The jobs covered by the token.
    pub jobs: GrantJobsWire,
}

/// Job selection within a scoped mint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GrantJobsWire {
    /// All owned jobs.
    Any(AnyWord),
    /// Explicit list of owned jobs.
    Jobs(#[serde(with = "text::list")] Vec<JobId>),
}

/// The jobs a facade token may act on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum JobScopeWire {
    /// Tagged grant. Old authorities refuse this object before minting.
    Scoped(ScopedGrantWire),
    /// Every job of the owner: the string `any`.
    Any(AnyWord),
    /// These jobs.
    Jobs(#[serde(with = "text::list")] Vec<JobId>),
}

impl JobScopeWire {
    /// Convert older mint call shapes to an explicit read-only delegation.
    /// A server without operation scopes cannot decode the resulting object.
    #[must_use]
    pub fn scoped(self) -> ScopedGrantWire {
        let jobs = match self {
            Self::Scoped(grant) => return grant,
            Self::Any(any) => GrantJobsWire::Any(any),
            Self::Jobs(jobs) => GrantJobsWire::Jobs(jobs),
        };
        ScopedGrantWire {
            jobs,
            allow: fabric_core::managed::facade::FacadeOperation::read_only()
                .into_iter()
                .collect(),
        }
    }
}

/// The nodes a facade token may pin or place on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResourceScopeWire {
    /// Every node: the string `any`.
    Any(AnyWord),
    /// These nodes.
    Nodes(#[serde(with = "text::list")] Vec<NodeId>),
}

/// The one word `any`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnyWord {
    /// `any`.
    Any,
}

/// A facade token just minted; the bearer is shown once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Minted {
    /// The token's id, its revocation handle.
    pub token_id: String,
    /// The bearer, 64 lowercase hex characters, never stored by the node.
    pub bearer: String,
}

/// Whether a revoke found a live token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revoked {
    /// `false` when the id was unknown or already revoked.
    pub revoked: bool,
}

/// A facade message or answer carried on the client API unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FacadeEnvelope {
    /// The message.
    pub message: serde_json::Value,
}

/// What an import captured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Imported {
    /// The snapshot, which a `managed_submit` with a `snapshot` source starts from.
    #[serde(with = "text")]
    pub snapshot: SnapshotId,
}

impl From<&ManagedState> for ManagedJob {
    fn from(state: &ManagedState) -> Self {
        ManagedJob::new(&state.job, &state.tasks, &state.attempts)
    }
}

impl ManagedJob {
    /// The job as the client API shows it, from the job, its tasks and its
    /// attempts alone.
    #[must_use]
    pub fn new(
        job: &fabric_core::managed::ManagedJob,
        tasks: &[fabric_core::managed::Task],
        attempts: &[fabric_core::managed::Attempt],
    ) -> Self {
        ManagedJob {
            job: job.id,
            revision: job.revision,
            generation: job.generation,
            state: match job.state {
                JobState::Active => "active",
                JobState::Finished => "finished",
                JobState::Cancelled => "cancelled",
            }
            .to_owned(),
            goal: job.intent.goal.clone(),
            harness: job.intent.harness.clone(),
            primary_task: job.primary,
            tasks: tasks
                .iter()
                .map(|task| ManagedTask {
                    task: task.id,
                    parent: task.parent,
                    label: match &task.kind {
                        TaskKind::Primary => None,
                        TaskKind::Child { label } => Some(label.clone()),
                    },
                    state: match task.state {
                        TaskState::Open => "open",
                        TaskState::Succeeded => "succeeded",
                        TaskState::Failed => "failed",
                        TaskState::Cancelled => "cancelled",
                    }
                    .to_owned(),
                    class: None,
                    receipt: None,
                    program: task.program.as_ref().map(ProgramWire::from),
                })
                .collect(),
            attempts: attempts
                .iter()
                .map(|attempt| ManagedAttempt {
                    attempt: attempt.id,
                    task: attempt.task,
                    generation: attempt.generation,
                    status: match attempt.status {
                        AttemptStatus::Granted => "granted",
                        AttemptStatus::Running => "running",
                        AttemptStatus::Succeeded => "succeeded",
                        AttemptStatus::Failed => "failed",
                        AttemptStatus::Cancelled => "cancelled",
                        AttemptStatus::Checkpointed { .. } => "checkpointed",
                        AttemptStatus::Lost => "lost",
                        AttemptStatus::Unknown => "unknown",
                        AttemptStatus::Superseded { .. } => "superseded",
                    }
                    .to_owned(),
                    assigned_runner: Some(match attempt.resource {
                        fabric_core::managed::ResourceRef::Node { node } => node,
                    }),
                    running_observation_seq: None,
                    first_activity: None,
                    activity: None,
                    initial_checkpoint: attempt.initial_checkpoint,
                    snapshot: match attempt.status {
                        AttemptStatus::Checkpointed { snapshot } => Some(snapshot),
                        _ => None,
                    },
                })
                .collect(),
        }
    }
}

/// A node's identity and where it listens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeIdentity {
    /// The node's id.
    #[serde(with = "text")]
    pub node: NodeId,
    /// The address both transports listen on.
    pub listen: SocketAddr,
    /// What people call it here: a label, never an identity. Two nodes may
    /// have one name. Absent when it has none, or from an older node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A peer just paired.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Paired {
    /// The peer.
    #[serde(with = "text")]
    pub node: NodeId,
    /// The address this node dials it at; absent when this node never dials it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub addr: Option<String>,
    /// What people call it here: a label, never an identity. Two nodes may
    /// have one name. Absent when it has none, or from an older node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A join code. It lets its holder pair a machine with the node that made
/// it, so it prints redacted; [`JoinCode::as_str`] is the one way out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct JoinCode(String);

impl JoinCode {
    /// Wraps a code's text.
    #[must_use]
    pub fn new(text: String) -> Self {
        Self(text)
    }

    /// The code's text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for JoinCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JoinCode(<redacted>)")
    }
}

/// A node this one no longer trusts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unpaired {
    /// The node.
    #[serde(with = "text")]
    pub node: NodeId,
    /// Whether it was paired before.
    pub removed: bool,
    /// Where the SSH connection to it led, which ended with the pairing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<String>,
}

/// An SSH connection that leads to another machine's node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tunneled {
    /// Its end on this machine, `host:port`: where the other node answers.
    pub addr: String,
}

/// A node that stops now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stopping {
    /// The node.
    #[serde(with = "text")]
    pub node: NodeId,
    /// How many jobs ran here when it was told to stop.
    pub jobs: u64,
}

/// Who keeps a copy of whose list of managed jobs (ADR 0037).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupState {
    /// The backup of this node, when one is chosen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<ChosenBackup>,
    /// What this node keeps, when it is the backup of another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keeps: Option<KeptCopy>,
    /// The node that took over the jobs of this one.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub managed_by: Option<NodeId>,
}

/// The backup of a node, as that node knows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChosenBackup {
    /// The backup.
    #[serde(with = "text")]
    pub node: NodeId,
    /// Its name here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// When it asked for a copy last; absent when it did not since this
    /// node started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heard_at_ms: Option<u64>,
    /// The list as it was at this time is there; absent before that is
    /// known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied_at_ms: Option<u64>,
    /// How many saved results and starting points are not there yet.
    #[serde(default)]
    pub files_missing: u32,
    /// How many unfinished jobs of its own it has. It cannot take over
    /// until they end.
    #[serde(default)]
    pub own_unfinished: u64,
    /// The machines paired with this node that the backup does not reach;
    /// only answered when it is chosen.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "text::list")]
    pub cannot_reach: Vec<NodeId>,
}

/// What a backup keeps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeptCopy {
    /// The node whose list it is.
    #[serde(with = "text")]
    pub node: NodeId,
    /// Its name here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The copy is the list as it was at this time; absent before the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copied_at_ms: Option<u64>,
    /// How many saved results and starting points are not here yet.
    #[serde(default)]
    pub files_missing: u32,
    /// How many unfinished jobs of its own this node has. It cannot take
    /// over until they end.
    #[serde(default)]
    pub own_unfinished: u64,
}

/// How the jobs change hands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TakeoverKind {
    /// The last manager answers: it stops first and gives its last copy.
    Planned,
    /// It does not answer: what came after the copy is lost.
    Lost,
}

/// What a takeover does, or did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Takeover {
    /// The node that managed the jobs until now.
    #[serde(with = "text")]
    pub from: NodeId,
    /// Its name here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// How the jobs change hands.
    pub how: TakeoverKind,
    /// Whether this node manages them now; false for a preview.
    pub done: bool,
    /// The list is taken over as it was at this time.
    pub copied_at_ms: u64,
    /// How many jobs are not finished.
    pub unfinished: u64,
    /// How many of them run now and start again.
    pub restarting_count: u64,
    /// The first of those.
    pub restarting: Vec<Restarting>,
    /// The machines some of them run on that do not answer this node. What
    /// runs there can go on until they do; its result is not taken.
    #[serde(default, skip_serializing_if = "Vec::is_empty", with = "text::list")]
    pub unreachable: Vec<NodeId>,
    /// How many saved results and starting points are not on this node.
    #[serde(default)]
    pub files_missing: u32,
    /// Where the list this node had before is kept, when it had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub set_aside: Option<String>,
}

/// A job that ran when the jobs changed hands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Restarting {
    /// The job.
    #[serde(with = "text")]
    pub job: JobId,
    /// Where it ran.
    #[serde(with = "text")]
    pub node: NodeId,
    /// How its goal begins.
    pub goal: String,
}

/// A node that other machines cannot dial any more.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Closed {
    /// Where the node listens now, on this machine only.
    pub listen: SocketAddr,
    /// The addresses it stopped listening on; empty when there were none.
    pub closed: Vec<SocketAddr>,
}

/// An open invite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Invited {
    /// What the other machine joins with, once.
    pub code: JoinCode,
    /// The address this node listens on now.
    pub listen: SocketAddr,
    /// The addresses in the code, in the order the other machine tries them.
    pub addrs: Vec<String>,
    /// How long the invite stays open, in milliseconds.
    pub ttl_ms: u64,
}

/// The paired peers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerList {
    /// One entry per peer, in the peer book's order, the last ones when all
    /// of them would not fit in one answer.
    pub peers: Vec<Peer>,
    /// How many of the first peers are left out; absent when none is.
    #[serde(
        default,
        skip_serializing_if = "is_zero",
        deserialize_with = "null_as_default"
    )]
    pub left_out: u64,
}

/// The SSH connection this node reaches a peer through (ADR 0035).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerTunnel {
    /// The machine, as the user named it to `ssh`.
    pub destination: String,
    /// Why the connection is not up; absent while it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub down: Option<String>,
}

/// One paired peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    /// The peer.
    #[serde(with = "text")]
    pub node: NodeId,
    /// The addresses the user paired it at, newest first; empty when this node never dials it.
    pub addrs: Vec<String>,
    /// Whether a session with it is open now.
    pub connected: bool,
    /// What people call it here: a label, never an identity. Two nodes may
    /// have one name. Absent when it has none, or from an older node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// When it and this node paired with a join code, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joined_ms: Option<u64>,
    /// The Fabric it ran when it last connected since this node started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// Whether that Fabric and this node's cannot work together.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub incompatible: bool,
    /// The SSH connection it is reached through; absent for a peer dialed
    /// directly, or from an older node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tunnel: Option<PeerTunnel>,
}

/// A peer's answer to a ping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pong {
    /// The peer.
    #[serde(with = "text")]
    pub node: NodeId,
    /// The round trip, in milliseconds.
    pub rtt_ms: u64,
    /// The wire the session runs on.
    pub wire: Wire,
    /// The peer's clock minus this node's, in milliseconds.
    pub clock_skew_ms: i64,
}

/// The wire a session with a peer runs on (ADR 0013).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Wire {
    /// QUIC.
    Quic,
    /// TCP with TLS and the multiplexer.
    TcpTls,
}

impl fmt::Display for Wire {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Wire::Quic => "quic",
            Wire::TcpTls => "tcp+tls",
        })
    }
}

/// A job just made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobCreated {
    /// The job.
    #[serde(with = "text")]
    pub job: JobId,
    /// Its root: a clone of the repository under `~/fabric/jobs`.
    pub root: PathBuf,
    /// The repository it was cloned from.
    pub repo: PathBuf,
    /// The harness it starts under.
    #[serde(with = "HarnessDef")]
    pub harness: HarnessKind,
    /// The epoch this node owns it at.
    pub epoch: Epoch,
}

/// Every job a node knows.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobList {
    /// The jobs whose ledgers opened, by id.
    pub jobs: Vec<JobSummary>,
    /// The jobs whose ledgers did not open, which the node leaves closed.
    pub closed: Vec<ClosedJob>,
    /// How many of the oldest jobs are left out so the rest fit in one
    /// answer, the closed ones listed after the others; absent when none
    /// is. `job_status` answers for any job.
    #[serde(
        default,
        skip_serializing_if = "is_zero",
        deserialize_with = "null_as_default"
    )]
    pub left_out: u64,
}

/// One job in a list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobSummary {
    /// The job.
    #[serde(with = "text")]
    pub job: JobId,
    /// What this node is for it.
    pub standing: Standing,
    /// The job's epoch.
    pub epoch: Epoch,
    /// The goal's first line, cut to 72 characters with `...` after a cut,
    /// and with ` ...` when more lines follow; `job_status` has the whole goal.
    pub goal: String,
}

/// What a node is for a job, in one word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// It owns the job and may run it.
    Owner,
    /// It started a move and waits for the target's decision.
    Departing,
    /// It handed the job to another node.
    Departed,
    /// It holds a copy of the ledger and nothing else.
    Replica,
    /// A peer's ledger forked from this one, so the job never runs here again.
    Frozen,
    /// The record that says whether the job is frozen could not be read.
    Unreadable,
}

impl fmt::Display for Standing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Standing::Owner => "owner",
            Standing::Departing => "departing",
            Standing::Departed => "departed",
            Standing::Replica => "replica",
            Standing::Frozen => "frozen",
            Standing::Unreadable => "unreadable",
        })
    }
}

/// A job whose ledger did not open on the node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClosedJob {
    /// The job.
    #[serde(with = "text")]
    pub job: JobId,
    /// Why it did not open.
    pub error: String,
}

/// One job's state on the node that answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStatus {
    /// The job.
    #[serde(with = "text")]
    pub job: JobId,
    /// The node that answers.
    #[serde(with = "text")]
    pub node: NodeId,
    /// The goal.
    pub goal: String,
    /// The harness the job runs under.
    #[serde(with = "HarnessDef")]
    pub harness: HarnessKind,
    /// The owner of record.
    #[serde(with = "text")]
    pub owner: NodeId,
    /// The current epoch.
    pub epoch: Epoch,
    /// What the answering node is for the job.
    pub view: View,
    /// The latest published snapshot, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<SnapshotState>,
    /// The workspace on the answering node, if it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<Workspace>,
    /// Why the node could not read the job's workspace marker, when it
    /// could not; `workspace` is then absent and says nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_unreadable: Option<String>,
    /// Whether a harness the node launched for the job runs.
    pub process: Process,
    /// How many records the ledger holds.
    pub records: u64,
    /// The paired peers that have not acknowledged a copy of the owner's
    /// last suspend, as far as the node knows; absent when there is none.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "text::list::serialize",
        deserialize_with = "text::list::null_as_empty"
    )]
    pub no_copy_on: Vec<NodeId>,
}

/// What a node is for a job, with what it knows about the others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum View {
    /// It owns the job.
    Owner,
    /// It started a move and the job is frozen until the target decides.
    Departing {
        /// The open move.
        #[serde(with = "text")]
        move_id: MoveId,
        /// The node that decides it.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// It handed the job to `owner`; its copy never runs.
    Departed {
        /// The owner.
        #[serde(with = "text")]
        owner: NodeId,
        /// The current epoch.
        epoch: Epoch,
    },
    /// It holds a replica of the ledger.
    Replica {
        /// The owner.
        #[serde(with = "text")]
        owner: NodeId,
        /// The current epoch.
        epoch: Epoch,
    },
    /// A peer's ledger at an epoch at least as high forked from this one.
    Frozen {
        /// The peer to continue on.
        #[serde(with = "text")]
        peer: NodeId,
        /// The highest epoch in the peer's ledger.
        epoch: Epoch,
    },
    /// The node's fork record for the job could not be read, so whether a
    /// peer froze the job here is not known.
    Unreadable {
        /// Why, in the node's words.
        error: String,
    },
}

/// The latest published snapshot of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotState {
    /// The snapshot.
    #[serde(with = "text")]
    pub id: SnapshotId,
    /// Whether the job is suspended in it, or was resumed since.
    pub suspended: bool,
    /// Whether it carries a harness session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SnapshotSession>,
}

/// Whether a snapshot carries a harness session (gate finding F9).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SnapshotSession {
    /// It holds the state of a harness session, which a resume continues.
    Captured,
    /// It holds none, so the conversation does not continue on another node.
    NotCaptured,
    /// The node could not read the snapshot's manifest.
    Unreadable {
        /// Why, in the node's words.
        error: String,
    },
}

/// The workspace a node holds for a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    /// Its root.
    pub root: PathBuf,
    /// What it holds.
    pub state: WorkspaceState,
}

/// What a workspace holds, as the node's marker and its relation to the job say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WorkspaceState {
    /// The owner's workspace of this tenure.
    Current {
        /// What the marker says it holds.
        marker: Marker,
    },
    /// The owner's workspace was left by an earlier tenure; a resume sets it aside.
    Stale {
        /// The epoch its marker was written at.
        left_at: Epoch,
    },
    /// Clean at the snapshot offered to `target`, waiting for its decision.
    AwaitingDecision {
        /// The target of the open move.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// Clean at a published snapshot on a node that does not own the job; moved aside at the next settle.
    CleanCopy,
    /// May hold changes made after the last snapshot; nothing deletes it.
    Orphan,
}

/// What a workspace marker says (ADR 0004).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Marker {
    /// A harness may have changed it since the last snapshot.
    Live,
    /// A suspend did not finish.
    Suspending,
    /// It holds exactly this snapshot.
    Clean {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
    },
    /// A restore of this snapshot did not finish.
    Restoring {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
    },
}

/// Whether the harness a node launched for a job runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Process {
    /// No harness runs.
    NotRunning,
    /// The recorded harness runs.
    Running {
        /// Its pid, which is its process group.
        pid: NonZeroU32,
        /// The epoch it was launched under.
        epoch: Epoch,
    },
    /// The harness exited and processes it started still run in its group.
    GroupRemains {
        /// The group, named by the harness's pid.
        pid: NonZeroU32,
    },
    /// A process leads the recorded harness's group, and its start time
    /// could not be read, so whether it is still the harness is not known.
    Unconfirmed {
        /// The group, named by the harness's pid.
        pid: NonZeroU32,
    },
    /// The node's record of the harness could not be read, so whether one
    /// runs is not known.
    Unreadable {
        /// Why, in the node's words.
        error: String,
    },
}

/// A job's ledger, or its latest records when all of them would not fit in one answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobLog {
    /// How many of the first records are left out.
    #[serde(default, deserialize_with = "null_as_default")]
    pub left_out: u64,
    /// The records after those, first to last.
    pub records: Vec<LogRecord>,
}

/// One ledger record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRecord {
    /// The record's id.
    #[serde(with = "text")]
    pub id: EventId,
    /// The epoch it was written under.
    pub epoch: Epoch,
    /// When its writer wrote it, in Unix milliseconds.
    pub at: u64,
    /// What it says happened.
    pub event: LedgerEvent,
}

/// What a ledger record says happened (ADR 0002).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum LedgerEvent {
    /// The job was created.
    Created {
        /// The node that created it.
        #[serde(with = "text")]
        created_by: NodeId,
        /// The harness it started under.
        #[serde(with = "HarnessDef")]
        harness: HarnessKind,
        /// The goal.
        goal: String,
    },
    /// The owner committed to a move.
    MoveStarted {
        /// The move.
        #[serde(with = "text")]
        move_id: MoveId,
        /// The node that decides it.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// The target imported the move.
    MoveImported {
        /// The move.
        #[serde(with = "text")]
        move_id: MoveId,
        /// The node the job came from.
        #[serde(with = "text")]
        from: NodeId,
    },
    /// The target declined the move.
    MoveAborted {
        /// The move.
        #[serde(with = "text")]
        move_id: MoveId,
    },
    /// `by` took the job from `from` without consent.
    Stolen {
        /// The new owner.
        #[serde(with = "text")]
        by: NodeId,
        /// The owner of record at the time.
        #[serde(with = "text")]
        from: NodeId,
        /// The user's reason, or empty.
        reason: String,
    },
    /// A snapshot is complete in the owner's store.
    SnapshotPublished {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
        /// The snapshot it follows.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        parent: Option<SnapshotId>,
    },
    /// The harness stopped and the workspace is in `snapshot`.
    Suspended {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
    },
    /// A harness was launched on `node`.
    Resumed {
        /// The node.
        #[serde(with = "text")]
        node: NodeId,
        /// The snapshot restored first, if any.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        snapshot: Option<SnapshotId>,
        /// The harness.
        #[serde(with = "HarnessDef")]
        harness: HarnessKind,
    },
    /// The job references another environment spec.
    EnvSpecChanged {
        /// The spec.
        #[serde(with = "text")]
        env_spec: EnvSpecId,
    },
    /// A decision in words.
    DecisionRecorded {
        /// The decision.
        text: String,
    },
    /// Free text.
    Note {
        /// The note.
        text: String,
    },
    /// A kind of record this client does not know; a later ledger format wrote it.
    #[serde(other)]
    Unrecognized,
}

/// What to launch for a job, as the node decided it.
///
/// A field this client does not know is refused, not skipped, here and in
/// [`HarnessConfig`] and [`AcpSettings`]: the launch must apply every
/// setting of the plan, and a client that dropped one would launch a
/// harness configured otherwise than the node captures and restores it,
/// with nothing to tell either side (ADR 0018, Compatibility, rule 2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunPlan {
    /// The job.
    #[serde(with = "text")]
    pub job: JobId,
    /// The epoch the node owns the job at; the launch is fenced on it.
    pub epoch: Epoch,
    /// The ledger head the plan was made at; a launch sends it back in
    /// `launch_check`, which refuses once the job moved past it.
    #[serde(with = "text")]
    pub head: RecordHash,
    /// The workspace root.
    pub root: PathBuf,
    /// The harness to launch.
    #[serde(with = "HarnessDef")]
    pub harness: HarnessKind,
    /// The session to continue; a new one when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<SessionId>,
    /// The newest harness version known to have written that session,
    /// which the launch's resume guard refuses to go below.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_writer: Option<HarnessVersion>,
    /// The job's goal, the first message of a new session.
    pub goal: String,
    /// The node's harness configuration for the plan's harness, which the
    /// launch must use, so a harness runs under the settings the node
    /// captures and restores it with.
    #[serde(default, deserialize_with = "null_as_default")]
    pub harness_config: HarnessConfig,
    /// The home the node captures and restores harness state under; a
    /// launch under another home would keep the session where the node
    /// never looks, so a client launches only under this one.
    pub home: PathBuf,
}

/// A node's harness configuration, from its `harness.toml` (ADR 0016).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessConfig {
    /// ACP agents' settings, by program name.
    #[serde(default, deserialize_with = "null_as_default")]
    pub acp: std::collections::BTreeMap<String, AcpSettings>,
}

/// One ACP agent's settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AcpSettings {
    /// Where the agent keeps its sessions; a relative path is under the home.
    pub state_dir: PathBuf,
}

/// A suspend's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Suspended {
    /// The snapshot the job is suspended in.
    #[serde(with = "text")]
    pub snapshot: SnapshotId,
    /// The paired peers without a copy of it yet; absent when each has one.
    /// The node goes on copying after this answer.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "text::list::serialize",
        deserialize_with = "text::list::null_as_empty"
    )]
    pub no_copy_on: Vec<NodeId>,
}

/// Who owns a job, at which epoch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// The owner.
    #[serde(with = "text")]
    pub owner: NodeId,
    /// The epoch.
    pub epoch: Epoch,
}

/// A decision recorded in the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decided {
    /// The text the record holds: `approved` or `rejected`, then the note after a colon.
    pub text: String,
}

/// What `doctor` reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum DoctorReport {
    /// This node's facts, sorted by name.
    Facts {
        /// The facts.
        facts: Vec<Fact>,
    },
    /// This node's facts compared with a peer's, row by row (ADR 0008).
    Compared {
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
        /// The rows.
        rows: Vec<PreflightRow>,
        /// What the peer would do with each ignored path of the named
        /// job's latest snapshot; absent when no job was named.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        carry: Option<CarryReport>,
    },
}

/// What a peer would do with each ignored path of a job's latest
/// snapshot, as `doctor` reports it before a move (ADR 0012). A move
/// decides again on the snapshot it takes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarryReport {
    /// The snapshot decided on; absent when the job has none yet, and a
    /// move decides each path once it has suspended the job.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "text::option"
    )]
    pub snapshot: Option<SnapshotId>,
    /// The first paths, each with what the peer would do with it.
    pub paths: Vec<CarryLine>,
    /// The paths after those, counted by verdict.
    pub more: Vec<VerdictCount>,
    /// The first paths the peer can neither use nor make again, which stop
    /// a move unless it is forced.
    pub refused: Vec<String>,
    /// How many refused paths there are after those.
    pub refused_more: u64,
    /// Whether the snapshot carries a harness session; without one the
    /// conversation does not continue on the peer.
    pub session_captured: bool,
}

/// One ignored path of a snapshot and what a target does with it (ADR 0012).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CarryLine {
    /// The path, relative to the root.
    pub path: String,
    /// What the target does with it.
    pub verdict: Verdict,
    /// Why, in the node's words.
    pub why: String,
}

/// What a target does with one ignored path of a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// It writes the bytes.
    Carry,
    /// It leaves the bytes out, and setup steps or the next build make the path again.
    Rebuild,
    /// It can neither use the bytes nor make the path again: a move stops
    /// unless forced, and a forced one, or a restore that meets it without
    /// a move, writes the bytes, since leaving them out would lose them.
    Refuse,
    /// The bytes do not reach its workspace.
    Leave,
}

impl Verdict {
    /// The word a carry line starts with.
    #[must_use]
    pub fn word(self) -> &'static str {
        match self {
            Verdict::Carry => "carry",
            Verdict::Rebuild => "rebuild",
            Verdict::Refuse => "refuse",
            Verdict::Leave => "leave",
        }
    }
}

/// How many paths after the first ones got one verdict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictCount {
    /// The verdict.
    pub verdict: Verdict,
    /// How many paths got it.
    pub paths: u64,
}

/// Which decision a carry event reports: who decides, and what follows from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CarryFor {
    /// A move this node pushes, decided with the target's facts before `MoveStarted`.
    Move {
        /// The target.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// A pull this node stopped before it imported, decided with its own facts.
    Pull,
    /// A restore on this node, which writes a refused path anyway, since
    /// nothing here can make it again.
    Restore,
}

/// A group of paths or config keys a capture treated apart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureGroup {
    /// What the capture did with them.
    pub note: CaptureNote,
    /// The first of them.
    pub items: Vec<String>,
    /// How many more there are.
    pub more: u64,
}

/// What a capture did with a path or a config key it names in its report.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureNote {
    /// A workspace path a secret pattern matches, left behind.
    Secret,
    /// A workspace path `.fabricignore` names, left behind.
    Excluded,
    /// A harness state path a secret pattern matches, left behind.
    SecretHarness,
    /// A tracked path a secret pattern matches, which travels in the git bundle.
    TrackedSecret,
    /// A stashed path a secret pattern matches, which travels in the git bundle.
    StashedSecret,
    /// A path under a git `filter` attribute, which travels as git's check-in output.
    Filtered,
    /// A FIFO, socket or device in the workspace, left behind.
    Special,
    /// A FIFO, socket or device in the harness state, left behind.
    SpecialHarness,
    /// A directory this user cannot read, left behind with everything under it.
    Unreadable,
    /// A nested repository in a repository, left behind whole.
    NestedRepository,
    /// The `.git` of a nested repository in a plain directory, left behind.
    NestedGit,
    /// The `.git` of a nested repository in the harness state, left behind.
    NestedGitHarness,
    /// A git config key whose remote URL lost its user info.
    StrippedUserinfo,
    /// A git config key left behind.
    DroppedConfig,
    /// A note this client does not know; a newer node sent it.
    #[serde(other)]
    Unrecognized,
}

/// What a restore wrote, by class (gate finding F8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoredClasses {
    /// Whether the snapshot holds a git bundle; without one, `ignored`
    /// counts every file of the workspace.
    pub git: bool,
    /// Working-tree files the index holds.
    pub tracked: Written,
    /// Working-tree files the index does not hold.
    pub untracked: Written,
    /// Ignored files: precious files and the caches the target writes.
    pub ignored: Written,
    /// Harness state files.
    pub harness: Written,
}

/// Files and bytes written.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Written {
    /// Regular files and symlinks.
    pub files: u64,
    /// The bytes of the regular files among them.
    pub bytes: u64,
}

/// One fact a node measured.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fact {
    /// Its name.
    pub name: String,
    /// Its value, which may hold several lines.
    pub value: String,
}

/// One row of the preflight.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightRow {
    /// The fact or facts compared.
    pub fact: String,
    /// This node's value; absent when it lacks the fact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub here: Option<String>,
    /// The peer's value; absent when it lacks the fact.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peer: Option<String>,
    /// What the row means for a move.
    pub outcome: Outcome,
    /// Why, in one sentence; empty when the two agree.
    pub note: String,
}

/// What a preflight row means for a move.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// Both nodes agree, or the fact does not matter for this job.
    Equal,
    /// The move goes ahead and the dependent caches are rebuilt.
    Fallback,
    /// The move goes ahead; the user should know.
    Warn,
    /// The move stops unless the user passes `--force`.
    Refuse,
    /// The move stops even with `--force` (ADR 0008).
    RefuseAlways,
}

impl Outcome {
    /// Whether this row stops a move made with `force` or without it.
    #[must_use]
    pub fn blocks(self, force: bool) -> bool {
        match self {
            Outcome::Refuse => !force,
            Outcome::RefuseAlways => true,
            Outcome::Equal | Outcome::Fallback | Outcome::Warn => false,
        }
    }
}

/// A launch the node recorded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registered {
    /// The epoch `Resumed` was recorded at.
    pub epoch: Epoch,
    /// The harness that runs.
    #[serde(with = "HarnessDef")]
    pub harness: HarnessKind,
    /// Its pid.
    pub pid: NonZeroU32,
}

/// A session the node recorded for a running harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecorded {
    /// The harness.
    #[serde(with = "HarnessDef")]
    pub harness: HarnessKind,
    /// The session.
    pub session: SessionId,
}

/// A harness and one of its sessions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessSession {
    /// The harness.
    #[serde(with = "HarnessDef")]
    pub harness: HarnessKind,
    /// The session.
    pub session: SessionId,
}

/// What a steal costs, for the user to read before it happens (ADR 0003, The steal).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StealWarning {
    /// The owner of record being stolen from.
    #[serde(with = "text")]
    pub owner: NodeId,
    /// The snapshot the thief resumes from.
    #[serde(with = "text")]
    pub snapshot: SnapshotId,
    /// Whether the owner stopped its harness in that snapshot and has not resumed since.
    pub owner_stopped_at_snapshot: bool,
    /// When the owner wrote its last record this node holds, in Unix milliseconds.
    pub last_record_at: u64,
    /// How old that record is by this node's clock, in milliseconds.
    pub age_ms: u64,
}

/// One step of a command, reported as it happens.
///
/// Events never carry a command's result, so a client that does not know a
/// kind skips it; [`crate::Client`] does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// The node is still catching up with its peers after a restart; what a read answers may not show what they wrote.
    CatchingUp,
    /// The preflight compared this node with `peer`.
    Preflight {
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
        /// The rows.
        rows: Vec<PreflightRow>,
    },
    /// A workspace an earlier tenure left is not captured; a resume sets it aside.
    StaleWorkspaceKept {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The workspace root.
        root: PathBuf,
        /// The epoch its marker was written at.
        left_at: Epoch,
    },
    /// The job is already suspended in this snapshot and the tree has not changed.
    AlreadySuspended {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
    },
    /// The workspace changed after this snapshot, by hand or by a harness Fabric did not start; it is captured again.
    WorkspaceChanged {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
    },
    /// The node is stopping the harness.
    StoppingHarness {
        /// Its pid.
        pid: NonZeroU32,
    },
    /// A suspend that published this snapshot before a crash is being finished.
    FinishingSuspend {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
    },
    /// The harness session was captured.
    SessionCaptured {
        /// The harness.
        #[serde(with = "HarnessDef")]
        harness: HarnessKind,
        /// The session.
        session: SessionId,
        /// How many files its state holds.
        files: u64,
    },
    /// A snapshot was published.
    SnapshotPublished {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
        /// Files it holds.
        files: u64,
        /// Bytes it holds.
        bytes: u64,
        /// Objects the store did not hold before.
        new_objects: u64,
        /// Whether the snapshot holds a git bundle of the tracked and
        /// untracked work, so `files` counts only the ignored and harness
        /// files beside it.
        #[serde(
            default,
            deserialize_with = "null_as_default",
            skip_serializing_if = "std::ops::Not::not"
        )]
        git_bundle: bool,
    },
    /// A file matched a secret pattern and was left out of the snapshot.
    /// This node names such files in `capture_report`, beside the rest of
    /// what a capture treats apart; a reader still reads this kind.
    LeftBehind {
        /// Its path in the workspace.
        path: String,
    },
    /// No departure record waits for this session, so its rewritable files stay this node's (ADR 0015).
    NoDepartureRecord {
        /// The session.
        session: SessionId,
    },
    /// The job is suspended in `snapshot`, and this node keeps its lease.
    Suspended {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
        /// The epoch the node owns the job at.
        epoch: Epoch,
    },
    /// The ledger and the snapshot were copied to a peer.
    Replicated {
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
    },
    /// The ledger could not be copied to a peer.
    NotReplicated {
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
        /// Why.
        error: Refusal,
    },
    /// A move toward the target is open and is offered again.
    MoveReoffered {
        /// The move.
        #[serde(with = "text")]
        move_id: MoveId,
        /// The target.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// The target already owns the job: an earlier answer was lost.
    AlreadyMoved {
        /// The owner.
        #[serde(with = "text")]
        owner: NodeId,
        /// The epoch it owns the job at.
        epoch: Epoch,
    },
    /// The target holds the ledger and the snapshot.
    TargetHoldsCopy {
        /// The target.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// `MoveStarted` is durable; this copy does not run until the target decides.
    MoveStarted {
        /// The move.
        #[serde(with = "text")]
        move_id: MoveId,
        /// The target.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// The target gave no answer; the node asks for its decision.
    NoAnswer {
        /// The target.
        #[serde(with = "text")]
        target: NodeId,
        /// Why.
        error: Refusal,
    },
    /// The node stopped asking the target; the move stays open.
    MoveGaveUp {
        /// The last thing that went wrong, in the node's words.
        detail: String,
    },
    /// The target imported the job.
    Imported {
        /// The new owner.
        #[serde(with = "text")]
        owner: NodeId,
        /// Its epoch.
        epoch: Epoch,
    },
    /// The target declined the move; this node owns the job again.
    Declined {
        /// The target that declined.
        #[serde(with = "text")]
        target: NodeId,
        /// The epoch this node owns the job at.
        epoch: Epoch,
    },
    /// The target's decision left this node in another standing.
    DecisionLeft {
        /// The standing.
        standing: Standing,
    },
    /// The open move is still undecided.
    MoveUndecided {
        /// The move.
        #[serde(with = "text")]
        move_id: MoveId,
        /// The target.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// The open move's target did not answer.
    MoveUnanswered {
        /// The move.
        #[serde(with = "text")]
        move_id: MoveId,
        /// The target.
        #[serde(with = "text")]
        target: NodeId,
        /// Why.
        error: Refusal,
    },
    /// At start-up, the open move waits for a target that did not answer.
    MoveWaits {
        /// The target.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// The harness's epoch is over for this node, so the node stops it.
    Fenced {
        /// The epoch it was launched under.
        epoch: Epoch,
        /// Its pid.
        pid: NonZeroU32,
    },
    /// This node's clean copy left the root; it is kept and never run.
    CopyMovedAside {
        /// Where it went.
        to: PathBuf,
    },
    /// The node is pulling the job from its holder.
    Pulling {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The holder.
        #[serde(with = "text")]
        holder: NodeId,
    },
    /// The holder started a move toward this node.
    HolderStartedMove {
        /// The holder.
        #[serde(with = "text")]
        holder: NodeId,
        /// The move.
        #[serde(with = "text")]
        move_id: MoveId,
    },
    /// This node imported the move and owns the job.
    ImportedHere {
        /// The move.
        #[serde(with = "text")]
        move_id: MoveId,
        /// The epoch this node owns the job at.
        epoch: Epoch,
    },
    /// The holder has not seen the import yet; it will ask for the decision.
    HolderNotTold {
        /// The holder.
        #[serde(with = "text")]
        holder: NodeId,
        /// Why.
        error: Refusal,
    },
    /// The clean workspace at the root is gone, so the latest snapshot is restored.
    WorkspaceGone {
        /// The root.
        root: PathBuf,
    },
    /// The workspace of this tenure is already at its root.
    WorkspaceInPlace {
        /// The root.
        root: PathBuf,
    },
    /// Where the snapshot restores on this node, and why.
    RootChosen {
        /// The root.
        root: PathBuf,
        /// The root the snapshot recorded, when it is not this job's root
        /// under this node's home and the job lands in the state directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recorded: Option<PathBuf>,
    },
    /// A cache's bytes are written here: its key matches this node's.
    /// This node says what a restore does with each ignored path in
    /// `carry_decided`; a reader still reads this kind.
    CacheCarried {
        /// The cache's path in the workspace.
        path: String,
    },
    /// A cache is rebuilt here instead of carried. This node says what a
    /// restore does with each ignored path in `carry_decided`; a reader
    /// still reads this kind.
    CacheRebuilt {
        /// The cache's path in the workspace.
        path: String,
        /// Why, in the node's words.
        why: String,
    },
    /// A snapshot was restored.
    Restored {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
        /// Files written.
        files: u64,
        /// Bytes written.
        bytes: u64,
        /// The same, by class.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        classes: Option<RestoredClasses>,
    },
    /// A workspace an earlier tenure left was moved aside before a restore.
    OrphanSetAside {
        /// The root it was at.
        root: PathBuf,
        /// The epoch its marker was written at.
        left_at: Epoch,
        /// The epoch of this node's tenure.
        epoch: Epoch,
        /// Where it went; kept, never run.
        to: PathBuf,
    },
    /// The harness session was restored.
    SessionRestored {
        /// The harness.
        #[serde(with = "HarnessDef")]
        harness: HarnessKind,
        /// The session.
        session: SessionId,
    },
    /// What the steal costs.
    StealWarning {
        /// The warning.
        warning: StealWarning,
    },
    /// The steal is recorded; this node owns the job.
    Stole {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The epoch this node owns it at.
        epoch: Epoch,
    },
    /// The owner the job was stolen from has not seen the steal yet.
    OwnerNotTold {
        /// The owner.
        #[serde(with = "text")]
        owner: NodeId,
        /// Why.
        error: Refusal,
    },
    /// The launch continues this session. The CLI says so once the harness
    /// has started, with the settings the launch carried.
    ContinuingSession {
        /// The harness.
        #[serde(with = "HarnessDef")]
        harness: HarnessKind,
        /// The session.
        session: SessionId,
    },
    /// The launch starts a new session.
    NewSession {
        /// The harness.
        #[serde(with = "HarnessDef")]
        harness: HarnessKind,
        /// The session of another harness that stays in the snapshot (ADR 0006, cross-harness resume).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous: Option<HarnessSession>,
    },
    /// The node did not catch up with a peer.
    NotCaughtUp {
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
        /// Why.
        error: Refusal,
    },
    /// A peer did not answer in time, so a move or a steal there is not known here.
    PeerSilent {
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
        /// How long the node waited, in seconds.
        waited_s: u64,
    },
    /// Settling the job failed; it was left as it was.
    LeftAsItWas {
        /// Why.
        error: Refusal,
    },
    /// The job is frozen on this node: a peer's ledger forked from this one.
    Frozen {
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
        /// The highest epoch in the peer's ledger.
        epoch: Epoch,
    },
    /// A harness session a launch recorded left no state on this node and
    /// no snapshot holds it, so it never started; the capture goes on
    /// without it.
    SessionNeverStarted {
        /// The harness.
        #[serde(with = "HarnessDef")]
        harness: HarnessKind,
        /// The session.
        session: SessionId,
        /// The session the snapshot keeps instead, which it held before;
        /// absent when it carries no harness state and the next run starts
        /// a new session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        kept: Option<HarnessSession>,
    },
    /// What a capture treated apart: paths it left behind and paths or
    /// config keys that travel otherwise than as their own bytes, the first
    /// of each group named and the rest counted.
    CaptureReport {
        /// One group per note, in the order a suspend prints them.
        groups: Vec<CaptureGroup>,
    },
    /// What a target does with each ignored path of a snapshot (ADR 0012).
    CarryDecided {
        /// Who decides, and what follows from it.
        context: CarryFor,
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
        /// The first paths, each with what the target does with it.
        paths: Vec<CarryLine>,
        /// The paths after those, counted by verdict.
        more: Vec<VerdictCount>,
    },
    /// The snapshot a move takes carries no harness session, so the
    /// conversation does not continue on the target (gate finding F9).
    NoSessionCaptured {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
    },
    /// `--force` carries paths the target can neither use nor make again
    /// as they are, and the target writes them.
    CarriedByForce {
        /// The first of them.
        paths: Vec<String>,
        /// How many more there are.
        more: u64,
    },
    /// The job's owner did not say the newest harness version known to
    /// have written the job's session, so the preflight judges the target
    /// against the source alone.
    KnownWriterUnknown {
        /// The owner.
        #[serde(with = "text")]
        owner: NodeId,
        /// Why.
        error: Refusal,
    },
    /// The job's owner named as the session's known writer a text that is
    /// not a version, which the preflight leaves out.
    KnownWriterUnreadable {
        /// The owner.
        #[serde(with = "text")]
        owner: NodeId,
        /// What it named.
        text: String,
        /// Why it is not a version.
        error: String,
    },
    /// The holder has not seen that this node aborted the move it started
    /// toward it; it will ask for the decision.
    AbortNotTold {
        /// The holder.
        #[serde(with = "text")]
        holder: NodeId,
        /// Why.
        error: Refusal,
    },
    /// A paired peer this node cannot ask: it has no address here and no
    /// session is open with it, so a move or a steal there is not known here.
    PeerNotAsked {
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
    },
    /// The workspace at the root of this tenure is gone, so the latest
    /// snapshot is restored, and work since it that no suspend captured is lost.
    LiveWorkspaceGone {
        /// The root.
        root: PathBuf,
    },
    /// A restore left these submodules as empty directories: a snapshot
    /// carries a submodule's commit, not its files, so the source a
    /// harness finds there is missing until the user fetches it.
    SubmodulesLeftEmpty {
        /// The first of them.
        paths: Vec<String>,
        /// How many more there are.
        more: u64,
    },
    /// A restore wrote these links, whose target is absolute or climbs
    /// above the root of the tree they were restored into, the workspace or
    /// the harness state, so a harness that follows one reads or writes
    /// outside that tree.
    EscapingLinksRestored {
        /// The first of them.
        paths: Vec<String>,
        /// How many more there are.
        more: u64,
    },
    /// The node has durably recorded the harness `harness_started`
    /// reports, so it may run; the node goes on with the rest of the
    /// registration, and the answer still says whether it was accepted. A
    /// client that launched the harness held and does not wire it to a
    /// terminal may release it now instead of after the answer. A client
    /// that skips this event releases it after the answer, as before.
    HarnessRecorded {
        /// Its pid.
        pid: NonZeroU32,
    },
    /// The workspace a launch of the plan this node is about to answer
    /// runs in is in place at `root`, and the launch continues `session`
    /// of `harness`. A client that checks the harness before it launches
    /// it, as the CLI's resume guard asks it `--version` in the workspace,
    /// may start that check now, beside the rest of the node's work and
    /// its own setup; the plan in the answer still decides what launches.
    /// Sent during `job_run` and `job_resume` (added 2026-10-28). A client
    /// that skips it checks after the answer, as before.
    SessionToContinue {
        /// The harness.
        #[serde(with = "HarnessDef")]
        harness: HarnessKind,
        /// The session.
        session: SessionId,
        /// The workspace root the launch runs in.
        root: PathBuf,
    },
    /// A kind of event this client does not know; a newer node sent it.
    #[serde(other)]
    Unrecognized,
}

/// The class of a refusal, which decides the CLI's exit code (ADR 0016, Exit codes).
///
/// A closed set: a new class changes what scripts read, so it bumps [`API_VERSION`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalKind {
    /// Another node owns the job, this node does not know it, or the plan's epoch is over.
    NotOwner,
    /// A move this node started waits for its target, or the job is frozen after a fork.
    Frozen,
    /// A peer could not be reached, or gave no answer in time.
    Unreachable,
    /// Refused without `--force`: the preflight, or a steal's dry run.
    NeedsForce,
    /// The job's state stops the command.
    JobState,
    /// Anything else.
    Failed,
}

/// Which unfinished step stops a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// A suspend; `job suspend` finishes it.
    Suspend,
    /// A restore; `job resume` finishes it.
    Restore,
}

/// The fact behind a refusal, with its data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case")]
pub enum Reason {
    /// This node does not know the job.
    UnknownJob {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// Another node owns the job.
    NotOwner {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The owner.
        #[serde(with = "text")]
        owner: NodeId,
        /// The current epoch.
        epoch: Epoch,
    },
    /// This node handed the job to another node; its copy never runs again.
    Departed {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The owner.
        #[serde(with = "text")]
        owner: NodeId,
        /// The current epoch.
        epoch: Epoch,
    },
    /// The epoch presented is older than the one this node knows.
    StaleEpoch {
        /// The epoch presented.
        yours: Epoch,
        /// The epoch this node knows.
        current: Epoch,
    },
    /// The epoch presented is newer than the one this node knows.
    EpochAhead {
        /// The epoch presented.
        yours: Epoch,
        /// The epoch this node knows.
        current: Epoch,
    },
    /// A fencing token named another job.
    WrongJob {
        /// The job the token named.
        #[serde(with = "text")]
        token: JobId,
        /// The job it was checked against.
        #[serde(with = "text")]
        job: JobId,
    },
    /// A move this node started is open; nothing runs until the target decides.
    Departing {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The open move.
        #[serde(with = "text")]
        move_id: MoveId,
        /// The node that decides it.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// A peer's ledger at an epoch at least as high forked from this node's.
    Forked {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The peer to continue on.
        #[serde(with = "text")]
        peer: NodeId,
        /// The highest epoch in the peer's ledger.
        epoch: Epoch,
    },
    /// A peer's ledger forked from this node's at a lower epoch; the peer stops.
    ForkBehind {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
        /// The highest epoch in the peer's ledger.
        epoch: Epoch,
    },
    /// A peer could not be reached, or gave no answer in time.
    Unreachable {
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
    },
    /// A connected peer did not say in time whether it has the job, so the
    /// launch stopped (added 2026-12-29).
    PeerSilent {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
        /// How long the node waited, in seconds.
        waited_s: u64,
    },
    /// A peer is not paired with an address.
    UnknownPeer {
        /// The peer.
        #[serde(with = "text")]
        node: NodeId,
    },
    /// The preflight found rows that stop the move.
    Preflight {
        /// The facts of those rows.
        facts: Vec<String>,
    },
    /// Paths of the snapshot a move takes that the target can neither use
    /// nor make again; `--force` carries them as they are.
    CarryRefused {
        /// The first of them.
        paths: Vec<String>,
        /// How many more there are.
        more: u64,
    },
    /// A steal asked without `--force`.
    StealNeedsForce {
        /// What the steal would cost.
        warning: StealWarning,
    },
    /// A harness for the job already runs on this node.
    HarnessRunning {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// Its pid.
        pid: NonZeroU32,
    },
    /// The launched harness does not lead its own process group, or its start time cannot be read.
    HarnessGone {
        /// The pid the client named.
        pid: NonZeroU32,
    },
    /// A session was named for a harness the node no longer records.
    HarnessNotRecorded {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The pid the client named.
        pid: NonZeroU32,
        /// The session it named.
        session: SessionId,
    },
    /// The job ran on this node while a move copied it.
    RanDuringMove {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The target of the move.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// The workspace changed after the snapshot a move copied.
    ChangedDuringMove {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The root.
        root: PathBuf,
        /// The target of the move.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// The workspace at the root was left by an earlier tenure.
    StaleWorkspace {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The root.
        root: PathBuf,
        /// The epoch its marker was written at.
        left_at: Epoch,
    },
    /// The job has no workspace on this node.
    NoWorkspace {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// A suspend or a restore did not finish.
    Unfinished {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// Which step.
        step: Step,
    },
    /// The job has no snapshot yet.
    NoSnapshot {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// The restore root holds files the node has no marker for.
    WorkspaceOccupied {
        /// The root.
        root: PathBuf,
    },
    /// A process holds the workspace's tree lock, so nothing was captured:
    /// a run or a resume running setup steps or launching, or a process a
    /// setup step left running.
    SetupRunning {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The workspace root.
        root: PathBuf,
        /// The lock file its holder has open.
        lock: PathBuf,
    },
    /// The job was resumed under another harness while a move's preflight
    /// checked the target for the one it ran before, so nothing moved.
    HarnessChangedDuringMove {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The harness the preflight checked.
        #[serde(with = "boxed_harness")]
        checked: Box<HarnessKind>,
        /// The harness the job runs under now.
        #[serde(with = "boxed_harness")]
        now: Box<HarnessKind>,
        /// The target of the move.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// The holder resumed the job under another harness after a pull's
    /// preflight checked this node for the one it ran before, so the move
    /// was aborted and the holder keeps the job.
    HarnessChangedDuringPull {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The node that holds the job.
        #[serde(with = "text")]
        holder: NodeId,
        /// The harness the preflight checked.
        #[serde(with = "boxed_harness")]
        checked: Box<HarnessKind>,
        /// The harness the job runs under now.
        #[serde(with = "boxed_harness")]
        now: Box<HarnessKind>,
    },
    /// The workspace root is a link or a file, put there in place of the
    /// directory Fabric wrote, so nothing runs or is captured there.
    RootNotADirectory {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The root.
        root: PathBuf,
    },
    /// The job's ledger moved past the head a launch plan was made at, so
    /// the plan is stale and nothing was launched.
    PlanOvertaken {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// The job recorded a session after a launch plan was made, so the
    /// launch would continue an older one.
    SessionMoved {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// A `host:port` the user typed does not parse.
    BadAddress {
        /// What the user typed.
        text: String,
    },
    /// A join code did not pair the two nodes: the node that made it has no
    /// such invite open any more, or the text is not a code for this node.
    InviteRefused,
    /// This node has no address another machine could join at.
    NoInviteAddress,
    /// The system's `ssh` did not open a connection to a machine.
    SshFailed {
        /// The machine, as the user named it.
        destination: String,
    },
    /// Jobs run on this node, which a stop would cut off.
    JobsRunning {
        /// How many.
        jobs: u64,
    },
    /// A peer answered with something the protocol does not allow here.
    Peer {
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
    },
    /// A snapshot could not be fetched whole from a peer.
    Fetch {
        /// The snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
    },
    /// A peer knows a newer epoch of the job than this node: the job moved
    /// on without this node, which catches up with `fabric job resume`.
    PeerAhead {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
        /// The epoch the peer knows.
        epoch: Epoch,
    },
    /// A peer is at an older epoch of the job and must catch up first.
    PeerBehind {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
        /// The epoch the peer is at.
        epoch: Epoch,
    },
    /// A peer's ledger of the job does not continue this node's: the chains forked.
    PeerForked {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The peer.
        #[serde(with = "text")]
        peer: NodeId,
        /// The hash of the peer's last record.
        #[serde(with = "text")]
        head: RecordHash,
    },
    /// The move a peer started does not link to this node's ledger, which
    /// lacks records it builds on; the pull is run again.
    MoveUnlinked {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The peer that started the move.
        #[serde(with = "text")]
        peer: NodeId,
        /// The hash of this node's last record.
        #[serde(with = "text")]
        head: RecordHash,
    },
    /// The move a peer started is at an epoch behind the one this node knows.
    MoveStale {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The peer that started the move.
        #[serde(with = "text")]
        peer: NodeId,
        /// The epoch this node knows.
        epoch: Epoch,
    },
    /// A move named the node that owns the job as its target.
    MoveToSelf {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// The node asked to steal a job it owns.
    StealByOwner {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// The node asked to steal a job it owns and started a move of, which
    /// is open: the target decides it, so the node asks the target again or
    /// another node steals.
    StealWhileDeparting {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The open move.
        #[serde(with = "text")]
        move_id: MoveId,
        /// The node that decides it.
        #[serde(with = "text")]
        target: NodeId,
    },
    /// The node asked to steal a job it is the target of an open move of;
    /// it imports or aborts the move instead.
    StealByTarget {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The open move.
        #[serde(with = "text")]
        move_id: MoveId,
    },
    /// The node asked to steal a job whose latest snapshot it does not
    /// hold whole; a steal never resumes from nothing.
    StealWithoutSnapshot {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
        /// The latest snapshot.
        #[serde(with = "text")]
        snapshot: SnapshotId,
    },
    /// The arguments of an ACP harness hold what looks like a secret, which
    /// would travel in the ledger and the manifests; it belongs in the
    /// environment.
    SecretInArguments {
        /// The agent program.
        program: String,
    },
    /// A job's root lies in a folder a sync service rewrites (ADR 0011).
    SyncedRoot {
        /// The root.
        root: PathBuf,
        /// The synced folder that holds it.
        folder: PathBuf,
    },
    /// The request did not parse, or names an op the node does not serve.
    BadRequest,
    /// A failure with no structure worth typing: a file, the store, a harness adapter.
    Internal,
    /// The managed authority refused the command before any effect and
    /// keeps the refusal under its key, so a retry with the key gets it
    /// again (ADR 0019).
    ManagedRefused {
        /// What the authority refused it for, in snake case, such as
        /// `revision_mismatch`, `attempt_still_live` or `job_closed`.
        refusal: String,
        /// The job, when the command named one.
        #[serde(
            default,
            skip_serializing_if = "Option::is_none",
            with = "text::option"
        )]
        job: Option<JobId>,
        /// The key the refusal is kept under.
        operation_key: OperationKey,
        /// Whether this answers a key seen before.
        replayed: bool,
    },
    /// The operation key was used for another command; nothing was written.
    OperationConflict {
        /// The key.
        operation_key: OperationKey,
    },
    /// The managed authority stopped on a journal it could not trust;
    /// standalone jobs are not affected.
    ManagedUnavailable,
    /// Another machine took over managing these jobs; this one only reads
    /// them (ADR 0037).
    ManagedElsewhere {
        /// The machine that manages them now.
        #[serde(with = "text")]
        node: NodeId,
    },
    /// The job is a standalone job, which a managed command does not act on.
    StandaloneJob {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// The job is a managed job, which a standalone command does not act on.
    ManagedJob {
        /// The job.
        #[serde(with = "text")]
        job: JobId,
    },
    /// A reason this client does not know; a newer node sent it.
    #[serde(other)]
    Unrecognized,
}

impl Reason {
    /// The class of refusal this reason belongs to; `None` for one this client does not know.
    #[must_use]
    pub fn kind(&self) -> Option<RefusalKind> {
        Some(match self {
            Reason::UnknownJob { .. }
            | Reason::NotOwner { .. }
            | Reason::Departed { .. }
            | Reason::StaleEpoch { .. }
            | Reason::EpochAhead { .. }
            | Reason::WrongJob { .. }
            | Reason::ManagedElsewhere { .. } => RefusalKind::NotOwner,
            Reason::Departing { .. } | Reason::Forked { .. } => RefusalKind::Frozen,
            Reason::Unreachable { .. }
            | Reason::PeerSilent { .. }
            | Reason::UnknownPeer { .. }
            | Reason::SshFailed { .. } => RefusalKind::Unreachable,
            Reason::Preflight { .. }
            | Reason::CarryRefused { .. }
            | Reason::JobsRunning { .. }
            | Reason::StealNeedsForce { .. } => RefusalKind::NeedsForce,
            Reason::HarnessRunning { .. }
            | Reason::HarnessGone { .. }
            | Reason::HarnessNotRecorded { .. }
            | Reason::RanDuringMove { .. }
            | Reason::ChangedDuringMove { .. }
            | Reason::StaleWorkspace { .. }
            | Reason::NoWorkspace { .. }
            | Reason::Unfinished { .. }
            | Reason::NoSnapshot { .. }
            | Reason::WorkspaceOccupied { .. }
            | Reason::SetupRunning { .. }
            | Reason::HarnessChangedDuringMove { .. }
            | Reason::HarnessChangedDuringPull { .. }
            | Reason::RootNotADirectory { .. }
            | Reason::PlanOvertaken { .. }
            | Reason::SessionMoved { .. }
            | Reason::ManagedRefused { .. } => RefusalKind::JobState,
            Reason::ForkBehind { .. }
            | Reason::BadAddress { .. }
            | Reason::InviteRefused
            | Reason::NoInviteAddress
            | Reason::Peer { .. }
            | Reason::Fetch { .. }
            | Reason::PeerAhead { .. }
            | Reason::PeerBehind { .. }
            | Reason::PeerForked { .. }
            | Reason::MoveUnlinked { .. }
            | Reason::MoveStale { .. }
            | Reason::MoveToSelf { .. }
            | Reason::StealByOwner { .. }
            | Reason::StealWhileDeparting { .. }
            | Reason::StealByTarget { .. }
            | Reason::StealWithoutSnapshot { .. }
            | Reason::SecretInArguments { .. }
            | Reason::SyncedRoot { .. }
            | Reason::BadRequest
            | Reason::Internal
            | Reason::OperationConflict { .. }
            | Reason::ManagedUnavailable
            | Reason::StandaloneJob { .. }
            | Reason::ManagedJob { .. } => RefusalKind::Failed,
            Reason::Unrecognized => return None,
        })
    }
}

/// Why a node refused or failed a command.
///
/// The kind is the reason's own; only a reason this client does not know
/// keeps the kind the node sent with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RefusalWire", into = "RefusalWire")]
pub struct Refusal {
    kind: RefusalKind,
    reason: Reason,
    message: String,
}

impl Refusal {
    /// A refusal for `reason`, with the node's sentence. Its kind is the
    /// reason's; [`Reason::Unrecognized`], which only a reader makes, is
    /// [`RefusalKind::Failed`].
    #[must_use]
    pub fn new(reason: Reason, message: impl Into<String>) -> Self {
        Self {
            kind: reason.kind().unwrap_or(RefusalKind::Failed),
            reason,
            message: message.into(),
        }
    }

    /// The class of refusal.
    #[must_use]
    pub fn kind(&self) -> RefusalKind {
        self.kind
    }

    /// The fact behind it.
    #[must_use]
    pub fn reason(&self) -> &Reason {
        &self.reason
    }

    /// The node's sentence, with the command that resolves it.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// A refusal as it crosses the socket, before the kind is checked against the reason.
#[derive(Serialize, Deserialize)]
struct RefusalWire {
    kind: RefusalKind,
    reason: Reason,
    message: String,
}

impl TryFrom<RefusalWire> for Refusal {
    type Error = String;

    fn try_from(wire: RefusalWire) -> Result<Self, Self::Error> {
        match wire.reason.kind() {
            Some(kind) if kind != wire.kind => Err(format!(
                "a refusal of kind {:?} cannot have the reason {:?}",
                wire.kind, wire.reason
            )),
            _ => Ok(Self {
                kind: wire.kind,
                reason: wire.reason,
                message: wire.message,
            }),
        }
    }
}

impl From<Refusal> for RefusalWire {
    fn from(refusal: Refusal) -> Self {
        Self {
            kind: refusal.kind,
            reason: refusal.reason,
            message: refusal.message,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::ffi::OsStringExt;

    use super::*;

    fn vars(pairs: &[(&str, OsString)]) -> impl Fn(&str) -> Option<OsString> {
        let pairs: Vec<(String, OsString)> = pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), value.clone()))
            .collect();
        move |name| {
            pairs
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
        }
    }

    /// Review finding on PR #13: `PATH` entries and roots the shell
    /// resolves, such as `/opt/homebrew//bin`, were left out because they
    /// are not in the core's one text form, so the node stopped finding
    /// tools the shell found. Each absolute one is kept as written; only
    /// one that is not absolute is left out. The TypeScript SDK's test
    /// reads the same variables to the same environment.
    #[test]
    fn the_client_env_keeps_every_absolute_entry_and_root_as_written() {
        let env = ClientEnv::from_vars(vars(&[
            (
                "PATH",
                "/usr/local/bin/:.:bin::/opt/x/.git:/opt/homebrew//bin:/usr/bin/../bin:/cafe\u{301}/bin://"
                    .into(),
            ),
            ("CARGO_HOME", "/Users/me//.cargo/".into()),
            ("RUSTUP_HOME", ".rustup".into()),
            ("PNPM_HOME", "".into()),
        ]))
        .unwrap();
        assert_eq!(
            serde_json::to_value(&env).unwrap(),
            serde_json::json!({
                "path": [
                    "/usr/local/bin/",
                    "/opt/x/.git",
                    "/opt/homebrew//bin",
                    "/usr/bin/../bin",
                    "/cafe\u{301}/bin",
                    "//"
                ],
                "roots": { "cargo_home": "/Users/me//.cargo/" }
            })
        );
    }

    /// An absolute entry or root that is not UTF-8 cannot cross the
    /// socket; it fails the request instead of vanishing from it.
    #[test]
    fn an_absolute_entry_that_is_not_utf8_fails_instead_of_vanishing() {
        let path = OsString::from_vec(b"/usr/bin:/opt/\xff/bin".to_vec());
        assert_eq!(
            ClientEnv::from_vars(vars(&[("PATH", path)])),
            Err(EnvError {
                var: "PATH",
                value: OsString::from_vec(b"/opt/\xff/bin".to_vec()),
            })
        );
        let root = OsString::from_vec(b"/opt/\xff".to_vec());
        assert!(matches!(
            ClientEnv::from_vars(vars(&[("CARGO_HOME", root)])),
            Err(EnvError {
                var: "CARGO_HOME",
                ..
            })
        ));
        // A relative one is left out, as every relative entry is.
        let path = OsString::from_vec(b"/usr/bin:\xff/bin".to_vec());
        let env = ClientEnv::from_vars(vars(&[("PATH", path)])).unwrap();
        assert_eq!(env.path_var(), "/usr/bin");
    }
}
