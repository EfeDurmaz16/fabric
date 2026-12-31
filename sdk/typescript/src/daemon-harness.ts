// One trusted host owns the broker and the provider clients. No executable
// text, credentials, or user sandbox IDs go into the managed job.
import { runBatch, type BatchOptions, type BatchReceipt } from "./daemon-batch.ts";
export type { BatchOptions, BatchReceipt } from "./daemon-batch.ts";
export { SpillHistory } from "./spill.ts";
import { randomUUID } from "node:crypto";
import type { FabricClient } from "./client.ts";
import { JobId, NodeId, OperationKey, ProgramName } from "./schema.ts";
import { fabric, type HarnessResolver, type SandboxProvider } from "./harness.ts";

type Session = { readonly id: string };
type Runner<T extends Session> = { node: NodeId; provider: SandboxProvider<T> };
type Lease = {
  key: string;
  id: string;
  pin: NodeId | null;
  submitted: Promise<JobId>;
  grant: ReturnType<typeof deferred<NodeId>>;
  held: ReturnType<typeof deferred<void>>;
  claimed: boolean;
  lost: AbortController;
  acquired: boolean;
  selected?: NodeId;
  failed: boolean;
};
function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (cause: unknown) => void;
  const promise = new Promise<T>((yes, no) => {
    resolve = yes;
    reject = no;
  });
  return { promise, resolve, reject };
}

export interface DaemonHarnessOptions<T extends Session> {
  client: Pick<FabricClient, "managedSubmit" | "managedInspect" | "managedCancel">;
  runners: readonly Runner<T>[];
  /** Only allow matches to every runner or a unique node pin. */
  requirements?: (id: string) => readonly string[];
  timeoutMs?: number;
}
export interface DaemonResolver<T extends Session> extends HarnessResolver<T> {
  /** Accept one trusted per-runner callback and hold its grant until release. */
  claim(node: NodeId, key: string, signal: AbortSignal): Promise<void>;
  assignment(id: string): { job: JobId; node: NodeId } | undefined;
  fail(id: string): Promise<void>;
  /** Share each verified slot across a bounded set of trusted, local-compatible checks. */
  runBatch(batch: BatchOptions<T>): Promise<BatchReceipt[]>;
}

/** Rust owns dispatch and slot accounting. Only preallocated capacity is supported. */
export function daemonFabric<T extends Session>(options: DaemonHarnessOptions<T>): DaemonResolver<T> {
  const { client, requirements, timeoutMs = 30000 } = options;
  const runners = new Map(options.runners.map(({ node, provider }) => [NodeId.parse(node), provider]));
  if (
    !runners.size ||
    runners.size !== options.runners.length ||
    new Set(runners.values()).size !== runners.size ||
    !Number.isSafeInteger(timeoutMs) ||
    timeoutMs < 1 ||
    timeoutMs > 600000
  )
    throw new Error("Expected distinct registered runners and a bounded timeout");
  for (const p of runners.values()) if (p.costMicros !== 0) throw new Error("Expected preallocated capacity");
  const byKey = new Map<string, Lease>();
  const leases = new Map<string, Lease>();
  const assigned = new Map<string, { job: JobId; node: NodeId }>();
  const program = ProgramName.parse("fabric-lease");
  const pins = new Map<string, NodeId | null>();
  function policy(id: string) {
    return pins.has(id) ? pins.get(id)! : checkPolicy(id);
  }
  function checkPolicy(id: string) {
    const tags = requirements ? requirements(id) : [];
    if (!Array.isArray(tags) || Array.from(tags).some((t) => typeof t !== "string"))
      throw new Error("Invalid requirements");
    const eligible = [...runners].filter(([, p]) => tags.every((tag) => p.capabilities.includes(tag)));
    if (eligible.length === 1) return eligible[0]![0];
    if (eligible.length !== runners.size) throw new Error("Policy cannot be expressed by a single daemon pin");
    return null;
  }
  const submit = async (key: string, pin: NodeId | null) => {
    const reply = await client.managedSubmit(OperationKey.parse(key), {
      goal: key,
      source: { kind: "empty" },
      acceptance: [],
      harness: { kind: "acp", program, args: [] },
      policy: { pin },
    });
    if (reply.job.goal !== key) throw new Error("Mismatched grant request");
    return reply.job.job;
  };
  async function claim(node: NodeId, key: string, signal: AbortSignal) {
    const lease = byKey.get(key);
    if (!lease || !runners.has(node) || lease.claimed || (lease.pin && lease.pin !== node))
      throw new Error("Unexpected runner");
    lease.claimed = true;
    const lost = () => {
      lease.lost.abort(new Error("Runner disconnected"));
      lease.grant.reject(new Error("Runner disconnected"));
    };
    signal.addEventListener("abort", lost, { once: true });
    try {
      const job = await lease.submitted;
      const record = await client.managedInspect(job);
      const attempt = record.job.attempts.at(-1);
      signal.throwIfAborted();
      if (
        byKey.get(key) !== lease ||
        record.job.job !== job ||
        record.job.goal !== key ||
        record.job.state !== "active" ||
        record.job.attempts.length !== 1 ||
        !attempt ||
        attempt.task !== record.job.primary_task ||
        attempt.generation !== record.job.generation ||
        record.placements.at(-1)?.chosen !== node ||
        attempt.assigned_runner !== node ||
        !["running", "granted"].includes(attempt.status) ||
        policy(lease.id) !== lease.pin
      )
        throw new Error("Unverified daemon placement");
      lease.grant.resolve(node);
      await lease.held.promise;
      if (lease.failed || lease.lost.signal.aborted) throw new Error("Lease failed");
    } catch (error) {
      lease.grant.reject(error);
      throw error;
    } finally {
      signal.removeEventListener("abort", lost);
    }
  }
  // Use the SDK's existing single-ID coalescing and cleanup. There is one
  // bridge and no TypeScript provider choice or capacity queue here.
  const bridge: SandboxProvider<T> = {
    name: "daemon",
    capacity: Number.MAX_SAFE_INTEGER,
    capabilities: [],
    costMicros: 0,
    async getSandboxSession({ sandboxId: id, abortSignal }) {
      const pin = policy(id);
      const key = randomUUID();
      const lease: Lease = {
        id,
        key,
        pin,
        submitted: submit(key, pin),
        grant: deferred(),
        held: deferred(),
        claimed: false,
        lost: new AbortController(),
        acquired: false,
        failed: false,
      };
      leases.set(id, lease);
      byKey.set(key, lease);
      const timeout = AbortSignal.timeout(timeoutMs);
      const signal = abortSignal ? AbortSignal.any([timeout, abortSignal]) : timeout;
      const abort = () => lease.grant.reject(signal.reason);
      signal.addEventListener("abort", abort, { once: true });
      if (signal.aborted) abort();
      try {
        const [job, node] = await Promise.all([lease.submitted, lease.grant.promise]);
        signal.throwIfAborted();
        if (lease.lost.signal.aborted || policy(id) !== pin) throw new Error("Invalid placement");
        lease.selected = node;
        const session = await runners.get(node)!.getSandboxSession({ sandboxId: id, abortSignal: signal });
        signal.throwIfAborted();
        if (lease.lost.signal.aborted || policy(id) !== pin || session.id !== id) throw new Error("Stale session");
        lease.acquired = true;
        assigned.set(id, { job, node });
        return session;
      } catch (error) {
        lease.failed = true;
        throw error;
      } finally {
        signal.removeEventListener("abort", abort);
      }
    },
    async release(id) {
      const lease = leases.get(id);
      if (!lease) return;
      if (lease.selected) await runners.get(lease.selected)!.release(id);
      byKey.delete(lease.key);
      assigned.delete(id);
      lease.held.resolve();
      if (!lease.acquired || lease.lost.signal.aborted) {
        // Replay a lost submit response with the original operation key.
        const job = await lease.submitted.catch(() => submit(lease.key, lease.pin));
        await client.managedCancel(job, "Session abandoned");
      }
      leases.delete(id);
    },
    async close() {
      await Promise.all([...runners.values()].map((p) => p.close()));
    },
  };
  const resolve = fabric({
    providers: [bridge],
    maxConcurrency: Number.MAX_SAFE_INTEGER,
    requirements(id) {
      const lease = leases.get(id);
      if (lease && (lease.lost.signal.aborted || lease.failed || policy(id) !== lease.pin))
        throw new Error("Unavailable daemon lease");
      return [];
    },
  });
  const stats = resolve.stats;
  const daemon: DaemonResolver<T> = Object.assign(resolve, {
    // A bridge call can still be waiting in the daemon queue.
    stats() {
      const { active, queued, reservedMicros } = stats();
      return { active: assigned.size, queued: queued + active - assigned.size, reservedMicros };
    },
    claim,
    runBatch: (batch: BatchOptions<T>) =>
      runBatch(batch, runners, daemon, checkPolicy, pins, id => leases.get(id)!.lost.signal),
    assignment: (id: string) => assigned.get(id),
    async fail(id: string) {
      const lease = leases.get(id);
      if (lease) lease.failed = true;
      await resolve.release(id);
    },
  });
  // Batch handles are internal. An ordinary caller must not be able to
  // coalesce with a lane or retire its slot while a check is still running.
  const stopping = new AbortController();
  const pending = new Set<Promise<BatchReceipt[]>>();
  const assertExternal = (id: string) => {
    if (pins.has(id)) throw new Error("Batch owns this slot");
  };
  return Object.assign(
    async (request: Parameters<HarnessResolver<T>>[0]) => {
      stopping.signal.throwIfAborted();
      assertExternal(request.sandboxId);
      return daemon(request);
    },
    daemon,
    {
      async release(id: string) { assertExternal(id); await daemon.release(id); },
      async fail(id: string) { assertExternal(id); await daemon.fail(id); },
      async runBatch(batch: BatchOptions<T>) {
        const signal = batch.signal ? AbortSignal.any([batch.signal, stopping.signal]) : stopping.signal;
        signal.throwIfAborted();
        const task = daemon.runBatch({ ...batch, signal });
        pending.add(task);
        try { return await task; } finally { pending.delete(task); }
      },
      async close() {
        stopping.abort();
        await Promise.allSettled(pending);
        await daemon.close();
      },
    },
  );
}
