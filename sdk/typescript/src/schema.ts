// Every message of the client API (ADR 0018) as a zod schema, mirroring
// crates/fabric-client/src/api.rs field for field. protocol/fixtures pins
// both, and test/contract.test.ts reads the same files as the Rust test.
//
// Wire rules kept here: ids parse exactly as the Rust parsers do, so a
// value either side accepts the other accepts too; unknown object fields
// are dropped (zod's default); an optional field is absent when it has no
// value and `null` reads as absent; an event, a ledger event or a refusal
// reason of a kind this client does not know reads as `unrecognized`,
// while a known kind with a bad field is an error.

import { isIPv4, isIPv6 } from "node:net";
import { z } from "zod";

import { EnvError } from "./errors.ts";

/**
 * The version of the client API this SDK speaks; a node answers only the same number. 2 since PR 5
 * (2026-11-08): the closed set of harness kinds grew by `opencode`, `pi`, `gemini_cli` and `cursor_agent`.
 */
export const API_VERSION = 2;

/** Every op of this api version, in the order of `Op::ALL` in the Rust crate. */
export const OPS = [
  "node_id",
  "node_add",
  "node_list",
  "node_ping",
  "job_new",
  "job_list",
  "job_status",
  "job_log",
  "job_run",
  "job_resume",
  "job_suspend",
  "job_move",
  "job_steal",
  "job_decide",
  "doctor",
  "harness_started",
  "harness_session",
  "harness_exited",
  "launch_check",
  "managed_create",
  "managed_cancel",
  "managed_status",
  "managed_list",
  "job_repair",
  "job_export",
  "managed_note",
  "managed_checkpoint",
  "managed_continue",
  "managed_inspect",
  "managed_wait",
  "managed_drain",
  "managed_placement_plan",
  "managed_submit",
  "managed_submit_group",
  "managed_consumer_plan",
  "managed_consumer_admit",
  "managed_review_preview",
  "managed_review_diff",
  "managed_review_batch_diff",
  "managed_review_approve",
  "managed_import",
  "facade_mint",
  "facade_revoke",
  "facade_call",
  "managed_register",
  "job_export_psf",
  "gc",
  "inspect",
  "audit_export",
  "managed_supersede",
  "managed_recover",
  "node_invite",
  "node_join",
  "node_remove",
  "node_stop",
  "node_close",
  "node_tunnel",
  "backup",
  "takeover",
] as const;

/** The name of a request, which is also the kind of its reply. */
export type Op = (typeof OPS)[number];

// Numbers. Every integer on the wire is below 2^53, so a JS number holds it
// exactly; anything larger is refused rather than rounded.

const U32_MAX = 0xffff_ffff;
const count = z.number().int().min(0).max(Number.MAX_SAFE_INTEGER);
const signedCount = z.number().int().min(Number.MIN_SAFE_INTEGER).max(Number.MAX_SAFE_INTEGER);

/** A lease epoch; zero does not exist. */
export const Epoch = z.number().int().min(1).max(Number.MAX_SAFE_INTEGER).brand<"Epoch">();
export type Epoch = z.infer<typeof Epoch>;

/** A process id, as Rust's `NonZeroU32`. */
export const Pid = z.number().int().min(1).max(U32_MAX).brand<"Pid">();
export type Pid = z.infer<typeof Pid>;

// Text. The node's JSON reader refuses a lone UTF-16 surrogate, such as
// half an emoji cut off by `.slice()`, which a JavaScript string may hold
// but a Rust string may not. Every string in a message is checked, so a
// request holding one never leaves the client, as Rust refuses it too.

const LONE_SURROGATE = /\p{Cs}/u;

/** Whether `text` is Unicode text, with no UTF-16 surrogate apart from its pair. */
export function isUnicodeText(text: string): boolean {
  return !LONE_SURROGATE.test(text);
}

const UnicodeText = z.string().refine(isUnicodeText, "holds a lone UTF-16 surrogate, which is not Unicode text");

// Ids, each in its one text form.

// 26 uppercase Crockford base32 characters; the first carries 3 bits, so 0 to 7.
const ULID = /^[0-7][0-9A-HJKMNP-TV-Z]{25}$/;
// 32 bytes in 52 lowercase base32 characters; the last character's 4 spare bits are zero.
const NODE_ID = /^fab1[a-z2-7]{51}[aq]$/;
const HEX_32 = /^[0-9a-f]{64}$/;
const SESSION_ID = /^(?![-.])[A-Za-z0-9._:-]{1,128}$/;
// No control character, C0, DEL or C1 (`\p{Cc}`, which holds NUL), as Rust's `char::is_control`.
const PROGRAM_NAME = /^(?!-)[^/\p{Cc}]+$/u;

export const JobId = z.string().regex(ULID, "not a ULID in its text form").brand<"JobId">();
export type JobId = z.infer<typeof JobId>;

export const MoveId = z.string().regex(ULID, "not a ULID in its text form").brand<"MoveId">();
export type MoveId = z.infer<typeof MoveId>;

export const EventId = z.string().regex(ULID, "not a ULID in its text form").brand<"EventId">();
export type EventId = z.infer<typeof EventId>;

export const NodeId = z.string().regex(NODE_ID, "not a node id in its text form").brand<"NodeId">();
export type NodeId = z.infer<typeof NodeId>;

export const SnapshotId = z.string().regex(HEX_32, "not 64 lowercase hex digits").brand<"SnapshotId">();
export type SnapshotId = z.infer<typeof SnapshotId>;

export const EnvSpecId = z.string().regex(HEX_32, "not 64 lowercase hex digits").brand<"EnvSpecId">();
export type EnvSpecId = z.infer<typeof EnvSpecId>;

/** The hash of one ledger record, which the next record links to. */
export const RecordHash = z.string().regex(HEX_32, "not 64 lowercase hex digits").brand<"RecordHash">();
export type RecordHash = z.infer<typeof RecordHash>;

/** A task of a managed job (ADR 0019). */
export const TaskId = z.string().regex(ULID, "not a ULID in its text form").brand<"TaskId">();
export type TaskId = z.infer<typeof TaskId>;

/** An attempt of a managed job's task. */
export const AttemptId = z.string().regex(ULID, "not a ULID in its text form").brand<"AttemptId">();
export type AttemptId = z.infer<typeof AttemptId>;

/** One accepted managed command. */
export const OperationId = z.string().regex(ULID, "not a ULID in its text form").brand<"OperationId">();
export type OperationId = z.infer<typeof OperationId>;

const OPERATION_KEY = /^[A-Za-z0-9._:-]{1,128}$/;

/** The caller's name for one managed command, the key a node deduplicates on: a retry sends it again. */
export const OperationKey = z.string().regex(OPERATION_KEY, "not an operation key").brand<"OperationKey">();
export type OperationKey = z.infer<typeof OperationKey>;

const COUNTER = /^[1-9][0-9]{0,19}$/;

/**
 * A revision or generation of a managed job: a canonical decimal string of
 * at least 1 that fits a u64, so a reader never rounds it as a number.
 */
export const Counter = z
  .string()
  .refine((text) => COUNTER.test(text) && BigInt(text) <= 18_446_744_073_709_551_615n, "not a decimal counter")
  .brand<"Counter">();
export type Counter = z.infer<typeof Counter>;

/** A session id a harness minted: safe in a file name and on a command line. */
export const SessionId = z.string().regex(SESSION_ID, "not a session id").brand<"SessionId">();
export type SessionId = z.infer<typeof SessionId>;

/** The most bytes a harness version may have, as `MAX_LEN` in Rust's `HarnessVersion`. */
const VERSION_MAX_LEN = 64;
const U64_MAX = 18_446_744_073_709_551_615n;
// `MAJOR.MINOR.PATCH`, a pre-release after `-` and build metadata after `+`,
// each a list of dot-separated identifiers of ASCII letters, digits and `-`.
const VERSION = /^([0-9]+)\.([0-9]+)\.([0-9]+)(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?$/;

/** Whether `text` parses as Rust's `HarnessVersion::parse` reads it, each number within a u64. */
function isHarnessVersion(text: string): boolean {
  const match = VERSION.exec(text);
  return (
    match !== null &&
    text.length <= VERSION_MAX_LEN &&
    match.slice(1, 4).every((number) => BigInt(number ?? "") <= U64_MAX)
  );
}

/** A harness version, such as `0.155.1` or `0.163.0-alpha.10.2`, in the form a session records it. */
export const HarnessVersion = z
  .string()
  .refine(isHarnessVersion, "not MAJOR.MINOR.PATCH with an optional pre-release")
  .brand<"HarnessVersion">();
export type HarnessVersion = z.infer<typeof HarnessVersion>;

/** A program to look up on `PATH`: never a path, never an option, never a control character. */
export const ProgramName = UnicodeText.regex(PROGRAM_NAME, "not a bare program name").brand<"ProgramName">();
export type ProgramName = z.infer<typeof ProgramName>;

/** A path on the node. Only UTF-8 paths cross the socket, so a path is Unicode text. */
const Path = UnicodeText;

/** `ip:port` or `[ipv6]:port`, as Rust's `SocketAddr` reads it. */
const SocketAddr = z.string().refine(isSocketAddr, "not an ip:port socket address");

function isSocketAddr(text: string): boolean {
  // Rust reads a port with any number of leading zeros, so only the u16 bound limits its digits.
  const match = /^(?:\[([^\]]+)\]|([0-9.]+)):([0-9]+)$/.exec(text);
  if (match === null || Number(match[3]) > 0xffff) {
    return false;
  }
  const [, v6, v4] = match;
  if (v4 !== undefined) {
    return isIPv4(v4);
  }
  if (v6 === undefined) {
    return false;
  }
  // Rust accepts a numeric scope id after `%`, as in `[fe80::1%2]:7777`,
  // that fits a u32, leading zeros and all.
  const [address = "", scope, ...rest] = v6.split("%");
  return (
    rest.length === 0 &&
    isIPv6(address) &&
    (scope === undefined || (/^[0-9]+$/.test(scope) && Number(scope) <= U32_MAX))
  );
}

/** `schema` reading `null` as absent, as serde reads every optional field and every field with a default in api.rs. */
function nullAsAbsent<T extends z.ZodType>(schema: T) {
  return z.preprocess((value) => (value === null ? undefined : value), schema);
}

/** A field that may be absent; `null` reads as absent, as serde reads it. */
function optional<T extends z.ZodType>(schema: T) {
  return nullAsAbsent(schema.optional());
}

/**
 * What a build or test task runs (the launch path): the command and its
 * arguments, the directory under the attempt's root, and the variables of
 * the node's environment it may see. The node checks it again before
 * anything is recorded.
 */
export const Program = z.object({
  argv: z.array(UnicodeText).min(1),
  cwd: optional(UnicodeText),
  env_allowlist: optional(z.array(z.string().regex(/^[A-Za-z_][A-Za-z0-9_]*$/, "not an environment variable name"))),
});
export type Program = z.infer<typeof Program>;

function isRecord(value: unknown): value is Readonly<Record<string, unknown>> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

type Tagged<K extends string> = {
  readonly shape: { readonly [P in K]: { readonly values: ReadonlySet<unknown> } };
};

/** The tag values of a discriminated union's options, read from the schemas themselves. */
export function tagsOf<K extends string>(tag: K, options: readonly Tagged<K>[]): readonly string[] {
  return options.flatMap((option) =>
    [...option.shape[tag].values].filter((value): value is string => typeof value === "string"),
  );
}

/**
 * Rewrites an object whose `tag` is a string this client does not know to
 * `{ [tag]: "unrecognized" }`, as serde's `#[serde(other)]` does. A known
 * tag passes through untouched, so its fields are still checked.
 */
function unknownTagAsUnrecognized(tag: string, known: readonly string[]) {
  const knownTags = new Set(known);
  return (value: unknown): unknown => {
    if (!isRecord(value) || !Object.hasOwn(value, tag)) {
      return value;
    }
    const name = value[tag];
    return typeof name === "string" && !knownTags.has(name) ? { [tag]: "unrecognized" } : value;
  };
}

// Enums written as bare strings.

export const Decision = z.enum(["approve", "reject"]);
export type Decision = z.infer<typeof Decision>;

export const Wire = z.enum(["quic", "tcp_tls"]);
export type Wire = z.infer<typeof Wire>;

export const Standing = z.enum(["owner", "departing", "departed", "replica", "frozen", "unreadable"]);
export type Standing = z.infer<typeof Standing>;

export const Outcome = z.enum(["equal", "fallback", "warn", "refuse", "refuse_always"]);
export type Outcome = z.infer<typeof Outcome>;

export const Step = z.enum(["suspend", "restore"]);
export type Step = z.infer<typeof Step>;

/** The class of a refusal, which decides the CLI's exit code; a closed set. */
export const RefusalKind = z.enum(["not_owner", "frozen", "unreachable", "needs_force", "job_state", "failed"]);
export type RefusalKind = z.infer<typeof RefusalKind>;

/** What a target does with one ignored path of a snapshot (ADR 0012); a closed set. */
export const Verdict = z.enum(["carry", "rebuild", "refuse", "leave"]);
export type Verdict = z.infer<typeof Verdict>;

/**
 * What a capture did with a path or a config key its report names; a note
 * this client does not know reads as `unrecognized`, as serde's
 * `#[serde(other)]` reads it.
 */
export const CAPTURE_NOTES = [
  "secret",
  "excluded",
  "secret_harness",
  "tracked_secret",
  "stashed_secret",
  "filtered",
  "special",
  "special_harness",
  "unreadable",
  "nested_repository",
  "nested_git",
  "nested_git_harness",
  "stripped_userinfo",
  "dropped_config",
] as const;
export const CaptureNote = z.preprocess(
  (value) =>
    typeof value === "string" && !(CAPTURE_NOTES as readonly string[]).includes(value) ? "unrecognized" : value,
  z.enum([...CAPTURE_NOTES, "unrecognized"]),
);
export type CaptureNote = z.infer<typeof CaptureNote>;

// Records shared by several messages.

/** Which agent drives a job. An unknown kind is an error: a node cannot launch it. */
/**
 * What a client launches. A field this client does not know is refused,
 * not skipped, as in a run plan: a client that dropped one would launch
 * something else and report the harness without it, which the node
 * records as the job's (ADR 0018, Compatibility, rule 2).
 */
export const Harness = z.discriminatedUnion("kind", [
  z.strictObject({ kind: z.literal("claude_code") }),
  z.strictObject({ kind: z.literal("codex") }),
  z.strictObject({ kind: z.literal("acp"), program: ProgramName, args: z.array(UnicodeText) }),
  z.strictObject({ kind: z.literal("opencode") }),
  z.strictObject({ kind: z.literal("pi") }),
  z.strictObject({ kind: z.literal("gemini_cli") }),
  z.strictObject({ kind: z.literal("cursor_agent") }),
]);
export type Harness = z.infer<typeof Harness>;

/** Whether `text` can be one process argument, which never holds a NUL. */
function isArgument(text: string): boolean {
  return !text.includes("\u0000");
}

/**
 * A harness a request names. The node records it and a client later
 * launches it with these arguments, so one that holds a NUL is refused,
 * as the node refuses it. A reply is not checked: it carries what a node
 * already recorded, which a client must still be able to read.
 */
const RequestHarness = Harness.refine(
  (harness) => harness.kind !== "acp" || harness.args.every(isArgument),
  "an ACP argument holds a NUL, which no process argument can",
);

/** `job_new`'s goal, which a client passes to Claude Code or Codex as an argument. */
const Goal = UnicodeText.refine(isArgument, "the goal holds a NUL, which no process argument can");

export const HarnessSession = z.object({ harness: Harness, session: SessionId });
export type HarnessSession = z.infer<typeof HarnessSession>;

export const PreflightRow = z.object({
  fact: UnicodeText,
  here: optional(UnicodeText),
  peer: optional(UnicodeText),
  outcome: Outcome,
  note: UnicodeText,
});
export type PreflightRow = z.infer<typeof PreflightRow>;

/** One ignored path of a snapshot and what a target does with it. */
export const CarryLine = z.object({ path: UnicodeText, verdict: Verdict, why: UnicodeText });
export type CarryLine = z.infer<typeof CarryLine>;

/** How many paths after the first ones got one verdict. */
export const VerdictCount = z.object({ verdict: Verdict, paths: count });
export type VerdictCount = z.infer<typeof VerdictCount>;

/** Which decision a carry event reports: who decides, and what follows from it; a closed set. */
export const CarryFor = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("move"), target: NodeId }),
  z.object({ kind: z.literal("pull") }),
  z.object({ kind: z.literal("restore") }),
]);
export type CarryFor = z.infer<typeof CarryFor>;

/** A group of paths or config keys a capture treated apart: the first named, the rest counted. */
export const CaptureGroup = z.object({ note: CaptureNote, items: z.array(UnicodeText), more: count });
export type CaptureGroup = z.infer<typeof CaptureGroup>;

/** Files and bytes written. */
export const Written = z.object({ files: count, bytes: count });
export type Written = z.infer<typeof Written>;

/** What a restore wrote by class; without a git bundle, `ignored` counts every file of the workspace. */
export const RestoredClasses = z.object({
  git: z.boolean(),
  tracked: Written,
  untracked: Written,
  ignored: Written,
  harness: Written,
});
export type RestoredClasses = z.infer<typeof RestoredClasses>;

export const StealWarning = z.object({
  owner: NodeId,
  snapshot: SnapshotId,
  owner_stopped_at_snapshot: z.boolean(),
  last_record_at: count,
  age_ms: count,
});
export type StealWarning = z.infer<typeof StealWarning>;

// Refusals.

const reasonOptions = [
  z.object({ code: z.literal("unknown_job"), job: JobId }),
  z.object({ code: z.literal("not_owner"), job: JobId, owner: NodeId, epoch: Epoch }),
  z.object({ code: z.literal("departed"), job: JobId, owner: NodeId, epoch: Epoch }),
  z.object({ code: z.literal("stale_epoch"), yours: Epoch, current: Epoch }),
  z.object({ code: z.literal("epoch_ahead"), yours: Epoch, current: Epoch }),
  z.object({ code: z.literal("wrong_job"), token: JobId, job: JobId }),
  z.object({ code: z.literal("departing"), job: JobId, move_id: MoveId, target: NodeId }),
  z.object({ code: z.literal("forked"), job: JobId, peer: NodeId, epoch: Epoch }),
  z.object({ code: z.literal("fork_behind"), job: JobId, peer: NodeId, epoch: Epoch }),
  z.object({ code: z.literal("unreachable"), peer: NodeId }),
  z.object({ code: z.literal("peer_silent"), job: JobId, peer: NodeId, waited_s: count }),
  z.object({ code: z.literal("unknown_peer"), node: NodeId }),
  z.object({ code: z.literal("preflight"), facts: z.array(UnicodeText) }),
  z.object({ code: z.literal("steal_needs_force"), warning: StealWarning }),
  z.object({ code: z.literal("harness_running"), job: JobId, pid: Pid }),
  z.object({ code: z.literal("harness_gone"), pid: Pid }),
  z.object({ code: z.literal("harness_not_recorded"), job: JobId, pid: Pid, session: SessionId }),
  z.object({ code: z.literal("ran_during_move"), job: JobId, target: NodeId }),
  z.object({ code: z.literal("changed_during_move"), job: JobId, root: Path, target: NodeId }),
  z.object({ code: z.literal("stale_workspace"), job: JobId, root: Path, left_at: Epoch }),
  z.object({ code: z.literal("no_workspace"), job: JobId }),
  z.object({ code: z.literal("unfinished"), job: JobId, step: Step }),
  z.object({ code: z.literal("no_snapshot"), job: JobId }),
  z.object({ code: z.literal("workspace_occupied"), root: Path }),
  z.object({ code: z.literal("bad_address"), text: UnicodeText }),
  z.object({ code: z.literal("invite_refused") }),
  z.object({ code: z.literal("no_invite_address") }),
  z.object({ code: z.literal("ssh_failed"), destination: UnicodeText }),
  z.object({ code: z.literal("jobs_running"), jobs: count }),
  z.object({ code: z.literal("peer"), peer: NodeId }),
  z.object({ code: z.literal("fetch"), snapshot: SnapshotId, peer: NodeId }),
  z.object({ code: z.literal("peer_ahead"), job: JobId, peer: NodeId, epoch: Epoch }),
  z.object({ code: z.literal("peer_behind"), job: JobId, peer: NodeId, epoch: Epoch }),
  z.object({ code: z.literal("peer_forked"), job: JobId, peer: NodeId, head: RecordHash }),
  z.object({ code: z.literal("move_unlinked"), job: JobId, peer: NodeId, head: RecordHash }),
  z.object({ code: z.literal("move_stale"), job: JobId, peer: NodeId, epoch: Epoch }),
  z.object({ code: z.literal("move_to_self"), job: JobId }),
  z.object({ code: z.literal("steal_by_owner"), job: JobId }),
  z.object({ code: z.literal("steal_while_departing"), job: JobId, move_id: MoveId, target: NodeId }),
  z.object({ code: z.literal("steal_by_target"), job: JobId, move_id: MoveId }),
  z.object({ code: z.literal("steal_without_snapshot"), job: JobId, snapshot: SnapshotId }),
  z.object({ code: z.literal("secret_in_arguments"), program: UnicodeText }),
  z.object({ code: z.literal("synced_root"), root: Path, folder: Path }),
  z.object({ code: z.literal("bad_request") }),
  z.object({ code: z.literal("internal") }),
  z.object({ code: z.literal("carry_refused"), paths: z.array(UnicodeText), more: count }),
  z.object({ code: z.literal("setup_running"), job: JobId, root: Path, lock: Path }),
  z.object({
    code: z.literal("harness_changed_during_move"),
    job: JobId,
    checked: Harness,
    now: Harness,
    target: NodeId,
  }),
  z.object({
    code: z.literal("harness_changed_during_pull"),
    job: JobId,
    holder: NodeId,
    checked: Harness,
    now: Harness,
  }),
  z.object({ code: z.literal("root_not_a_directory"), job: JobId, root: Path }),
  z.object({ code: z.literal("plan_overtaken"), job: JobId }),
  z.object({ code: z.literal("session_moved"), job: JobId }),
  z.object({
    code: z.literal("managed_refused"),
    refusal: UnicodeText,
    job: optional(JobId),
    operation_key: OperationKey,
    replayed: z.boolean(),
  }),
  z.object({ code: z.literal("operation_conflict"), operation_key: OperationKey }),
  z.object({ code: z.literal("managed_unavailable") }),
  z.object({ code: z.literal("managed_elsewhere"), node: NodeId }),
  z.object({ code: z.literal("standalone_job"), job: JobId }),
  z.object({ code: z.literal("managed_job"), job: JobId }),
] as const;

/** Every refusal reason this client knows, read from the schema. */
export const REASON_CODES = tagsOf("code", reasonOptions);

/** The fact behind a refusal; a code this client does not know reads as `unrecognized`. */
export const Reason = z.preprocess(
  unknownTagAsUnrecognized("code", REASON_CODES),
  z.discriminatedUnion("code", [...reasonOptions, z.object({ code: z.literal("unrecognized") })]),
);
export type Reason = z.infer<typeof Reason>;
export type KnownReason = Exclude<Reason, { code: "unrecognized" }>;

/** The class each known reason belongs to, as `Reason::kind()` in api.rs. */
export const REASON_KIND: Readonly<Record<KnownReason["code"], RefusalKind>> = {
  unknown_job: "not_owner",
  not_owner: "not_owner",
  departed: "not_owner",
  stale_epoch: "not_owner",
  epoch_ahead: "not_owner",
  wrong_job: "not_owner",
  departing: "frozen",
  forked: "frozen",
  unreachable: "unreachable",
  peer_silent: "unreachable",
  unknown_peer: "unreachable",
  ssh_failed: "unreachable",
  preflight: "needs_force",
  carry_refused: "needs_force",
  steal_needs_force: "needs_force",
  jobs_running: "needs_force",
  harness_running: "job_state",
  harness_gone: "job_state",
  harness_not_recorded: "job_state",
  ran_during_move: "job_state",
  changed_during_move: "job_state",
  stale_workspace: "job_state",
  no_workspace: "job_state",
  unfinished: "job_state",
  no_snapshot: "job_state",
  workspace_occupied: "job_state",
  setup_running: "job_state",
  harness_changed_during_move: "job_state",
  harness_changed_during_pull: "job_state",
  root_not_a_directory: "job_state",
  plan_overtaken: "job_state",
  session_moved: "job_state",
  managed_refused: "job_state",
  fork_behind: "failed",
  bad_address: "failed",
  invite_refused: "failed",
  no_invite_address: "failed",
  peer: "failed",
  fetch: "failed",
  peer_ahead: "failed",
  peer_behind: "failed",
  peer_forked: "failed",
  move_unlinked: "failed",
  move_stale: "failed",
  move_to_self: "failed",
  steal_by_owner: "failed",
  steal_while_departing: "failed",
  steal_by_target: "failed",
  steal_without_snapshot: "failed",
  secret_in_arguments: "failed",
  synced_root: "failed",
  bad_request: "failed",
  internal: "failed",
  operation_conflict: "failed",
  managed_unavailable: "failed",
  managed_elsewhere: "not_owner",
  standalone_job: "failed",
  managed_job: "failed",
};

/**
 * Why a node refused or failed a command. A known reason must agree with
 * the kind; an unrecognized one keeps the kind the node sent, so the exit
 * code and the sentence still work.
 */
export const Refusal = z
  .object({ kind: RefusalKind, reason: Reason, message: UnicodeText })
  .refine(({ kind, reason }) => reason.code === "unrecognized" || REASON_KIND[reason.code] === kind, {
    message: "the refusal's kind does not agree with its reason",
    path: ["kind"],
  });
export type Refusal = z.infer<typeof Refusal>;

// Progress events.

const eventOptions = [
  z.object({ kind: z.literal("catching_up") }),
  z.object({ kind: z.literal("preflight"), peer: NodeId, rows: z.array(PreflightRow) }),
  z.object({ kind: z.literal("stale_workspace_kept"), job: JobId, root: Path, left_at: Epoch }),
  z.object({ kind: z.literal("already_suspended"), snapshot: SnapshotId }),
  z.object({ kind: z.literal("workspace_changed"), snapshot: SnapshotId }),
  z.object({ kind: z.literal("stopping_harness"), pid: Pid }),
  z.object({ kind: z.literal("finishing_suspend"), snapshot: SnapshotId }),
  z.object({ kind: z.literal("session_captured"), harness: Harness, session: SessionId, files: count }),
  z.object({
    kind: z.literal("snapshot_published"),
    snapshot: SnapshotId,
    files: count,
    bytes: count,
    new_objects: count,
    /** Whether the snapshot holds a git bundle, so `files` counts only the ignored and harness files; absent is false. */
    git_bundle: optional(z.boolean()),
  }),
  z.object({ kind: z.literal("left_behind"), path: UnicodeText }),
  z.object({ kind: z.literal("no_departure_record"), session: SessionId }),
  z.object({ kind: z.literal("suspended"), snapshot: SnapshotId, epoch: Epoch }),
  z.object({ kind: z.literal("replicated"), peer: NodeId }),
  z.object({ kind: z.literal("not_replicated"), peer: NodeId, error: Refusal }),
  z.object({ kind: z.literal("move_reoffered"), move_id: MoveId, target: NodeId }),
  z.object({ kind: z.literal("already_moved"), owner: NodeId, epoch: Epoch }),
  z.object({ kind: z.literal("target_holds_copy"), target: NodeId }),
  z.object({ kind: z.literal("move_started"), move_id: MoveId, target: NodeId }),
  z.object({ kind: z.literal("no_answer"), target: NodeId, error: Refusal }),
  z.object({ kind: z.literal("move_gave_up"), detail: UnicodeText }),
  z.object({ kind: z.literal("imported"), owner: NodeId, epoch: Epoch }),
  z.object({ kind: z.literal("declined"), target: NodeId, epoch: Epoch }),
  z.object({ kind: z.literal("decision_left"), standing: Standing }),
  z.object({ kind: z.literal("move_undecided"), move_id: MoveId, target: NodeId }),
  z.object({ kind: z.literal("move_unanswered"), move_id: MoveId, target: NodeId, error: Refusal }),
  z.object({ kind: z.literal("move_waits"), target: NodeId }),
  z.object({ kind: z.literal("fenced"), epoch: Epoch, pid: Pid }),
  z.object({ kind: z.literal("copy_moved_aside"), to: Path }),
  z.object({ kind: z.literal("pulling"), job: JobId, holder: NodeId }),
  z.object({ kind: z.literal("holder_started_move"), holder: NodeId, move_id: MoveId }),
  z.object({ kind: z.literal("imported_here"), move_id: MoveId, epoch: Epoch }),
  z.object({ kind: z.literal("holder_not_told"), holder: NodeId, error: Refusal }),
  z.object({ kind: z.literal("workspace_gone"), root: Path }),
  z.object({ kind: z.literal("workspace_in_place"), root: Path }),
  z.object({ kind: z.literal("root_chosen"), root: Path, recorded: optional(Path) }),
  z.object({ kind: z.literal("cache_carried"), path: UnicodeText }),
  z.object({ kind: z.literal("cache_rebuilt"), path: UnicodeText, why: UnicodeText }),
  z.object({
    kind: z.literal("restored"),
    snapshot: SnapshotId,
    files: count,
    bytes: count,
    classes: optional(RestoredClasses),
  }),
  z.object({ kind: z.literal("orphan_set_aside"), root: Path, left_at: Epoch, epoch: Epoch, to: Path }),
  z.object({ kind: z.literal("session_restored"), harness: Harness, session: SessionId }),
  z.object({ kind: z.literal("steal_warning"), warning: StealWarning }),
  z.object({ kind: z.literal("stole"), job: JobId, epoch: Epoch }),
  z.object({ kind: z.literal("owner_not_told"), owner: NodeId, error: Refusal }),
  z.object({ kind: z.literal("continuing_session"), harness: Harness, session: SessionId }),
  z.object({ kind: z.literal("new_session"), harness: Harness, previous: optional(HarnessSession) }),
  z.object({ kind: z.literal("not_caught_up"), peer: NodeId, error: Refusal }),
  z.object({ kind: z.literal("peer_silent"), peer: NodeId, waited_s: count }),
  z.object({ kind: z.literal("left_as_it_was"), error: Refusal }),
  z.object({ kind: z.literal("frozen"), peer: NodeId, epoch: Epoch }),
  z.object({
    kind: z.literal("session_never_started"),
    harness: Harness,
    session: SessionId,
    kept: optional(HarnessSession),
  }),
  z.object({ kind: z.literal("capture_report"), groups: z.array(CaptureGroup) }),
  z.object({
    kind: z.literal("carry_decided"),
    context: CarryFor,
    snapshot: SnapshotId,
    paths: z.array(CarryLine),
    more: z.array(VerdictCount),
  }),
  z.object({ kind: z.literal("no_session_captured"), snapshot: SnapshotId }),
  z.object({ kind: z.literal("carried_by_force"), paths: z.array(UnicodeText), more: count }),
  z.object({ kind: z.literal("known_writer_unknown"), owner: NodeId, error: Refusal }),
  z.object({ kind: z.literal("known_writer_unreadable"), owner: NodeId, text: UnicodeText, error: UnicodeText }),
  z.object({ kind: z.literal("abort_not_told"), holder: NodeId, error: Refusal }),
  z.object({ kind: z.literal("peer_not_asked"), peer: NodeId }),
  z.object({ kind: z.literal("live_workspace_gone"), root: Path }),
  z.object({ kind: z.literal("submodules_left_empty"), paths: z.array(UnicodeText), more: count }),
  z.object({ kind: z.literal("escaping_links_restored"), paths: z.array(UnicodeText), more: count }),
  /** The node recorded the launched harness durably; the answer still decides the registration. */
  z.object({ kind: z.literal("harness_recorded"), pid: Pid }),
  /**
   * The launch the plan about to be answered describes continues this
   * session in the workspace at `root`, which is in place; a client may
   * start what it checks before that launch now.
   */
  z.object({ kind: z.literal("session_to_continue"), harness: Harness, session: SessionId, root: Path }),
] as const;

/** Every event kind this client knows, read from the schema. */
export const EVENT_KINDS = tagsOf("kind", eventOptions);

/**
 * One step of a command, reported as it happens. Events never carry a
 * command's result, so a kind this client does not know reads as
 * `unrecognized` and the client skips it.
 */
export const Event = z.preprocess(
  unknownTagAsUnrecognized("kind", EVENT_KINDS),
  z.discriminatedUnion("kind", [...eventOptions, z.object({ kind: z.literal("unrecognized") })]),
);
export type Event = z.infer<typeof Event>;
export type KnownEvent = Exclude<Event, { kind: "unrecognized" }>;

// What a job's status and ledger say.

export const View = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("owner") }),
  z.object({ kind: z.literal("departing"), move_id: MoveId, target: NodeId }),
  z.object({ kind: z.literal("departed"), owner: NodeId, epoch: Epoch }),
  z.object({ kind: z.literal("replica"), owner: NodeId, epoch: Epoch }),
  z.object({ kind: z.literal("frozen"), peer: NodeId, epoch: Epoch }),
  /** The node's fork record could not be read; `error` is why, in its words. */
  z.object({ kind: z.literal("unreadable"), error: UnicodeText }),
]);
export type View = z.infer<typeof View>;

export const Marker = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("live") }),
  z.object({ kind: z.literal("suspending") }),
  z.object({ kind: z.literal("clean"), snapshot: SnapshotId }),
  z.object({ kind: z.literal("restoring"), snapshot: SnapshotId }),
]);
export type Marker = z.infer<typeof Marker>;

export const WorkspaceState = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("current"), marker: Marker }),
  z.object({ kind: z.literal("stale"), left_at: Epoch }),
  z.object({ kind: z.literal("awaiting_decision"), target: NodeId }),
  z.object({ kind: z.literal("clean_copy") }),
  z.object({ kind: z.literal("orphan") }),
]);
export type WorkspaceState = z.infer<typeof WorkspaceState>;

export const Workspace = z.object({ root: Path, state: WorkspaceState });
export type Workspace = z.infer<typeof Workspace>;

/** Whether a snapshot carries a harness session (gate finding F9); a closed set. */
export const SnapshotSession = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("captured") }),
  z.object({ kind: z.literal("not_captured") }),
  /** The node could not read the snapshot's manifest; `error` is why, in its words. */
  z.object({ kind: z.literal("unreadable"), error: UnicodeText }),
]);
export type SnapshotSession = z.infer<typeof SnapshotSession>;

export const SnapshotState = z.object({ id: SnapshotId, suspended: z.boolean(), session: optional(SnapshotSession) });
export type SnapshotState = z.infer<typeof SnapshotState>;

export const Process = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("not_running") }),
  z.object({ kind: z.literal("running"), pid: Pid, epoch: Epoch }),
  z.object({ kind: z.literal("group_remains"), pid: Pid }),
  /** A process leads the harness's group and its start time could not be read, so whether it is the harness is not known. */
  z.object({ kind: z.literal("unconfirmed"), pid: Pid }),
  /** The node's record of the harness could not be read; `error` is why, in its words. */
  z.object({ kind: z.literal("unreadable"), error: UnicodeText }),
]);
export type Process = z.infer<typeof Process>;

const ledgerEventOptions = [
  z.object({ kind: z.literal("created"), created_by: NodeId, harness: Harness, goal: UnicodeText }),
  z.object({ kind: z.literal("move_started"), move_id: MoveId, target: NodeId }),
  z.object({ kind: z.literal("move_imported"), move_id: MoveId, from: NodeId }),
  z.object({ kind: z.literal("move_aborted"), move_id: MoveId }),
  z.object({ kind: z.literal("stolen"), by: NodeId, from: NodeId, reason: UnicodeText }),
  z.object({ kind: z.literal("snapshot_published"), snapshot: SnapshotId, parent: optional(SnapshotId) }),
  z.object({ kind: z.literal("suspended"), snapshot: SnapshotId }),
  z.object({ kind: z.literal("resumed"), node: NodeId, snapshot: optional(SnapshotId), harness: Harness }),
  z.object({ kind: z.literal("env_spec_changed"), env_spec: EnvSpecId }),
  z.object({ kind: z.literal("decision_recorded"), text: UnicodeText }),
  z.object({ kind: z.literal("note"), text: UnicodeText }),
] as const;

/** Every ledger record kind this client knows, read from the schema. */
export const LEDGER_EVENT_KINDS = tagsOf("kind", ledgerEventOptions);

/** What a ledger record says happened; a kind a later ledger format wrote reads as `unrecognized`. */
export const LedgerEvent = z.preprocess(
  unknownTagAsUnrecognized("kind", LEDGER_EVENT_KINDS),
  z.discriminatedUnion("kind", [...ledgerEventOptions, z.object({ kind: z.literal("unrecognized") })]),
);
export type LedgerEvent = z.infer<typeof LedgerEvent>;

export const LogRecord = z.object({ id: EventId, epoch: Epoch, at: count, event: LedgerEvent });
export type LogRecord = z.infer<typeof LogRecord>;

export const Peer = z.object({
  node: NodeId,
  addrs: z.array(UnicodeText),
  connected: z.boolean(),
  /** What people call it: a label, never an identity. */
  name: optional(UnicodeText),
  joined_ms: optional(count),
  version: optional(UnicodeText),
  /** Whether that version and this node's cannot work together. */
  incompatible: optional(z.boolean()),
  /** The SSH connection it is reached through; `down` says why it is not up. */
  tunnel: optional(z.object({ destination: UnicodeText, down: optional(UnicodeText) })),
});
export type Peer = z.infer<typeof Peer>;

export const JobSummary = z.object({ job: JobId, standing: Standing, epoch: Epoch, goal: UnicodeText });
export type JobSummary = z.infer<typeof JobSummary>;

export const ClosedJob = z.object({ job: JobId, error: UnicodeText });
export type ClosedJob = z.infer<typeof ClosedJob>;

export const Fact = z.object({ name: UnicodeText, value: UnicodeText });
export type Fact = z.infer<typeof Fact>;

/**
 * What a peer would do with each ignored path of a job's latest snapshot,
 * as `doctor` reports it before a move; without a snapshot, a move
 * decides each path once it has suspended the job.
 */
export const CarryReport = z.object({
  snapshot: optional(SnapshotId),
  paths: z.array(CarryLine),
  more: z.array(VerdictCount),
  /** The first paths the peer can neither use nor make again, which stop a move unless it is forced. */
  refused: z.array(UnicodeText),
  refused_more: count,
  session_captured: z.boolean(),
});
export type CarryReport = z.infer<typeof CarryReport>;

export const DoctorReport = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("facts"), facts: z.array(Fact) }),
  z.object({
    kind: z.literal("compared"),
    peer: NodeId,
    rows: z.array(PreflightRow),
    carry: optional(CarryReport),
  }),
]);
export type DoctorReport = z.infer<typeof DoctorReport>;

// The client's environment (ADR 0018, The client's environment).

/**
 * An absolute path as the operating system resolves it: text that starts
 * with `/` and holds no NUL, as Rust's `SystemPath`. Unlike the core's one
 * text form, it keeps `//`, `.`, `..`, a trailing `/`, a `.git` component
 * and any Unicode form, because the kernel reads it: a tool root or a
 * `PATH` directory names the directory the client's shell names. A
 * relative path would name a directory of the node's choosing.
 */
export const SystemPath = UnicodeText
  .refine((text) => text.startsWith("/") && !text.includes("\u0000"), "not an absolute path")
  .brand<"SystemPath">();
export type SystemPath = z.infer<typeof SystemPath>;

/** One directory of a `PATH`: a `SystemPath` without a `:`, which would split it in two. */
export const PathDir = UnicodeText
  .refine(
    (text) => !text.includes(":") && SystemPath.safeParse(text).success,
    "not an absolute PATH directory without a `:`",
  )
  .brand<"PathDir">();
export type PathDir = z.infer<typeof PathDir>;

/** The tool roots a node takes from a client; a root that is absent is unset for the request. */
export const Roots = z.object({
  cargo_home: optional(SystemPath),
  rustup_home: optional(SystemPath),
  pnpm_home: optional(SystemPath),
  xdg_data_home: optional(SystemPath),
});
export type Roots = z.infer<typeof Roots>;

/**
 * The environment a request runs in: the node looks programs up on `path`
 * and runs each tool with `roots`, instead of its own. `roots` reads as
 * `{}` when absent or `null` and is always written.
 */
export const ClientEnv = z.object({
  path: z.array(PathDir),
  roots: nullAsAbsent(Roots.default(() => ({}))),
});
export type ClientEnv = z.infer<typeof ClientEnv>;

/** The environment variable each root stands for. */
const ROOT_VARS: Readonly<Record<keyof Roots, string>> = {
  cargo_home: "CARGO_HOME",
  rustup_home: "RUSTUP_HOME",
  pnpm_home: "PNPM_HOME",
  xdg_data_home: "XDG_DATA_HOME",
};

/** The capability a node lists for a root it applies, as Rust's `Roots::capabilities()`. */
function rootCapability(root: keyof Roots): string {
  return `env.roots.${root}`;
}

/**
 * The capability a node lists for each root it applies, in the order a
 * welcome lists them after the ops. A client sends an environment only to
 * a node that lists every root the client knows, so an older node never
 * measures with its own value in place of the client's.
 */
export const ROOT_CAPABILITIES: readonly string[] = Roots.keyof().options.map(rootCapability);

/**
 * The environment of this process, as Rust's `ClientEnv::from_vars`: its
 * `PATH` without the entries that are not absolute, such as `.`, an empty
 * one or a relative one, which would name a directory of the node's
 * choosing, and each root it sets to an absolute path. Every entry and
 * root it keeps is kept as written, so the node finds the tools the
 * client's shell finds.
 *
 * Throws `EnvError` for an absolute entry or root that holds U+FFFD. Node
 * and Bun hand a variable that is not UTF-8 to JavaScript with U+FFFD in
 * place of each byte they cannot decode, so `/opt/caf\xe9/bin` arrives as
 * `/opt/caf\ufffd/bin`, a directory that does not exist. Sending it would
 * have the node measure without the client's directory, which Rust
 * prevents by failing the command; JavaScript cannot tell such a value
 * from a path that holds U+FFFD itself, so it refuses both.
 */
export function clientEnvFromProcess(vars: Readonly<Record<string, string | undefined>> = process.env): ClientEnv {
  const path = (vars["PATH"] ?? "").split(":").flatMap((dir) => {
    const parsed = PathDir.safeParse(utf8Path("PATH", dir));
    return parsed.success ? [parsed.data] : [];
  });
  const roots: Roots = {};
  for (const field of Roots.keyof().options) {
    const variable = ROOT_VARS[field];
    const value = vars[variable];
    const parsed = value === undefined ? undefined : SystemPath.safeParse(utf8Path(variable, value));
    if (parsed?.success) {
      roots[field] = parsed.data;
    }
  }
  return { path, roots };
}

/** `value` of `variable`, refused when it is absolute and holds U+FFFD, as `clientEnvFromProcess` says. */
function utf8Path(variable: string, value: string): string {
  if (value.startsWith("/") && value.includes("\ufffd")) {
    throw new EnvError(variable, value);
  }
  return value;
}

// Requests and replies.

const env = optional(ClientEnv);

/** What a client asks a node; an unknown op is an error. */
// M5: sources, policies, notes, the inspection and the facade's scopes
// (docs/managed-jobs.md, "Placement and planned continuity"; ADR 0027).

/** Where a managed job's workspace comes from; `repository` and `directory` are paths on the node and never cross the facade. */
export const ManagedSource = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("repository"), path: SystemPath }),
  z.object({ kind: z.literal("snapshot"), snapshot: SnapshotId }),
  z.object({ kind: z.literal("git"), uri: UnicodeText, commit: UnicodeText }),
  z.object({ kind: z.literal("empty") }),
  z.object({ kind: z.literal("directory"), path: SystemPath }),
]);
export type ManagedSource = z.infer<typeof ManagedSource>;

/** How a continuation may carry a session (ADR 0024), from highest. */
export const FIDELITIES = ["native_session", "new_native_session_with_package", "workspace_only"] as const;
export const Fidelity = z.enum(FIDELITIES);
export type Fidelity = z.infer<typeof Fidelity>;

/** A secret a job's tasks need by name (ADR 0025): `name` is `[A-Z0-9_]{1,64}`, `attempt` is `any` or `current`. */
export const SecretRef = z.object({
  name: z.string().regex(/^[A-Z0-9_]{1,64}$/, "not a secret name"),
  attempt: UnicodeText,
  resource_kinds: z.array(UnicodeText),
});
export type SecretRef = z.infer<typeof SecretRef>;

/** Exact OS and architecture reported in runner adverts. */
export const RunnerPlatform = z.string().regex(/^[a-z0-9_]{1,64}\/[a-z0-9_]{1,64}$/);

/** A managed job's policy (M5): every field optional, each taking its default on the node; `pin` is written as `null` when none. */
export const ManagedPolicy = z.object({
  drain_budget_ms: optional(z.number().int().min(0).max(U32_MAX)),
  allowed_fidelity: optional(z.array(Fidelity)),
  secrets: optional(z.array(SecretRef)),
  export_allowlist: optional(z.array(UnicodeText)),
  disk_bytes: optional(count),
  platform: optional(RunnerPlatform),
  pin: NodeId.nullable().default(null),
  /** What the authority does when the job's node goes silent (ADR 0028); `block` when absent. */
  recovery: optional(z.enum(["block", "restart_from_acknowledged", "restart_from_source"])),
});
export type ManagedPolicy = z.infer<typeof ManagedPolicy>;

/** A note on a managed job's history (ADR 0024): an object with one key naming its kind. */
export const Note = z.union([
  z.object({ decision: z.object({ what: UnicodeText, reason: UnicodeText }) }),
  z.object({ question: z.object({ text: UnicodeText }) }),
  z.object({ answer: z.object({ question: Counter, text: UnicodeText }) }),
]);
export type Note = z.infer<typeof Note>;

/** One recorded note with the revision it was recorded at. */
export const NoteAt = z.intersection(z.object({ revision: Counter }), Note);
export type NoteAt = z.infer<typeof NoteAt>;

/** Anything JSON, kept as it came: a rank or exclusion reason this client does not know, or a facade message. */
export const FacadeJson: z.ZodType<unknown> = z.unknown();

/** One rank reason (ADR 0026): a name such as `bundle_chain`, or an object such as `{ load: 120 }`, kept as it came. */
export const Rank = z.union([UnicodeText, z.record(UnicodeText, FacadeJson)]);
export type Rank = z.infer<typeof Rank>;

/** One exclusion reason (ADR 0026): a name such as `no_answer`, or an object with the values compared, kept as it came. */
export const Exclusion = z.union([UnicodeText, z.record(UnicodeText, FacadeJson)]);
export type Exclusion = z.infer<typeof Exclusion>;

/** A node's verdict in a placement: an object with one key, `eligible` or `excluded`. */
export const PlacementVerdict = z.union([
  z.object({ eligible: z.object({ rank: z.array(Rank) }) }),
  z.object({ excluded: z.object({ reasons: z.array(Exclusion) }) }),
]);
export type PlacementVerdict = z.infer<typeof PlacementVerdict>;

/** One placement decision as the journal recorded it; `chosen` is `null` when the job was parked. */
export const Placement = z.object({
  seq: Counter,
  kind: UnicodeText,
  chosen: NodeId.nullable(),
  candidates: z.array(z.object({ node: NodeId, verdict: PlacementVerdict })),
});
export type Placement = z.infer<typeof Placement>;

/** One continuation as the journal recorded it (ADR 0024). */
export const Continuation = z.object({
  attempt: AttemptId,
  from: AttemptId,
  achieved: UnicodeText,
  package: optional(z.string().regex(HEX_32, "not 64 lowercase hex digits")),
});
export type Continuation = z.infer<typeof Continuation>;

/** One provider operation as the journal holds it (ADR 0021, ADR 0022). */
export const ProviderOperation = z.object({
  operation: OperationId,
  attempt: AttemptId,
  generation: Counter,
  profile: UnicodeText,
  action: UnicodeText,
  effect: UnicodeText,
  status: UnicodeText,
  locator: optional(UnicodeText),
  cleans: optional(OperationId),
  purpose: optional(UnicodeText),
  target: optional(UnicodeText),
  searched: optional(UnicodeText),
  abandon_reason: optional(UnicodeText),
});
export type ProviderOperation = z.infer<typeof ProviderOperation>;

/** One reason no replacement attempt may be granted (ADR 0022). */
export const Blocker = z.object({ kind: UnicodeText, operation: OperationId, status: UnicodeText });
export type Blocker = z.infer<typeof Blocker>;

/** A provider resource that may still exist (ADR 0022). */
export const Residual = z.object({
  creating: OperationId,
  status: UnicodeText,
  locator: optional(UnicodeText),
  searched: optional(UnicodeText),
});
export type Residual = z.infer<typeof Residual>;

/** The fields of an inspection (M5): the body of `managed_inspect` and of the facade's `inspection`. */
const inspection = {
  job: z.lazy(() => ManagedJob),
  parked: z.boolean(),
  placements: z.array(Placement),
  continuations: z.array(Continuation),
  notes: z.array(NoteAt),
  provider_operations: z.array(ProviderOperation),
  blockers: z.array(Blocker),
  residuals: z.array(Residual),
};

/** Everything the journal holds about one managed job. */
export const Inspection = z.object(inspection);

const hex32 = z.string().regex(HEX_32, "not 64 lowercase hex");

/** The rows `inspect` adds to an inspection (ADR 0031, docs/observability.md). */
const inspectReport = {
  ...inspection,
  schema: count,
  attempt: optional(AttemptId),
  attempts: z.array(
    z.object({
      attempt: AttemptId,
      task: TaskId,
      generation: count,
      status: UnicodeText,
      node: NodeId,
      granted_by: OperationId,
      initial_checkpoint: optional(hex32),
      last_checkpoint: optional(hex32),
      granted_ms: count,
      ended_ms: optional(count),
    }),
  ),
  generations: z.array(
    z.object({
      generation: count,
      attempt: AttemptId,
      granted_by: OperationId,
      granted_by_kind: UnicodeText,
      supersedes: optional(count),
    }),
  ),
  operations: z.array(
    z.object({
      operation: OperationId,
      operation_key: UnicodeText,
      kind: UnicodeText,
      status: UnicodeText,
      revision: optional(count),
      refusal: optional(UnicodeText),
      accepted_ms: count,
      updated_ms: count,
    }),
  ),
  /** Older operations the reply leaves out; `fabric audit export` holds them. */
  operations_omitted: optional(count),
  evidence: z.array(
    z.object({
      seq: count,
      kind: UnicodeText,
      attempt: optional(AttemptId),
      revision: count,
      ref: UnicodeText,
      digest: optional(hex32),
      at_ms: count,
    }),
  ),
  /** Older evidence rows the reply leaves out. */
  evidence_omitted: optional(count),
  last_report: optional(z.object({ seq: count, kind: UnicodeText, attempt: optional(AttemptId), at_ms: count })),
};

/** One audit row (ADR 0031): ids, codes, counters, times and SHA-256 digests only. */
export const AuditRecord = z.discriminatedUnion("type", [
  z.object({
    type: z.literal("operation"),
    at_ms: count,
    operation: OperationId,
    job: optional(JobId),
    kind: UnicodeText,
    decision: z.enum(["accept", "reject"]),
    status: UnicodeText,
    refusal: optional(UnicodeText),
    key_digest: hex32,
  }),
  z.object({
    type: z.literal("event"),
    at_ms: count,
    seq: count,
    job: JobId,
    revision: count,
    operation: optional(OperationId),
    kind: UnicodeText,
    digest: hex32,
    prev_digest: optional(hex32),
  }),
  z.object({
    type: z.literal("evidence"),
    at_ms: count,
    seq: count,
    job: JobId,
    attempt: optional(AttemptId),
    kind: UnicodeText,
    ref_digest: hex32,
    digest: optional(hex32),
  }),
  z.object({
    type: z.literal("provider_operation"),
    at_ms: count,
    operation: OperationId,
    job: JobId,
    task: TaskId,
    attempt: AttemptId,
    generation: count,
    profile: UnicodeText,
    action: UnicodeText,
    effect_class: UnicodeText,
    purpose: UnicodeText,
    status: UnicodeText,
    code: optional(UnicodeText),
    effect: optional(UnicodeText),
    locator_key: optional(hex32),
  }),
]);
export type AuditRecord = z.infer<typeof AuditRecord>;
export type Inspection = z.infer<typeof Inspection>;

/** Who acts under a facade token: 1 to 64 characters of `[A-Za-z0-9._-]`. */
export const Actor = z.string().regex(/^[A-Za-z0-9._-]{1,64}$/, "not an actor name");
export type Actor = z.infer<typeof Actor>;

/** The jobs a facade token may act on: `any`, or a list. */
export const JobScope = z.union([z.literal("any"), z.array(JobId)]);
export type JobScope = z.infer<typeof JobScope>;

/** The nodes a facade token may pin or place on: `any`, or a list. */
export const ResourceScope = z.union([z.literal("any"), z.array(NodeId)]);
export type ResourceScope = z.infer<typeof ResourceScope>;

/** An approval for one provider resource, given for one `gc` call (ADR 0030). */
export const GcApproval = z.object({ operation: OperationId, approval: UnicodeText });
export type GcApproval = z.infer<typeof GcApproval>;

/** The provider worker a `gc` call removes approved resources through. */
export const GcWorker = z.object({ program: SystemPath, profile: UnicodeText, config: optional(SystemPath) });
export type GcWorker = z.infer<typeof GcWorker>;

/**
 * Whose an item of a `gc` report is: the job, and the standalone tenure or the managed attempt
 * it belongs to, and the node a staging label names.
 */
export const GcLabel = z.object({
  job: JobId,
  epoch: optional(Epoch),
  node: optional(NodeId),
  task: optional(TaskId),
  attempt: optional(AttemptId),
  generation: optional(Counter),
});
export type GcLabel = z.infer<typeof GcLabel>;

/**
 * A member of the live set: `tenure`, `moving`, `busy`, `attempt` or `launch`. Kinds, states and
 * reasons stay text: the set grows with what Fabric makes.
 */
export const GcLive = z.object({ holds: UnicodeText, label: GcLabel });

/** Something crashed or ended work left: `state` is `found`, `removed`, `failed` or `approval_required`. */
export const GcResidual = z.object({
  kind: UnicodeText,
  path: optional(Path),
  pid: optional(Pid),
  operation: optional(OperationId),
  locator: optional(UnicodeText),
  label: GcLabel,
  state: UnicodeText,
  detail: optional(UnicodeText),
});

/** Something gc found and keeps, and why (`reason`). */
export const GcKept = z.object({
  kind: UnicodeText,
  path: optional(Path),
  operation: optional(OperationId),
  label: optional(GcLabel),
  reason: UnicodeText,
});

const ManagedConsumerPlan = z.strictObject({
  child_a: JobId,
  child_b: JobId,
  base: SnapshotId,
  goal: Goal,
  harness: RequestHarness,
  acceptance: optional(z.array(UnicodeText)),
  policy: optional(ManagedPolicy),
});

const ManagedConsumerSelection = z.strictObject({
  job: JobId,
  attempt: AttemptId,
  generation: Counter,
  result: SnapshotId,
});

const ReviewCandidateId = z.string().regex(HEX_32).brand<"ReviewCandidateId">();
const ReviewGitOid = z.string().regex(/^(?:[0-9a-f]{40}|[0-9a-f]{64})$/);
const ManagedReviewCandidate = z.object({
  id: ReviewCandidateId,
  target_commit: ReviewGitOid,
  staged_tree: ReviewGitOid,
});
const reviewSelection = {
  base: SnapshotId,
  target: SnapshotId,
  input: ManagedConsumerSelection,
};
const reviewProvenance = {
  ...reviewSelection,
  input: z.object(ManagedConsumerSelection.shape),
};

// Review diffs keep explicit nulls for missing sides, binary edits and fallback.
const ReviewVersion = z.object({
  kind: UnicodeText,
  mode: count.max(U32_MAX),
  blake3: UnicodeText.nullish(),
});
const ReviewChange = z.object({
  path: Path,
  before: ReviewVersion.nullish(),
  after: ReviewVersion.nullish(),
  edit: z.object({ line: count, removed: UnicodeText, added: UnicodeText }).nullish(),
});
// Folders the result names but does not hold; `total` counts also those past the listed ones.
const ReviewLeftOut = z.object({
  total: count,
  folders: z.array(z.object({ path: Path, reason: UnicodeText })),
});

/** How managed jobs change hands: the last manager answers and stops first, or it does not answer. */
export const TakeoverKind = z.enum(["planned", "lost"]);
export type TakeoverKind = z.infer<typeof TakeoverKind>;

const MissingFiles = optional(z.number().int().min(0).max(U32_MAX));

/** The backup of a node, as that node knows it. */
export const ChosenBackup = z.object({
  node: NodeId,
  name: optional(UnicodeText),
  heard_at_ms: optional(count),
  copied_at_ms: optional(count),
  files_missing: MissingFiles,
  own_unfinished: optional(count),
  cannot_reach: optional(z.array(NodeId)),
});
export type ChosenBackup = z.infer<typeof ChosenBackup>;

/** The copy a backup keeps of another node's list. */
export const KeptCopy = z.object({
  node: NodeId,
  name: optional(UnicodeText),
  copied_at_ms: optional(count),
  files_missing: MissingFiles,
  own_unfinished: optional(count),
});
export type KeptCopy = z.infer<typeof KeptCopy>;

export const Request = z.discriminatedUnion("op", [
  z.object({ op: z.literal("node_id") }),
  z.object({ op: z.literal("node_add"), node: NodeId, addr: optional(UnicodeText) }),
  z.object({ op: z.literal("node_list") }),
  z.object({ op: z.literal("node_ping"), node: NodeId }),
  z.object({ op: z.literal("job_new"), repo: SystemPath, goal: Goal, harness: RequestHarness }),
  z.object({ op: z.literal("job_list") }),
  z.object({ op: z.literal("job_status"), job: JobId }),
  z.object({ op: z.literal("job_log"), job: JobId }),
  /** `ignore_silent_peer` is sent only to a node that lists `<op>.ignore_silent_peer`; absent is false. */
  z.object({ op: z.literal("job_run"), job: JobId, env, ignore_silent_peer: optional(z.boolean()) }),
  z.object({
    op: z.literal("job_resume"),
    job: JobId,
    on: optional(NodeId),
    harness: optional(RequestHarness),
    force: z.boolean(),
    env,
    ignore_silent_peer: optional(z.boolean()),
  }),
  z.object({ op: z.literal("job_suspend"), job: JobId, env }),
  z.object({ op: z.literal("job_move"), job: JobId, to: NodeId, force: z.boolean(), env }),
  z.object({ op: z.literal("job_steal"), job: JobId, reason: UnicodeText, force: z.boolean() }),
  z.object({ op: z.literal("job_decide"), job: JobId, decision: Decision, note: UnicodeText }),
  z.object({ op: z.literal("doctor"), peer: optional(NodeId), job: optional(JobId), env }),
  z.object({
    op: z.literal("harness_started"),
    job: JobId,
    epoch: Epoch,
    pid: Pid,
    harness: RequestHarness,
    session: optional(SessionId),
    /** The session the plan continued; sent only to a node that lists `harness_started.planned`. */
    planned: optional(SessionId),
    /** The version the launch asked of the harness; sent only to a node that lists `harness_started.version`. */
    version: optional(HarnessVersion),
  }),
  z.object({
    op: z.literal("harness_session"),
    job: JobId,
    epoch: Epoch,
    pid: Pid,
    harness: RequestHarness,
    session: SessionId,
  }),
  z.object({ op: z.literal("harness_exited"), job: JobId, pid: Pid }),
  z.object({
    op: z.literal("launch_check"),
    job: JobId,
    epoch: Epoch,
    head: RecordHash,
    harness: RequestHarness,
    session: optional(SessionId),
  }),
  z.object({
    op: z.literal("managed_create"),
    operation_key: OperationKey,
    repo: SystemPath,
    goal: Goal,
    harness: RequestHarness,
    acceptance: optional(z.array(UnicodeText)),
    policy: optional(ManagedPolicy),
  }),
  z.object({
    op: z.literal("managed_cancel"),
    operation_key: OperationKey,
    job: JobId,
    expected_revision: optional(Counter),
    reason: UnicodeText,
    task: optional(TaskId),
  }),
  z.object({ op: z.literal("managed_status"), job: JobId }),
  z.object({ op: z.literal("managed_list") }),
  z.object({ op: z.literal("job_repair"), job: JobId }),
  z.object({ op: z.literal("job_export"), job: JobId, path: optional(SystemPath), env }),
  z.object({
    op: z.literal("managed_note"),
    operation_key: OperationKey,
    job: JobId,
    expected_revision: optional(Counter),
    note: Note,
  }),
  z.object({
    op: z.literal("managed_checkpoint"),
    operation_key: OperationKey,
    job: JobId,
    expected_revision: optional(Counter),
  }),
  z.object({
    op: z.literal("managed_continue"),
    operation_key: OperationKey,
    job: JobId,
    expected_revision: optional(Counter),
    fidelity: optional(z.array(Fidelity)),
    pin: optional(NodeId),
  }),
  z.object({ op: z.literal("managed_inspect"), job: JobId }),
  z.object({
    op: z.literal("managed_wait"),
    jobs: z.array(JobId),
    seen: optional(Counter),
    wait_ms: z.number().int().min(0).max(U32_MAX),
  }),
  z.object({
    op: z.literal("managed_drain"),
    node: NodeId,
    action: z.discriminatedUnion("kind", [
      z.object({ kind: z.enum(["cordon", "status", "resume"]) }),
      z.object({ kind: z.literal("evacuate"), attempt: AttemptId, to: NodeId }),
    ]),
  }),
  z.object({ op: z.literal("managed_placement_plan"), job: JobId }),
  z.object({
    op: z.literal("managed_submit"),
    operation_key: OperationKey,
    goal: Goal,
    harness: RequestHarness,
    acceptance: optional(z.array(UnicodeText)),
    source: ManagedSource,
    policy: optional(ManagedPolicy),
  }),
  z.object({
    op: z.literal("managed_submit_group"),
    jobs: z.array(z.strictObject({
      operation_key: OperationKey,
      goal: Goal,
      harness: RequestHarness,
      acceptance: z.array(UnicodeText),
      snapshot: SnapshotId,
      policy: ManagedPolicy.nullable().optional(),
    })),
  }),
  z.strictObject({
    op: z.literal("managed_consumer_plan"),
    operation_key: OperationKey,
    plan: ManagedConsumerPlan,
  }),
  z.strictObject({
    op: z.literal("managed_consumer_admit"),
    operation_key: OperationKey,
    plan: ManagedConsumerPlan,
    inputs: z.tuple([ManagedConsumerSelection, ManagedConsumerSelection]),
  }),
  z.strictObject({
    op: z.literal("managed_review_preview"),
    ...reviewSelection,
  }),
  z.object({
    op: z.literal("managed_review_diff"),
    request: z.strictObject(reviewSelection),
    edit_budget: count.max(U32_MAX),
  }),
  z.object({
    op: z.literal("managed_review_batch_diff"),
    requests: z.array(z.strictObject(reviewSelection)),
    edit_budget: count.max(U32_MAX),
  }),
  z.strictObject({
    op: z.literal("managed_review_approve"),
    operation_key: OperationKey,
    preview: z.strictObject(reviewSelection),
    candidate: ReviewCandidateId,
  }),
  z.object({
    op: z.literal("managed_import"),
    path: SystemPath,
    export_allowlist: optional(z.array(UnicodeText)),
    known: optional(SnapshotId),
  }),
  z.object({
    op: z.literal("facade_mint"),
    actor: Actor,
    jobs: z.union([JobScope, z.strictObject({
      jobs: JobScope,
      allow: z.array(z.enum(["inspect", "watch", "submit", "cancel", "checkpoint", "continue"])),
    })]),
    resources: ResourceScope,
    expires_ms: count,
  }),
  z.object({ op: z.literal("facade_revoke"), token_id: UnicodeText }),
  z.object({ op: z.literal("facade_call"), authority: NodeId, message: FacadeJson }),
  z.object({
    op: z.literal("managed_register"),
    operation_key: OperationKey,
    job: JobId,
    expected_revision: optional(Counter),
    parent: TaskId,
    label: UnicodeText,
    class: z.enum(["build", "test"]),
    program: Program,
  }),
  z.object({ op: z.literal("job_export_psf"), job: JobId, dir: SystemPath }),
  /**
   * Reports what crashed or ended work left on the node, and removes it with `remove`
   * (docs/concepts/residuals.md, ADR 0030). A provider resource goes only through `worker`,
   * each with its own approval in `approvals`, given for this call alone.
   */
  z.object({
    op: z.literal("gc"),
    remove: z.boolean(),
    approvals: optional(z.array(GcApproval)),
    worker: optional(GcWorker),
  }),
  z.object({ op: z.literal("inspect"), job: JobId, attempt: optional(AttemptId) }),
  z.object({ op: z.literal("audit_export"), since_ms: optional(count), until_ms: optional(count), after: optional(UnicodeText) }),
  z.object({
    op: z.literal("managed_supersede"),
    operation_key: OperationKey,
    job: JobId,
    expected_revision: optional(Counter),
    attempt: optional(AttemptId),
    reason: UnicodeText,
  }),
  z.object({
    op: z.literal("managed_recover"),
    operation_key: OperationKey,
    job: JobId,
    expected_revision: optional(Counter),
    attempt: optional(AttemptId),
    from: optional(SnapshotId),
    reason: UnicodeText,
  }),
  z.object({ op: z.literal("node_invite"), addr: optional(UnicodeText), ttl_ms: optional(count), tunnel: optional(z.boolean()) }),
  z.object({ op: z.literal("node_join"), code: UnicodeText }),
  z.object({ op: z.literal("node_remove"), node: NodeId }),
  z.object({ op: z.literal("node_stop"), force: optional(z.boolean()) }),
  z.object({ op: z.literal("node_close") }),
  z.object({ op: z.literal("node_tunnel"), destination: UnicodeText, remote_port: z.number().int().min(0).max(0xffff) }),
  z.object({ op: z.literal("backup"), to: optional(NodeId), off: optional(z.boolean()) }),
  z.object({ op: z.literal("takeover"), go: optional(TakeoverKind) }),
]);
export type Request = z.infer<typeof Request>;
export type RequestOf<K extends Op> = Extract<Request, { op: K }>;

/** One ACP agent's settings in the node's `harness.toml`. */
export const AcpSettings = z.strictObject({ state_dir: Path });
export type AcpSettings = z.infer<typeof AcpSettings>;

/** The node's harness configuration, which a launch from a run plan must use. */
export const HarnessConfig = z.strictObject({
  acp: nullAsAbsent(z.record(UnicodeText, AcpSettings).default(() => ({}))),
});
export type HarnessConfig = z.infer<typeof HarnessConfig>;

/**
 * The fields of a run plan. A plan, its harness and its harness config
 * refuse a field this client does not know: the launch must apply every
 * setting, and one dropped would launch a harness configured otherwise
 * than the node captures and restores it (ADR 0018, Compatibility, rule 2).
 */
const runPlan = {
  job: JobId,
  epoch: Epoch,
  /** The ledger head the plan was made at, which a launch sends back in `launch_check`. */
  head: RecordHash,
  root: Path,
  harness: Harness,
  session: optional(SessionId),
  /** The newest harness version known to have written the session, which a resume must not go below. */
  known_writer: optional(HarnessVersion),
  goal: UnicodeText,
  harness_config: nullAsAbsent(HarnessConfig.default(() => ({ acp: {} }))),
  /** The home the node captures and restores harness state under; a launch under another home is refused. */
  home: Path,
};
const lease = { owner: NodeId, epoch: Epoch };

/**
 * A task receipt (ADR 0023): `status` is `running`, `exited`, `interrupted`,
 * `checkpointed` or `blocked`, and a newer node may send another; an
 * interrupted test never passed.
 */
export const Receipt = z.object({
  status: UnicodeText,
  exit: optional(signedCount),
  interrupted: z.boolean(),
  snapshot: optional(SnapshotId),
  reason: optional(UnicodeText),
});
export type Receipt = z.infer<typeof Receipt>;

/**
 * One task of a managed job; `state` is `open`, `succeeded`, `failed` or
 * `cancelled`, `class` (M5) is `build`, `test`, `harness` or `opaque`, and
 * a newer node may send another of either.
 */
export const ManagedTask = z.object({
  task: TaskId,
  parent: optional(TaskId),
  label: optional(UnicodeText),
  state: UnicodeText,
  class: optional(UnicodeText),
  receipt: optional(Receipt),
  program: optional(Program),
});
export type ManagedTask = z.infer<typeof ManagedTask>;

/**
 * One attempt of a managed job: `status` is `granted`, `running`,
 * `succeeded`, `failed`, `cancelled`, `checkpointed`, `lost` or `unknown`,
 * and a newer node may send another.
 */
export const ManagedAttempt = z.object({
  attempt: AttemptId,
  task: TaskId,
  generation: Counter,
  status: UnicodeText,
  assigned_runner: optional(NodeId),
  running_observation_seq: optional(Counter),
  initial_checkpoint: optional(SnapshotId),
  snapshot: optional(SnapshotId),
});
export type ManagedAttempt = z.infer<typeof ManagedAttempt>;

/** The fields of a managed job (ADR 0019); `state` is `active`, `finished` or `cancelled`. */
const managedJob = {
  job: JobId,
  revision: Counter,
  generation: Counter,
  state: UnicodeText,
  goal: UnicodeText,
  harness: Harness,
  primary_task: TaskId,
  tasks: z.array(ManagedTask),
  attempts: z.array(ManagedAttempt),
};

/** A managed job as the client API shows it. */
export const ManagedJob = z.object(managedJob);
export type ManagedJob = z.infer<typeof ManagedJob>;

/** The answer to a managed command: the same operation for every call with its key. */
const managedOperation = {
  operation: OperationId,
  operation_key: OperationKey,
  replayed: z.boolean(),
  job: ManagedJob,
};

const repairOutcomeOptions = [
  /** The chains no longer fork; the freeze is lifted. */
  z.object({ kind: z.literal("unforked") }),
  /** The peer's chain won by the fork rule; this node took it and kept its own ledger at `kept`. */
  z.object({ kind: z.literal("adopted"), epoch: Epoch, kept: Path, orphans: z.array(SnapshotId) }),
] as const;

/** Every repair outcome this client knows, read from the schema. */
export const REPAIR_OUTCOME_KINDS = tagsOf("kind", repairOutcomeOptions);

/** What a fork repair did; a kind a newer node sends reads as `unrecognized`. */
export const RepairOutcome = z.preprocess(
  unknownTagAsUnrecognized("kind", REPAIR_OUTCOME_KINDS),
  z.discriminatedUnion("kind", [...repairOutcomeOptions, z.object({ kind: z.literal("unrecognized") })]),
);
export type RepairOutcome = z.infer<typeof RepairOutcome>;

/** The result of a request; its kind is the request's op, and an unknown kind is an error. */
export const Reply = z.discriminatedUnion("kind", [
  z.object({ kind: z.literal("node_id"), node: NodeId, listen: SocketAddr, name: optional(UnicodeText) }),
  z.object({ kind: z.literal("node_add"), node: NodeId, addr: optional(UnicodeText), name: optional(UnicodeText) }),
  /** `left_out` counts the first peers left out so the rest fit in one answer; absent when none is. */
  z.object({ kind: z.literal("node_list"), peers: z.array(Peer), left_out: optional(count) }),
  z.object({ kind: z.literal("node_ping"), node: NodeId, rtt_ms: count, wire: Wire, clock_skew_ms: signedCount }),
  z.object({ kind: z.literal("job_new"), job: JobId, root: Path, repo: Path, harness: Harness, epoch: Epoch }),
  /** `left_out` counts the oldest jobs left out so the rest fit in one answer; absent when none is. */
  z.object({
    kind: z.literal("job_list"),
    jobs: z.array(JobSummary),
    closed: z.array(ClosedJob),
    left_out: optional(count),
  }),
  z.object({
    kind: z.literal("job_status"),
    job: JobId,
    node: NodeId,
    goal: UnicodeText,
    harness: Harness,
    owner: NodeId,
    epoch: Epoch,
    view: View,
    snapshot: optional(SnapshotState),
    workspace: optional(Workspace),
    /** Why the workspace marker could not be read; `workspace` is then absent. */
    workspace_unreadable: optional(UnicodeText),
    process: Process,
    records: count,
    /** The paired nodes that have not acknowledged a copy of the owner's last suspend; absent when there is none. */
    no_copy_on: optional(z.array(NodeId)),
  }),
  z.object({ kind: z.literal("job_log"), left_out: nullAsAbsent(count.default(0)), records: z.array(LogRecord) }),
  z.strictObject({ kind: z.literal("job_run"), ...runPlan }),
  z.strictObject({ kind: z.literal("job_resume"), ...runPlan }),
  /** `no_copy_on` names the paired nodes without a copy yet, and the node goes on copying; absent when each has one. */
  z.object({ kind: z.literal("job_suspend"), snapshot: SnapshotId, no_copy_on: optional(z.array(NodeId)) }),
  z.object({ kind: z.literal("job_move"), ...lease }),
  z.object({ kind: z.literal("job_steal"), ...lease }),
  z.object({ kind: z.literal("job_decide"), text: UnicodeText }),
  z.object({ kind: z.literal("doctor"), report: DoctorReport }),
  z.object({ kind: z.literal("harness_started"), epoch: Epoch, harness: Harness, pid: Pid }),
  z.object({ kind: z.literal("harness_session"), harness: Harness, session: SessionId }),
  z.object({ kind: z.literal("harness_exited") }),
  z.object({ kind: z.literal("launch_check") }),
  z.object({ kind: z.literal("managed_create"), ...managedOperation }),
  z.object({ kind: z.literal("managed_cancel"), ...managedOperation }),
  z.object({ kind: z.literal("managed_status"), ...managedJob }),
  /** `left_out` counts the oldest jobs left out so the rest fit in one answer; absent when none is. */
  z.object({ kind: z.literal("managed_list"), jobs: z.array(ManagedJob), left_out: optional(count) }),
  z.object({ kind: z.literal("job_repair"), peer: NodeId, outcome: RepairOutcome }),
  z.object({ kind: z.literal("job_export"), snapshot: SnapshotId, root: Path, chain: z.array(SnapshotId) }),
  z.object({ kind: z.literal("managed_note"), ...managedOperation }),
  z.object({ kind: z.literal("managed_checkpoint"), ...managedOperation }),
  z.object({ kind: z.literal("managed_continue"), ...managedOperation }),
  z.object({
    kind: z.literal("managed_inspect"),
    ...inspection,
    checkpoint_consumer: optional(
      z.object({
        base: SnapshotId,
        source: SnapshotId,
        inputs: z.tuple([
          z.object(ManagedConsumerSelection.shape),
          z.object(ManagedConsumerSelection.shape),
        ]),
      }),
    ),
  }),
  z.object({ kind: z.literal("managed_wait"), changes: Counter, changed: z.boolean() }),
  z.object({
    kind: z.literal("managed_drain"),
    node: NodeId,
    cordoned: z.boolean(),
    configured_slots: optional(z.number().int().min(1).max(0xffff)),
    blockers: z.array(z.object({ job: JobId, attempt: AttemptId, reason: UnicodeText })),
    left_out: z.number().int().min(0).max(U32_MAX),
    requested: optional(JobId),
  }),
  z.object({
    kind: z.literal("managed_placement_plan"),
    job: JobId,
    revision: Counter,
    decided_at_ms: count,
    recommended: NodeId.nullable(),
    candidates: z.array(z.object({
      node: NodeId,
      verdict: PlacementVerdict,
      probe_ms: z.number().int().min(0).max(U32_MAX),
      measurement: z.object({
        os: UnicodeText,
        arch: UnicodeText,
        free_disk_bytes: z.string().refine((text) => /^\+?[0-9]+$/.test(text) && BigInt(text) <= U64_MAX, "not an unsigned decimal"),
        load_1m_milli: z.number().int().min(0).max(U32_MAX).nullable().default(null),
        measured_at_ms: count,
      }).nullable().default(null),
    })),
  }),
  z.object({ kind: z.literal("managed_submit"), ...managedOperation }),
  z.object({
    kind: z.literal("managed_submit_group"),
    jobs: z.array(z.object({ operation_key: OperationKey, job: JobId, replayed: z.boolean() })),
  }),
  z.object({ kind: z.literal("managed_consumer_plan") }),
  z.object({ kind: z.literal("managed_consumer_admit"), ...managedOperation }),
  z.object({
    kind: z.literal("managed_review_preview"),
    ...reviewProvenance,
    format: z.enum(["plain", "git"]),
    status: z.enum(["ready", "conflicted"]),
    conflict_count: z.union([z.literal("0"), Counter]),
    conflict_paths: z.array(Path),
    directory: SystemPath,
    candidate: optional(ManagedReviewCandidate),
  }),
  z.object({
    kind: z.literal("managed_review_diff"),
    selection: z.object(reviewProvenance),
    changes: z.array(ReviewChange).nullish(),
    left_out: optional(ReviewLeftOut),
  }),
  z.object({
    kind: z.literal("managed_review_batch_diff"),
    selections: z.array(z.object(reviewProvenance)),
    changes: z.array(z.array(ReviewChange)).nullable(),
    left_out: optional(z.array(ReviewLeftOut)),
  }),
  z.object({
    kind: z.literal("managed_review_approve"),
    approval: OperationId,
    operation_key: OperationKey,
    preview: z.object(reviewProvenance),
    candidate: ManagedReviewCandidate,
    approved_ms: count,
    replayed: z.boolean(),
  }),
  z.object({ kind: z.literal("managed_import"), snapshot: SnapshotId }),
  z.object({ kind: z.literal("facade_mint"), token_id: UnicodeText, bearer: z.string().regex(HEX_32, "not 64 lowercase hex") }),
  z.object({ kind: z.literal("facade_revoke"), revoked: z.boolean() }),
  z.object({ kind: z.literal("facade_call"), message: FacadeJson }),
  z.object({ kind: z.literal("managed_register"), ...managedOperation }),
  /** A Portable Session Format container the node wrote (ADR 0029). */
  z.object({
    kind: z.literal("job_export_psf"),
    dir: Path,
    digest: UnicodeText,
    fidelity: UnicodeText,
    snapshot: SnapshotId,
    attachments: z.array(UnicodeText),
    left_behind: z.array(UnicodeText),
  }),
  /** What `gc` found and did (ADR 0030). */
  z.object({
    kind: z.literal("gc"),
    removing: z.boolean(),
    live: z.array(GcLive),
    residuals: z.array(GcResidual),
    kept: z.array(GcKept),
  }),
  /** The whole managed state of a job or one attempt (ADR 0031). */
  z.object({ kind: z.literal("inspect"), ...inspectReport }),
  /** One page of the audit rows; `next` is the cursor of the next page, absent on the last. */
  z.object({ kind: z.literal("audit_export"), records: z.array(AuditRecord), next: optional(UnicodeText) }),
  z.object({ kind: z.literal("managed_supersede"), ...managedOperation }),
  z.object({ kind: z.literal("managed_recover"), ...managedOperation }),
  /** `code` lets its holder pair one machine with the node; keep it out of logs. */
  z.object({
    kind: z.literal("node_invite"),
    code: UnicodeText,
    listen: SocketAddr,
    addrs: z.array(UnicodeText),
    ttl_ms: count,
  }),
  z.object({ kind: z.literal("node_join"), node: NodeId, addr: optional(UnicodeText), name: optional(UnicodeText) }),
  z.object({ kind: z.literal("node_remove"), node: NodeId, removed: z.boolean(), tunnel: optional(UnicodeText) }),
  z.object({ kind: z.literal("node_stop"), node: NodeId, jobs: count }),
  z.object({ kind: z.literal("node_close"), listen: SocketAddr, closed: z.array(SocketAddr) }),
  z.object({ kind: z.literal("node_tunnel"), addr: UnicodeText }),
  /** Who keeps a copy of whose list of managed jobs (ADR 0037). */
  z.object({
    kind: z.literal("backup"),
    backup: optional(ChosenBackup),
    keeps: optional(KeptCopy),
    managed_by: optional(NodeId),
  }),
  /** What a takeover does, or did when `done`. */
  z.object({
    kind: z.literal("takeover"),
    from: NodeId,
    name: optional(UnicodeText),
    how: TakeoverKind,
    done: z.boolean(),
    copied_at_ms: count,
    unfinished: count,
    restarting_count: count,
    restarting: z.array(z.object({ job: JobId, node: NodeId, goal: UnicodeText })),
    unreachable: optional(z.array(NodeId)),
    files_missing: MissingFiles,
    set_aside: optional(UnicodeText),
  }),
]);
export type Reply = z.infer<typeof Reply>;
export type ReplyTo<K extends Op> = Extract<Reply, { kind: K }>;

export type NodeIdentity = ReplyTo<"node_id">;
export type Paired = ReplyTo<"node_add" | "node_join">;
export type PeerList = ReplyTo<"node_list">;
export type Pong = ReplyTo<"node_ping">;
export type Invited = ReplyTo<"node_invite">;
export type Unpaired = ReplyTo<"node_remove">;
export type Closed = ReplyTo<"node_close">;
export type Tunneled = ReplyTo<"node_tunnel">;
export type Stopping = ReplyTo<"node_stop">;
export type BackupState = ReplyTo<"backup">;
export type Takeover = ReplyTo<"takeover">;
export type JobCreated = ReplyTo<"job_new">;
export type JobList = ReplyTo<"job_list">;
export type JobStatus = ReplyTo<"job_status">;
export type JobLog = ReplyTo<"job_log">;
export type RunPlan = ReplyTo<"job_run" | "job_resume">;
export type Suspended = ReplyTo<"job_suspend">;
export type Lease = ReplyTo<"job_move" | "job_steal">;
export type Registered = ReplyTo<"harness_started">;
export type SessionRecorded = ReplyTo<"harness_session">;
export type ManagedOperation = ReplyTo<
    | "managed_create"
  | "managed_cancel"
  | "managed_note"
  | "managed_register"
  | "managed_checkpoint"
  | "managed_continue"
  | "managed_supersede"
  | "managed_recover"
  | "managed_submit"
  | "managed_consumer_admit"
>;
export type SnapshotSubmit = RequestOf<"managed_submit_group">["jobs"][number];
export type ManagedSubmitGroup = ReplyTo<"managed_submit_group">;
export type ManagedInspection = ReplyTo<"managed_inspect">;
export type ManagedPlacementPlan = ReplyTo<"managed_placement_plan">;
export type Imported = ReplyTo<"managed_import">;
export type Minted = ReplyTo<"facade_mint">;
export type Revoked = ReplyTo<"facade_revoke">;
export type ManagedStatus = ReplyTo<"managed_status">;
export type ManagedJobs = ReplyTo<"managed_list">;
export type Repaired = ReplyTo<"job_repair">;
export type Exported = ReplyTo<"job_export">;
export type PsfExported = ReplyTo<"job_export_psf">;
export type GcReport = ReplyTo<"gc">;
export type InspectReport = ReplyTo<"inspect">;
export type AuditPage = ReplyTo<"audit_export">;

// The exchange.

/** The client's first frame on a connection. */
export const Hello = z.object({ api: z.number().int().min(0).max(U32_MAX), client: UnicodeText });
export type Hello = z.infer<typeof Hello>;

/** What a node says about itself when it accepts a client. */
export const Welcome = z.object({
  type: z.literal("welcome"),
  api: z.number().int().min(0).max(U32_MAX),
  node: NodeId,
  node_version: UnicodeText,
  capabilities: z.array(UnicodeText),
});
export type Welcome = z.infer<typeof Welcome>;

/** The node's answer to a hello; after `incompatible` the node closes. */
export const HelloAnswer = z.discriminatedUnion("type", [
  Welcome,
  z.object({
    type: z.literal("incompatible"),
    api: z.number().int().min(0).max(U32_MAX),
    node_version: UnicodeText,
  }),
]);
export type HelloAnswer = z.infer<typeof HelloAnswer>;

/** A frame from the node once it welcomed the client: events, then one final frame. */
export const Answer = z.discriminatedUnion("type", [
  z.object({ type: z.literal("event"), event: Event }),
  z.object({ type: z.literal("done"), reply: Reply }),
  z.object({ type: z.literal("refused"), refusal: Refusal }),
]);
export type Answer = z.infer<typeof Answer>;

/** Whether `reply` answers `op`. */
export function isReplyTo<K extends Op>(reply: Reply, op: K): reply is ReplyTo<K> {
  return reply.kind === op;
}

/** The optional request fields a node lists as `<op>.<field>` once it applies them, as Rust's `Request::FIELDS`. */
export const REQUEST_FIELDS = [
  "harness_started.planned", "harness_started.version",
  "managed_submit.policy.platform", "managed_create.policy.platform",
  "managed_consumer_plan.plan.policy.platform", "managed_consumer_admit.plan.policy.platform",
  "managed_import.known",
  "job_run.ignore_silent_peer", "job_resume.ignore_silent_peer",
  "node_invite.tunnel",
] as const;

/**
 * Every capability a node of this api version lists in its welcome, in
 * order: its ops, then the optional request fields it applies, then the
 * roots of a client's environment, as Rust's `capabilities()`.
 */
export const CAPABILITIES: readonly string[] = [...OPS, ...REQUEST_FIELDS, ...ROOT_CAPABILITIES];

/**
 * The capabilities, beyond its op, a node must list for `request` to mean
 * what it says, as Rust's `Request::needs()`: with an environment, one for
 * every root this client knows, set or not, and for `harness_started`, one
 * for each optional field it sends. A root left unset must be removed from
 * the tool's environment, never the daemon's own, and a node that does not
 * know the root would leave the daemon's value in place.
 */
export function capabilitiesNeeded(request: Request): readonly string[] {
  const env = "env" in request ? request.env : undefined;
  const needs: string[] = env === undefined ? [] : [...ROOT_CAPABILITIES];
  if (request.op === "harness_started") {
    if (request.planned !== undefined) {
      needs.push(REQUEST_FIELDS[0]);
    }
    if (request.version !== undefined) {
      needs.push(REQUEST_FIELDS[1]);
    }
  }
  if ((request.op === "managed_submit" || request.op === "managed_create") && request.policy?.platform !== undefined) {
    needs.push(request.op === "managed_submit" ? REQUEST_FIELDS[2] : REQUEST_FIELDS[3]);
  }
  if ((request.op === "managed_consumer_plan" || request.op === "managed_consumer_admit") && request.plan.policy?.platform !== undefined) {
    needs.push(request.op === "managed_consumer_plan" ? REQUEST_FIELDS[4] : REQUEST_FIELDS[5]);
  }
  if (request.op === "managed_import" && request.known !== undefined) {
    needs.push("managed_import.known");
  }
  if ((request.op === "job_run" || request.op === "job_resume") && request.ignore_silent_peer === true) {
    needs.push(request.op === "job_run" ? "job_run.ignore_silent_peer" : "job_resume.ignore_silent_peer");
  }
  if (request.op === "node_invite" && request.tunnel === true) {
    needs.push("node_invite.tunnel");
  }
  return needs;
}
