import { randomUUID } from "node:crypto";
import { z } from "zod";
import type { DaemonResolver } from "./daemon-harness.ts";
import type { SandboxProvider } from "./harness.ts";
import type { NodeId, JobId } from "./schema.ts";
import type { SpillHistory } from "./spill.ts";

type Session = { readonly id: string };
type Grant = { job: JobId; node: NodeId };
export interface BatchOptions<T extends Session> {
  /** Distinct trusted checks from one isolation domain. All must be safe locally. */
  ids: readonly string[];
  local: NodeId;
  /** Leave unset to drain each granted slot without a tail cutoff. */
  history?: SpillHistory;
  signal?: AbortSignal;
  /** Return only after verifying the result. The session ID belongs to the lane. */
  execute(id: string, session: T, signal: AbortSignal): Promise<void>;
}
export type BatchReceipt = Grant & { checks: string[]; declined: boolean };

const idsSchema = z.array(z.string().regex(/^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}$/)).min(1).max(1024);

/** One ACP grant per lane. Each lane consumes its compatible queue serially. */
export async function runBatch<T extends Session>(
  batch: BatchOptions<T>,
  runners: ReadonlyMap<NodeId, SandboxProvider<T>>,
  resolver: DaemonResolver<T>,
  policy: (id: string) => NodeId | null,
  pins: Map<string, NodeId | null>,
  guard: (id: string) => AbortSignal,
): Promise<BatchReceipt[]> {
  const { local, history, execute } = batch;
  const home = runners.get(local);
  const names = new Set([...runners.values()].map(p => p.name));
  if (!home || names.size !== runners.size) throw new Error("Expected a local runner and unique names");
  const ids = idsSchema.parse(batch.ids);
  if (new Set(ids).size !== ids.length) throw new Error("Duplicate check ID");
  const queue = ids.map(id => ({ id, pin: policy(id) }));
  if (queue.some(check => check.pin !== null && check.pin !== local))
    throw new Error("All checks must be eligible locally");
  const localSlots = home.capacity;
  const localName = home.name;
  let capacity = 0;
  for (const provider of runners.values()) {
    if (!Number.isSafeInteger(provider.capacity) || provider.capacity < 1) throw new Error("Invalid slot count");
    capacity += provider.capacity;
  }
  const constrained = queue.filter(check => check.pin !== null).length;
  // Even when all checks can run remotely, keep a local consumer for
  // work declined by a remote lane. Never rely on a remote fallback.
  const pinned = Math.max(history ? 1 : 0, Math.min(localSlots, constrained));
  const count = Math.min(capacity, ids.length - Math.max(0, constrained - pinned));
  const stop = new AbortController();
  const signal = batch.signal ? AbortSignal.any([batch.signal, stop.signal]) : stop.signal;
  signal.throwIfAborted();
  const grants = new Set<JobId>();

  async function drain(pin: NodeId | null): Promise<BatchReceipt> {
    const sandboxId = randomUUID();
    pins.set(sandboxId, pin);
    try {
      const session = await resolver({ sandboxId, abortSignal: signal });
      const grant = resolver.assignment(sandboxId);
      if (!grant || grants.has(grant.job)) throw new Error("Missing or repeated grant");
      grants.add(grant.job);
      const provider = runners.get(grant.node)!;
      const live = AbortSignal.any([signal, guard(sandboxId)]);
      const checks: string[] = [];
      let declined = false;
      for (;;) {
        live.throwIfAborted();
        const index = queue.findIndex(check => check.pin === null || check.pin === grant.node);
        if (index < 0) break;
        if (history && grant.node !== local && !history.allow({
          runner: provider.name, local: localName, localSlots, pending: queue.length,
        })) {
          declined = true;
          break;
        }
        const check = queue.splice(index, 1)[0]!;
        if (policy(check.id) !== check.pin) throw new Error("Check policy changed");
        const before = performance.now();
        await execute(check.id, session, live);
        live.throwIfAborted();
        if (policy(check.id) !== check.pin) throw new Error("Check policy changed");
        history?.observe(provider.name, Math.max(0.001, performance.now() - before));
        checks.push(check.id);
      }
      await resolver.release(sandboxId);
      live.throwIfAborted();
      return { ...grant, checks, declined };
    } catch (error) {
      stop.abort(error);
      await resolver.fail(sandboxId);
      throw error;
    } finally {
      pins.delete(sandboxId);
    }
  }

  // Never let a late cancellation or failed sibling race provider cleanup.
  const results = await Promise.allSettled(Array.from({ length: count }, (_, i) => drain(i < pinned ? local : null)));
  const failures = results.filter(result => result.status === "rejected");
  if (failures.length) throw new AggregateError(failures.map(f => f.reason), "Batch lease failed");
  signal.throwIfAborted();
  if (queue.length) throw new Error("Missing eligible slot");
  return results.flatMap(result => result.status === "fulfilled" ? [result.value] : []);
}
