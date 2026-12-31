// A client of one local node, mirroring crates/fabric-client/src/client.rs.
//
// Nothing is sent before the state directory and the socket prove to be
// this user's alone, and every directory above them one that only this
// user or root can change, because a run plan read from the socket decides
// what the caller launches (ADR 0016, ADR 0018). Every call is one
// connection: a hello, the node's welcome, one request, the node's events
// as they happen and one final answer, whose kind must be the request's op.

import type { Stats } from "node:fs";
import { lstat, realpath } from "node:fs/promises";
import { randomUUID } from "node:crypto";
import { createConnection, type Socket } from "node:net";
import { basename, dirname, join, resolve } from "node:path";
import type { z } from "zod";

import {
  ClosedBeforeAnswerError,
  ClosedBeforeWelcomeError,
  FabricError,
  FrameIoError,
  IncompatibleError,
  InvalidRequestError,
  MalformedError,
  NoDaemonError,
  RefusedError,
  UnexpectedError,
  UnsupportedError,
  UnsupportedFieldError,
  UntrustedError,
} from "./errors.ts";
import { type ClientMessage, type FacadeAnswer, readAnswer, writeClientMessage, type Submit } from "./facade.ts";
import { createFrameDecoder, decodeJson, encodeFrame } from "./frame.ts";
import {
  API_VERSION,
  Answer,
  capabilitiesNeeded,
  type ClientEnv,
  type Decision,
  type DoctorReport,
  type Epoch,
  type Harness,
  type HarnessVersion,
  Hello,
  HelloAnswer,
  isReplyTo,
  type JobCreated,
  type JobId,
  type TaskId,
  type SnapshotId,
  type JobList,
  type JobLog,
  type JobStatus,
  type KnownEvent,
  type Lease,
  type Fidelity,
  type Imported,
  type JobScope,
  type ManagedInspection,
  type ManagedPlacementPlan,
  type ManagedJobs,
  type ManagedOperation,
  type ManagedStatus,
  type ManagedSubmitGroup,
  type SnapshotSubmit,
  type Minted,
  type Note,
  type Program,
  type ResourceScope,
  type Revoked,
  type Repaired,
  type Exported,
  type PsfExported,
  type GcApproval,
  type GcReport,
  type GcWorker,
  type InspectReport,
  type Invited,
  type AttemptId,
  type AuditPage,
  type Counter,
  type NodeId,
  OperationKey,
  type NodeIdentity,
  type Paired,
  type PeerList,
  type Pid,
  type Pong,
  type Registered,
  type ReplyTo,
  type RequestOf,
  Request,
  type RunPlan,
  type SessionId,
  type SessionRecorded,
  type Suspended,
  type SystemPath,
  type Closed,
  type Tunneled,
  type BackupState,
  type Takeover,
  type TakeoverKind,
  type Stopping,
  type Unpaired,
  type Welcome,
} from "./schema.ts";

/** This SDK's version, which it names in its hello. */
export const SDK_VERSION = "0.1.0";

export type ClientOptions = {
  /** The node's control socket, `<state>/fabric.sock`. */
  readonly socketPath: string;
  /** The name and version the hello carries, for the node's log. */
  readonly name?: string;
};

export type CallOptions = {
  /**
   * Called with each event as it arrives, in order. A promise it returns
   * is awaited before the next event, so an async handler sees them in
   * order too and the call resolves only after the last one finished. An
   * event of a kind this client does not know is skipped. If it throws or
   * rejects, the call rejects with that error; the node still finishes
   * the command.
   */
  readonly onEvent?: ((event: KnownEvent) => void) | ((event: KnownEvent) => Promise<void>);
};

/** A harness the caller launched from a run plan. */
export type Launched = {
  readonly job: JobId;
  /** The epoch the plan was made under. */
  readonly epoch: Epoch;
  /** The harness process, which leads its own process group. */
  readonly pid: Pid;
  readonly harness: Harness;
};

/** What a launch knows of the harness it started, for `harnessStarted`. */
export type Started = {
  /** The session it continues or created, when known. */
  readonly session?: SessionId;
  /** The session the plan continues; a new one when absent. A node that recorded another since refuses the launch. */
  readonly planned?: SessionId;
  /** The version the launch asked of the harness, when it asked: the newest known to have run the session. */
  readonly version?: HarnessVersion;
};

/** A client of the node whose control socket is at a path. */
export class FabricClient {
  readonly socketPath: string;
  readonly name: string;
  readonly #hello: Hello;

  /**
   * Throws `InvalidRequestError` for a name the hello cannot carry, such
   * as one cut with `.slice()` in the middle of an emoji, which holds a
   * lone UTF-16 surrogate.
   */
  constructor(options: ClientOptions) {
    this.socketPath = options.socketPath;
    this.name = options.name ?? `fabric-sdk-typescript/${SDK_VERSION}`;
    const hello = Hello.safeParse({ api: API_VERSION, client: this.name });
    if (!hello.success) {
      throw new InvalidRequestError(`the client name: ${hello.error.message}`, hello.error);
    }
    this.#hello = hello.data;
  }

  /** Connects, checks the api version and returns what the node says about itself. */
  async hello(): Promise<Welcome> {
    const { exchange, welcome } = await this.connect();
    exchange.close();
    return welcome;
  }

  /**
   * Sends `request` and returns its reply, handing each event to
   * `onEvent` as it arrives. The request is validated first, so one that
   * does not parse never leaves the client.
   */
  async call<R extends Request>(request: R, options: CallOptions = {}): Promise<ReplyTo<R["op"]>> {
    const checked = Request.safeParse(request);
    if (!checked.success) {
      throw new InvalidRequestError(checked.error.message, checked.error);
    }
    if (checked.data.op === "managed_submit_group") {
      const { jobs } = checked.data;
      if (jobs.length < 1 || jobs.length > 100) {
        throw new InvalidRequestError("a group must contain 1 to 100 jobs", undefined);
      }
      if (new Set(jobs.map((job) => job.operation_key)).size !== jobs.length) {
        throw new InvalidRequestError("duplicate operation key in snapshot group", undefined);
      }
      if (Buffer.byteLength(JSON.stringify(checked.data)) > (1 << 20)) {
        throw new InvalidRequestError("snapshot group exceeds the 1 MiB request limit", undefined);
      }
    }
    const op: R["op"] = request.op;
    const { exchange, welcome } = await this.connect();
    try {
      if (!welcome.capabilities.includes(op)) {
        throw new UnsupportedError(op);
      }
      const unlisted = capabilitiesNeeded(checked.data).find((name) => !welcome.capabilities.includes(name));
      if (unlisted !== undefined) {
        throw new UnsupportedFieldError(op, unlisted);
      }
      await exchange.send(checked.data);
      for (;;) {
        const answer = await exchange.receive(Answer);
        if (answer === null) {
          throw new ClosedBeforeAnswerError(op);
        }
        switch (answer.type) {
          case "event":
            if (answer.event.kind !== "unrecognized") {
              await options.onEvent?.(answer.event);
            }
            break;
          case "done": {
            const got = answer.reply.kind;
            if (checked.data.op === "managed_submit_group" && answer.reply.kind === "managed_submit_group") {
              const { jobs } = checked.data;
              const admissions = answer.reply.jobs;
              if (admissions.length !== jobs.length ||
                  admissions.some((entry, i) => entry.operation_key !== jobs[i]?.operation_key)) {
                throw new MalformedError("group admissions do not match the submitted operation keys in order");
              }
            }
            if (isReplyTo(answer.reply, op)) {
              return answer.reply;
            }
            throw new UnexpectedError(op, got);
          }
          case "refused":
            throw new RefusedError(answer.refusal);
        }
      }
    } finally {
      exchange.close();
    }
  }

  /** This node's id and listening address. */
  nodeId(options?: CallOptions): Promise<NodeIdentity> {
    return this.call({ op: "node_id" }, options);
  }

  /** Pairs a peer, at `addr` (`host:port`) when this node can dial it. */
  nodeAdd(node: NodeId, options: CallOptions & { readonly addr?: string } = {}): Promise<Paired> {
    return this.call({ op: "node_add", node, addr: options.addr }, options);
  }

  /** The paired peers. */
  nodeList(options?: CallOptions): Promise<PeerList> {
    return this.call({ op: "node_list" }, options);
  }

  /** Dials a peer and pings it. */
  nodePing(node: NodeId, options?: CallOptions): Promise<Pong> {
    return this.call({ op: "node_ping", node }, options);
  }

  /**
   * Opens an invite another machine joins with once, at `addr` or this
   * machine's network addresses. It can open a port on a node that listens
   * on loopback only; start the node at the reply's `listen` from then on.
   * With `tunnel`, `addr` is the end of a tunnel to the node and no port opens.
   */
  nodeInvite(
    options: CallOptions & { readonly addr?: string; readonly ttlMs?: number; readonly tunnel?: boolean } = {},
  ): Promise<Invited> {
    return this.call({ op: "node_invite", addr: options.addr, ttl_ms: options.ttlMs, tunnel: options.tunnel }, options);
  }

  /** Pairs the node with the one whose invite gave `code`. */
  nodeJoin(code: string, options?: CallOptions): Promise<Paired> {
    return this.call({ op: "node_join", code }, options);
  }

  /** Unpairs a node and ends its connection. */
  nodeRemove(node: NodeId, options?: CallOptions): Promise<Unpaired> {
    return this.call({ op: "node_remove", node }, options);
  }

  /**
   * Closes the open invite and stops the node from listening where other
   * machines reach it. Live connections go on until they end. Start the
   * node on 127.0.0.1 from then on.
   */
  nodeClose(options?: CallOptions): Promise<Closed> {
    return this.call({ op: "node_close" }, options);
  }

  /**
   * Opens an SSH connection from the node to the loopback port `remotePort`
   * on `destination`, a machine as the user names it to `ssh`. Pair with an
   * invite made there with `tunnel` at the reply's `addr`.
   */
  nodeTunnel(destination: string, remotePort: number, options?: CallOptions): Promise<Tunneled> {
    return this.call({ op: "node_tunnel", destination, remote_port: remotePort }, options);
  }

  /**
   * Makes the paired node `to` the backup of this one's managed jobs: it
   * keeps a copy of the list and can take it over. With `off` there is no
   * backup any more; with neither, nothing changes. Answers how it stands.
   */
  backup(options: CallOptions & { readonly to?: NodeId; readonly off?: boolean } = {}): Promise<BackupState> {
    return this.call({ op: "backup", to: options.to, off: options.off }, options);
  }

  /**
   * Makes this node the manager of the jobs it keeps a copy of. Without
   * `go` nothing changes and the answer says what would happen; pass the
   * `how` of that answer as `go` to do it.
   */
  takeover(options: CallOptions & { readonly go?: TakeoverKind } = {}): Promise<Takeover> {
    return this.call({ op: "takeover", go: options.go }, options);
  }

  /** Ends the node's process after it answers. Refused while jobs run there, unless `force`. */
  nodeStop(options: CallOptions & { readonly force?: boolean } = {}): Promise<Stopping> {
    return this.call({ op: "node_stop", force: options.force }, options);
  }

  /**
   * Makes a job from the repository at `repo`, an absolute path on the
   * node; a relative one never leaves the client, since the node would
   * read it against its own working directory.
   */
  jobNew(repo: SystemPath, goal: string, harness: Harness, options?: CallOptions): Promise<JobCreated> {
    return this.call({ op: "job_new", repo, goal, harness }, options);
  }

  /** Every job the node knows. */
  jobList(options?: CallOptions): Promise<JobList> {
    return this.call({ op: "job_list" }, options);
  }

  /** One job's state on the node. */
  jobStatus(job: JobId, options?: CallOptions): Promise<JobStatus> {
    return this.call({ op: "job_status", job }, options);
  }

  /** One job's ledger. */
  jobLog(job: JobId, options?: CallOptions): Promise<JobLog> {
    return this.call({ op: "job_log", job }, options);
  }

  /**
   * Checks the job may run on the node and returns what to launch. `env`
   * is the environment the caller launches the harness in, such as
   * `clientEnvFromProcess()`; the node keeps it for work no client asks
   * for, such as a peer's pull of the job.
   */
  jobRun(job: JobId, options: CallOptions & { readonly env?: ClientEnv } = {}): Promise<RunPlan> {
    return this.call({ op: "job_run", job, env: options.env }, options);
  }

  /** Pulls the job if another node owns it, restores it, and returns what to launch. */
  jobResume(
    job: JobId,
    options: CallOptions & {
      /** The node that holds the job, when this node has never seen it. */
      readonly on?: NodeId;
      /** A harness to use instead of the job's. */
      readonly harness?: Harness;
      /** Waive the preflight refusals that can be waived. */
      readonly force?: boolean;
      /** The caller's environment, such as `clientEnvFromProcess()`; the node's own when absent. */
      readonly env?: ClientEnv;
    } = {},
  ): Promise<RunPlan> {
    const { on, harness, force = false, env } = options;
    return this.call({ op: "job_resume", job, on, harness, force, env }, options);
  }

  /**
   * Stops the harness, snapshots the workspace and records the suspend,
   * measuring with `env`, the caller's environment, or the node's own.
   */
  jobSuspend(job: JobId, options: CallOptions & { readonly env?: ClientEnv } = {}): Promise<Suspended> {
    return this.call({ op: "job_suspend", job, env: options.env }, options);
  }

  /** Moves the job to the peer `to` and returns the lease once the move is decided. */
  jobMove(
    job: JobId,
    to: NodeId,
    options: CallOptions & { readonly force?: boolean; readonly env?: ClientEnv } = {},
  ): Promise<Lease> {
    const { force = false, env } = options;
    return this.call({ op: "job_move", job, to, force, env }, options);
  }

  /** Takes the job without its owner's consent; without `force` the node refuses with the cost. */
  jobSteal(
    job: JobId,
    options: CallOptions & { readonly reason?: string; readonly force?: boolean } = {},
  ): Promise<Lease> {
    const { reason = "", force = false } = options;
    return this.call({ op: "job_steal", job, reason, force }, options);
  }

  /** Records an approval or a rejection, with the user's note, and returns the recorded text. */
  async jobDecide(job: JobId, decision: Decision, note: string, options?: CallOptions): Promise<string> {
    const reply = await this.call({ op: "job_decide", job, decision, note }, options);
    return reply.text;
  }

  /** The node's facts, or, with `peer`, their comparison with the peer's, measured with `env` or the node's own. */
  async doctor(
    options: CallOptions & { readonly peer?: NodeId; readonly job?: JobId; readonly env?: ClientEnv } = {},
  ): Promise<DoctorReport> {
    const { peer, job, env } = options;
    const reply = await this.call({ op: "doctor", peer, job, env }, options);
    return reply.report;
  }

  /**
   * Asks the node whether `plan` still holds: before any setup step, under
   * the tree lock, so a launch whose plan another launch, a suspend or a
   * peer's record overtook refuses before it writes to the workspace.
   */
  async launchCheck(plan: RunPlan, options?: CallOptions): Promise<void> {
    const { job, epoch, head, harness, session } = plan;
    await this.call({ op: "launch_check", job, epoch, head, harness, session }, options);
  }

  /**
   * Makes a managed job (ADR 0019). To retry safely after a lost answer,
   * make a key with `newOperationKey()`, pass it as `operationKey` and
   * pass it again on the retry: the node answers with the same job, never
   * a second one. Without one, a fresh key is made and the reply names it.
   */
  managedCreate(
    repo: SystemPath,
    goal: string,
    harness: Harness,
    options: CallOptions & { readonly operationKey?: OperationKey } = {},
  ): Promise<ManagedOperation> {
    const operation_key = options.operationKey ?? newOperationKey();
    return this.call({ op: "managed_create", operation_key, repo, goal, harness }, options);
  }

  /**
   * Cancels a managed job none of whose attempts may still run, checking
   * its revision when `expectedRevision` is given; the key as for `managedCreate`.
   */
  managedCancel(
    job: JobId,
    reason: string,
    options: CallOptions & { readonly operationKey?: OperationKey; readonly expectedRevision?: Counter } = {},
  ): Promise<ManagedOperation> {
    const operation_key = options.operationKey ?? newOperationKey();
    const expected_revision = options.expectedRevision;
    return this.call({ op: "managed_cancel", operation_key, job, expected_revision, reason }, options);
  }

  /** One managed job. */
  managedStatus(job: JobId, options?: CallOptions): Promise<ManagedStatus> {
    return this.call({ op: "managed_status", job }, options);
  }

  /** Every managed job. */
  managedList(options?: CallOptions): Promise<ManagedJobs> {
    return this.call({ op: "managed_list" }, options);
  }

  /** Makes a managed job from a source that is not a repository on the node (M5); the key as for `managedCreate`. */
  managedSubmit(operation_key: OperationKey, submit: Submit, options?: CallOptions): Promise<ManagedOperation> {
    const { goal, harness, source, policy } = submit;
    const acceptance = submit.acceptance.length === 0 ? undefined : submit.acceptance;
    return this.call({ op: "managed_submit", operation_key, goal, harness, acceptance, source, policy }, options);
  }

  /** Admit a group of immutable snapshot jobs in one transaction. Retry using the original keys. */
  managedSubmitGroup(jobs: readonly SnapshotSubmit[], options?: CallOptions): Promise<ManagedSubmitGroup> {
    return this.call({ op: "managed_submit_group", jobs: [...jobs] }, options);
  }

  /** Records a note on a managed job (M5); the key as for `managedCreate`. */
  managedNote(
    operation_key: OperationKey,
    job: JobId,
    note: Note,
    expectedRevision?: Counter,
    options?: CallOptions,
  ): Promise<ManagedOperation> {
    const expected_revision = expectedRevision;
    return this.call({ op: "managed_note", operation_key, job, expected_revision, note }, options);
  }

  /**
   * Registers a build or test task with the program it runs under `parent`
   * (the launch path); the key as for `managedCreate`. With a live attempt
   * of the parent its node is asked to spawn the task.
   */
  managedRegister(
    operation_key: OperationKey,
    job: JobId,
    registration: { parent: TaskId; label: string; class: "build" | "test"; program: Program },
    expectedRevision?: Counter,
    options?: CallOptions,
  ): Promise<ManagedOperation> {
    const expected_revision = expectedRevision;
    const { parent, label, class: taskClass, program } = registration;
    return this.call(
      { op: "managed_register", operation_key, job, expected_revision, parent, label, class: taskClass, program },
      options,
    );
  }

  /** Takes a checkpoint cut of a managed job's live attempt (M5). */
  managedCheckpoint(
    operation_key: OperationKey,
    job: JobId,
    expectedRevision?: Counter,
    options?: CallOptions,
  ): Promise<ManagedOperation> {
    const expected_revision = expectedRevision;
    return this.call({ op: "managed_checkpoint", operation_key, job, expected_revision }, options);
  }

  /**
   * Takes the grant away from a managed job's `unknown` attempt and grants
   * nothing (ADR 0028); the job's live attempt when none is named.
   */
  managedSupersede(
    operation_key: OperationKey,
    job: JobId,
    choice: { expectedRevision?: Counter; attempt?: AttemptId; reason?: string } = {},
    options?: CallOptions,
  ): Promise<ManagedOperation> {
    const { expectedRevision: expected_revision, attempt } = choice;
    const reason = choice.reason ?? "superseded by the operator";
    return this.call({ op: "managed_supersede", operation_key, job, expected_revision, attempt, reason }, options);
  }

  /**
   * Recovers a managed job's `unknown` attempt from an acknowledged
   * checkpoint as a failover on another node, whatever its policy (ADR
   * 0028); the job's newest acknowledged checkpoint when none is named.
   */
  managedRecover(
    operation_key: OperationKey,
    job: JobId,
    choice: { expectedRevision?: Counter; attempt?: AttemptId; from?: SnapshotId; reason?: string } = {},
    options?: CallOptions,
  ): Promise<ManagedOperation> {
    const { expectedRevision: expected_revision, attempt, from } = choice;
    const reason = choice.reason ?? "recovered by the operator";
    return this.call({ op: "managed_recover", operation_key, job, expected_revision, attempt, from, reason }, options);
  }

  /** Continues a managed job on a newly placed attempt (M5). */
  managedContinue(
    operation_key: OperationKey,
    job: JobId,
    choice: { expectedRevision?: Counter; fidelity?: Fidelity[]; pin?: NodeId } = {},
    options?: CallOptions,
  ): Promise<ManagedOperation> {
    const { expectedRevision: expected_revision, fidelity, pin } = choice;
    return this.call({ op: "managed_continue", operation_key, job, expected_revision, fidelity, pin }, options);
  }

  /** Everything the journal holds about one managed job (M5). */
  managedInspect(job: JobId, options?: CallOptions): Promise<ManagedInspection> {
    return this.call({ op: "managed_inspect", job }, options);
  }

  /**
   * Waits until one of `jobs` changed after the mark `seen` of an earlier answer, 10 s at most.
   * Without `seen` it answers at once: take the mark, read the jobs, then wait. Empty means every job.
   */
  managedWait(
    jobs: readonly JobId[],
    seen: RequestOf<"managed_wait">["seen"],
    waitMs: number,
    options?: CallOptions,
  ): Promise<ReplyTo<"managed_wait">> {
    return this.call({ op: "managed_wait", jobs: [...jobs], seen, wait_ms: waitMs }, options);
  }

  /** Control a runner at this authority. An accepted handoff still needs inspection. */
  managedDrain(
    node: NodeId,
    action: RequestOf<"managed_drain">["action"],
    options?: CallOptions,
  ): Promise<ReplyTo<"managed_drain">> {
    return this.call({ op: "managed_drain", node, action }, options);
  }

  /** Previews initial placement using fresh measurements from registered nodes. */
  managedPlacementPlan(job: JobId, options?: CallOptions): Promise<ManagedPlacementPlan> {
    return this.call({ op: "managed_placement_plan", job }, options);
  }

  /** Captures a directory on the node into a snapshot (M5). */
  managedImport(path: SystemPath, exportAllowlist: string[] = [], options?: CallOptions): Promise<Imported> {
    const export_allowlist = exportAllowlist.length === 0 ? undefined : exportAllowlist;
    return this.call({ op: "managed_import", path, export_allowlist }, options);
  }

  /** Mints a facade token on the node's authority (ADR 0027); the bearer is shown once. */
  facadeMint(
    actor: string,
    jobs: JobScope,
    resources: ResourceScope,
    expiresMs: number,
    options: CallOptions & { readonly allow?: ReadonlyArray<ClientMessage["type"]> } = {},
  ): Promise<Minted> {
    const grant = { jobs, allow: [...(options.allow ?? ["inspect", "watch"])] };
    return this.call({ op: "facade_mint", actor, jobs: grant, resources, expires_ms: expiresMs }, options);
  }

  /** Revokes a facade token. */
  facadeRevoke(tokenId: string, options?: CallOptions): Promise<Revoked> {
    return this.call({ op: "facade_revoke", token_id: tokenId }, options);
  }

  /** Sends one facade message to `authority` through the node and reads the authority's answer. */
  async facadeCall(authority: NodeId, message: ClientMessage, options?: CallOptions): Promise<FacadeAnswer> {
    const reply = await this.call({ op: "facade_call", authority, message: writeClientMessage(message) }, options);
    return readAnswer(reply.message);
  }

  /**
   * Applies the fork rule of ADR 0003 to a job frozen after a fork: takes the
   * peer's chain when it wins, or lifts the freeze when the chains no longer fork.
   */
  jobRepair(job: JobId, options?: CallOptions): Promise<Repaired> {
    return this.call({ op: "job_repair", job }, options);
  }

  /**
   * Captures an orphan workspace of the job, the one at its root or the
   * set-aside one at `path`, into a pinned snapshot that is not the job's head.
   */
  jobExport(
    job: JobId,
    options: CallOptions & { readonly path?: SystemPath; readonly env?: ClientEnv } = {},
  ): Promise<Exported> {
    return this.call({ op: "job_export", job, path: options.path, env: options.env }, options);
  }

  /**
   * Writes the job's latest snapshot as a Portable Session Format container
   * at `dir`, which must not exist (ADR 0029); read it with `readContainer`.
   */
  jobExportPsf(job: JobId, dir: SystemPath, options?: CallOptions): Promise<PsfExported> {
    return this.call({ op: "job_export_psf", job, dir }, options);
  }

  /**
   * Reports what crashed or ended work left on the node, and removes it when
   * `remove` is set; a provider resource only through `worker`, each with its
   * own approval from `approvals`, given for this call alone (ADR 0030).
   */
  gc(
    options: CallOptions & {
      readonly remove?: boolean;
      readonly approvals?: readonly GcApproval[];
      readonly worker?: GcWorker;
    } = {},
  ): Promise<GcReport> {
    return this.call(
      {
        op: "gc",
        remove: options.remove ?? false,
        approvals: options.approvals?.length ? [...options.approvals] : undefined,
        worker: options.worker,
      },
      options,
    );
  }

  /**
   * The whole managed state of `job`, or of one of its attempts (ADR 0031);
   * the schema is in docs/observability.md.
   */
  inspect(job: JobId, attempt?: AttemptId, options?: CallOptions): Promise<InspectReport> {
    return this.call({ op: "inspect", job, attempt }, options);
  }

  /**
   * One page of the audit rows made in `[sinceMs, untilMs)`, after the
   * cursor `after` of the page before (ADR 0031).
   */
  auditExport(
    window: { sinceMs?: number; untilMs?: number; after?: string } = {},
    options?: CallOptions,
  ): Promise<AuditPage> {
    return this.call(
      { op: "audit_export", since_ms: window.sinceMs, until_ms: window.untilMs, after: window.after },
      options,
    );
  }

  /**
   * Tells the node the planned harness runs as `launch.pid`, so it records
   * it and appends `Resumed`, with what the launch knows of it in `started`.
   */
  harnessStarted(launch: Launched, started: Started = {}, options?: CallOptions): Promise<Registered> {
    const { job, epoch, pid, harness } = launch;
    const { session, planned, version } = started;
    return this.call({ op: "harness_started", job, epoch, pid, harness, session, planned, version }, options);
  }

  /** Tells the node the running harness named `session`. */
  harnessSession(launch: Launched, session: SessionId, options?: CallOptions): Promise<SessionRecorded> {
    const { job, epoch, pid, harness } = launch;
    return this.call({ op: "harness_session", job, epoch, pid, harness, session }, options);
  }

  /** Tells the node the harness `pid` of `job` exited. */
  async harnessExited(job: JobId, pid: Pid, options?: CallOptions): Promise<void> {
    await this.call({ op: "harness_exited", job, pid }, options);
  }

  private async connect(): Promise<{ exchange: Exchange; welcome: Welcome }> {
    // Resolved once: the connect goes to the path the checks passed, even
    // if the working directory changes while they wait.
    const socket = resolve(this.socketPath);
    const exchange = openExchange(await dial(await trustedPath(socket), socket));
    try {
      let answer: HelloAnswer | null;
      try {
        await exchange.send(this.#hello);
        answer = await exchange.receive(HelloAnswer);
      } catch (error) {
        // An older node reads the hello as a postcard request it cannot
        // decode and closes, sometimes before it reads all of it.
        if (error instanceof FrameIoError) {
          throw new ClosedBeforeWelcomeError(this.socketPath, error);
        }
        throw error;
      }
      if (answer === null) {
        throw new ClosedBeforeWelcomeError(this.socketPath);
      }
      if (answer.type === "welcome" && answer.api === API_VERSION) {
        return { exchange, welcome: answer };
      }
      throw new IncompatibleError(API_VERSION, answer.api, answer.node_version);
    } catch (error) {
      exchange.close();
      throw error;
    }
  }
}

/** One connection's frames in both directions. */
type Exchange = {
  send(value: unknown): Promise<void>;
  /** The next frame parsed with `schema`, or `null` when the node closed between frames. */
  receive<T extends z.ZodType>(schema: T): Promise<z.output<T> | null>;
  close(): void;
};

/** Connects to `path`, reporting a failure as no daemon at `shown`, the socket as the caller named it. */
function dial(path: string, shown: string): Promise<Socket> {
  return new Promise((resolvePromise, reject) => {
    const socket = createConnection({ path });
    const failed = (error: Error): void => {
      socket.destroy();
      reject(new NoDaemonError(shown, error));
    };
    socket.once("error", failed);
    socket.once("connect", () => {
      socket.off("error", failed);
      resolvePromise(socket);
    });
  });
}

function openExchange(socket: Socket): Exchange {
  const decoder = createFrameDecoder();
  const frames: Uint8Array[] = [];
  // A failure waits behind the frames that arrived before it, so a caller
  // reads every event the node sent before the socket broke.
  let failure: FabricError | undefined;
  let ended = false;
  let wake: (() => void) | undefined;
  const notify = (): void => {
    const waiting = wake;
    wake = undefined;
    waiting?.();
  };

  socket.on("data", (chunk: Buffer) => {
    decoder.push(chunk);
    try {
      for (let frame = decoder.next(); frame !== undefined; frame = decoder.next()) {
        frames.push(frame);
      }
    } catch (error) {
      failure ??= error instanceof FabricError ? error : new FrameIoError(error);
      socket.destroy();
    }
    notify();
  });
  socket.on("error", (error) => {
    failure ??= new FrameIoError(error);
    notify();
  });
  socket.on("end", () => {
    ended = true;
    notify();
  });
  socket.on("close", () => {
    ended = true;
    notify();
  });

  return {
    send(value) {
      return new Promise((resolvePromise, reject) => {
        socket.write(encodeFrame(value), (error) => {
          if (error) {
            reject(new FrameIoError(error));
          } else {
            resolvePromise();
          }
        });
      });
    },
    async receive(schema) {
      for (;;) {
        const frame = frames.shift();
        if (frame !== undefined) {
          const parsed = schema.safeParse(decodeJson(frame));
          if (!parsed.success) {
            throw new MalformedError(parsed.error.message, parsed.error);
          }
          return parsed.data;
        }
        if (failure !== undefined) {
          throw failure;
        }
        if (ended) {
          if (decoder.buffered() > 0) {
            throw new FrameIoError(new Error("the connection closed inside a frame"));
          }
          return null;
        }
        await new Promise<void>((resolvePromise) => {
          wake = resolvePromise;
        });
      }
    },
    close() {
      socket.destroy();
    },
  };
}

/**
 * The path to dial for the absolute path `socket`, once the socket, its
 * directory and every directory above them passed their checks. The state
 * directory itself must not be a symlink, as the node requires of its own
 * (ADR 0016). A link above it, such as macOS's `/tmp`, is resolved once,
 * and every check after that is made on the resolved path, which is the
 * one returned: the directory, then the socket's name. The connect goes
 * through no symlink, so a link someone else may swap after the checks, or
 * that lives in a directory they may write, cannot send it elsewhere. A
 * missing directory is no daemon at `socket`, and nothing is dialed: a
 * directory missing now could be made, with a socket in it, by anyone who
 * may write its parent, as in `/tmp`, before the connect.
 */
async function trustedPath(socket: string): Promise<string> {
  const name = basename(socket);
  if (name === "") {
    throw new NoDaemonError(socket, new Error("the path names no socket file"));
  }
  const me = process.geteuid?.();
  if (me === undefined) {
    throw new UntrustedError(socket, "cannot be checked on this platform");
  }
  await checkPrivate(dirname(socket), socket, me);
  let dir: string;
  try {
    dir = await realpath(dirname(socket));
  } catch (error) {
    throw notFound(error, socket);
  }
  await checkPrivate(dir, socket, me);
  await checkAncestors(dir, socket, me);
  const path = join(dir, name);
  await checkPrivate(path, socket, me);
  return path;
}

/** Refuses `path` unless the user `me` owns it, it is not a symlink and, for a directory, no one else may enter it. */
async function checkPrivate(path: string, socket: string, me: number): Promise<void> {
  const stats = await lstatOrNoDaemon(path, socket);
  if (stats.uid !== me) {
    throw new UntrustedError(path, `belongs to user ${stats.uid}, not to you (${me})`);
  }
  if (stats.isSymbolicLink()) {
    throw new UntrustedError(path, "is a symlink");
  }
  if (stats.isDirectory() && (stats.mode & 0o077) !== 0) {
    throw new UntrustedError(
      path,
      `has mode ${(stats.mode & 0o777).toString(8)}, which lets others in; the state directory must be mode 0700`,
    );
  }
}

/**
 * Refuses `dir` unless every directory above it, up to `/`, is one only
 * the user `me` or root can change, as OpenSSH's StrictModes asks of the
 * directories above `authorized_keys`: owned by one of them, and not
 * writable by group or others unless it is sticky, as `/tmp` is. Whoever
 * may rename an entry of such a directory could put a directory of theirs
 * in its place between the checks and the connect. In a sticky directory
 * only an entry's owner may rename it, and the entry below is checked to
 * be this user's or root's.
 */
async function checkAncestors(dir: string, socket: string, me: number): Promise<void> {
  for (let child = dir, path = dirname(dir); path !== child; child = path, path = dirname(path)) {
    const stats = await lstatOrNoDaemon(path, socket);
    const refusal = ancestorRefusal(stats, me);
    if (refusal !== undefined) {
      throw new UntrustedError(path, refusal);
    }
  }
}

/** Why a directory above the socket with `stats` is not one only `me` or root can change, if it is not. */
function ancestorRefusal(stats: Stats, me: number): string | undefined {
  if (!stats.isDirectory()) {
    return "is above the socket and is not a directory";
  }
  if (stats.uid !== me && stats.uid !== 0) {
    return `is above the socket and belongs to user ${stats.uid}, not to you (${me}) or root`;
  }
  if ((stats.mode & 0o022) !== 0 && (stats.mode & 0o1000) === 0) {
    return (
      `is above the socket and has mode ${(stats.mode & 0o7777).toString(8)}, which lets others replace what is ` +
      "in it; it must not be writable by group or others unless it is sticky"
    );
  }
  return undefined;
}

async function lstatOrNoDaemon(path: string, socket: string): Promise<Stats> {
  try {
    return await lstat(path);
  } catch (error) {
    throw notFound(error, socket);
  }
}

/** A missing path as no daemon at `socket`, any other failure as a failed read. */
function notFound(error: unknown, socket: string): FabricError {
  return errorCode(error) === "ENOENT" ? new NoDaemonError(socket, error) : new FrameIoError(error);
}

function errorCode(error: unknown): string | undefined {
  return error instanceof Error && "code" in error && typeof error.code === "string" ? error.code : undefined;
}

/** A fresh operation key: a random UUID, which the key alphabet holds. */
export function newOperationKey(): OperationKey {
  return OperationKey.parse(randomUUID());
}
