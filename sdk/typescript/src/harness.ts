// Structural types keep the AI SDK and cloud clients out of the core client.
import { z } from "zod";
export { runRecoverable, type RecoveryAttempt } from "./recovery.ts";

type Session = { readonly id: string };
type Request = { sandboxId: string; abortSignal?: AbortSignal };
export interface SandboxProvider<T extends Session> {
  readonly name: string;
  readonly capacity: number;
  readonly capabilities: readonly string[];
  readonly costMicros: number;
  getSandboxSession(request: Request): Promise<T>;
  release(id: string): Promise<void>;
  close(): Promise<void>;
}
export interface HarnessOptions<T extends Session> {
  providers: readonly SandboxProvider<T>[];
  maxConcurrency: number;
  budget?: { usd: number };
  /** Optional upper bound for waiting for a faster busy slot. Defaults to zero. */
  maxWaitMs?: number;
  /** Trusted host policy. Throw to deny the ID. */
  requirements?: (id: string) => readonly string[];
}
export interface HarnessResolver<T extends Session> {
  (request: Request): Promise<T>;
  /** Also required after failed provider calls. Reconcile the prior attempt before reusing this ID. */
  release(id: string): Promise<void>;
  close(): Promise<void>;
  stats(): { reservedMicros: number; queued: number; active: number };
}

const key = z.string().regex(/^[a-zA-Z0-9][a-zA-Z0-9_.-]{0,127}$/);
const capabilities = z.array(z.string().regex(/^[a-zA-Z0-9][a-zA-Z0-9_.:-]{0,127}$/));
const positive = z.int().positive();
type Host<T extends Session> = {
  provider: SandboxProvider<T>;
  name: string;
  capacity: number;
  cost: number;
  tags: Set<string>;
  used: number;
  meanMs?: number;
};
type Entry<T extends Session> = {
  id: string;
  eligible: Host<T>[];
  waiters: number;
  ready: Promise<T>;
  resolve: (value: T) => void;
  reject: (error: unknown) => void;
  timer?: ReturnType<typeof setTimeout>;
  waited?: boolean;
  host?: Host<T>;
  owner?: AbortController;
  started?: number;
  releasing?: Promise<void>;
  delivered: boolean;
  retiring?: boolean;
};

/** One process, one trust domain. Release only when the last turn has finished. */
export function fabric<T extends Session>(options: HarnessOptions<T>): HarnessResolver<T> {
  const limit = positive.parse(options.maxConcurrency);
  const requirements = options.requirements;
  const hosts: Host<T>[] = options.providers.map((provider) => ({
    provider,
    name: key.parse(provider.name),
    cost: z.int().nonnegative().parse(provider.costMicros),
    capacity: positive.parse(provider.capacity),
    tags: new Set(capabilities.parse(provider.capabilities)),
    used: 0,
  }));
  if (!hosts.length || new Set(hosts.map((h) => h.name)).size !== hosts.length)
    throw new Error("Expected distinct providers");
  if (!options.budget && hosts.some((h) => h.cost)) throw new Error("Paid placements require a budget");
  const usd = z
    .number()
    .nonnegative()
    .parse(options.budget === undefined ? 0 : options.budget.usd);
  const nearest = Math.round(usd * 1e6);
  const budget = z
    .int()
    .nonnegative()
    .parse(nearest / 1e6 > usd ? nearest - 1 : nearest);
  const maxWaitMs = z
    .int()
    .nonnegative()
    .max(60_000)
    .parse(options.maxWaitMs ?? 0);
  function candidates(id: string) {
    const needs = capabilities.parse(requirements ? requirements(id) : []);
    return hosts.filter((h) => needs.every((tag) => h.tags.has(tag)));
  }
  function checkPolicy(e: Entry<T>, current = candidates(e.id)) {
    if (e.eligible.length !== current.length || e.eligible.some((h, i) => h !== current[i]))
      throw new Error("Placement policy changed");
  }
  const entries = new Map<string, Entry<T>>();
  const queue = new Set<Entry<T>>();
  let reserved = 0,
    active = 0,
    closed = false,
    scheduled = false;
  function wake() {
    if (closed || scheduled) return;
    scheduled = true;
    queueMicrotask(dispatch);
  }
  function forget(e: Entry<T>) {
    if (entries.get(e.id) !== e) return;
    if (e.host) {
      e.host.used--;
      active--;
    }
    clearTimeout(e.timer);
    queue.delete(e);
    entries.delete(e.id);
    wake();
  }
  function dispatch() {
    scheduled = false;
    if (closed) return;
    // Prefer constrained jobs. Within a class, preserve insertion order.
    const pending = [...queue].sort((a, b) => a.eligible.length - b.eligible.length);
    for (const e of pending) {
      if (active >= limit) break;
      if (!queue.has(e)) continue;
      const affordable = e.eligible.filter((h) => h.cost <= budget - reserved);
      if (!affordable.length) {
        forget(e);
        e.reject(new Error("Placement budget exhausted"));
        continue;
      }
      const host = affordable
        .filter((h) => h.used < h.capacity)
        .sort((a, b) => a.cost - b.cost || (a.meanMs ?? 0) - (b.meanMs ?? 0))[0];
      if (!host) continue;
      // Avoid a slow spill at the tail. Wait only for a busy, eligible
      // faster host. A release always wakes the queue.
      if (
        maxWaitMs &&
        !e.waited &&
        host.meanMs !== undefined &&
        affordable.some(
          (h) =>
            h.used === h.capacity &&
            h.meanMs !== undefined &&
            h.meanMs * (1 + Math.ceil(queue.size / h.capacity)) < host.meanMs!,
        )
      ) {
        e.timer ??= setTimeout(() => {
          e.waited = true;
          wake();
        }, maxWaitMs);
        continue;
      }
      clearTimeout(e.timer);
      queue.delete(e);
      e.host = host;
      host.used++;
      active++;
      reserved += host.cost;
      const start = performance.now();
      // The reservation survives ambiguous failures. Never retry on a
      // different provider without explicit reconciliation by the owner.
      void Promise.resolve()
        .then(async () => {
          try {
            checkPolicy(e);
            if (closed || e.retiring || !e.waiters) throw new Error("Placement cancelled");
          } catch (error) {
            reserved -= host.cost;
            forget(e);
            throw error;
          }
          e.owner = new AbortController();
          const session = await host.provider.getSandboxSession({
            sandboxId: e.id,
            abortSignal: e.owner.signal,
          });
          if (session.id !== e.id) throw new Error("Provider returned a different sandbox");
          e.started = start;
          e.resolve(session);
        })
        .catch((error) => {
          // The provider may already own a resource. Keep this slot pinned
          // until release or close confirms reconciliation for the same ID.
          e.retiring = true;
          e.reject(error);
        });
    }
  }
  async function release(id: string): Promise<void> {
    const e = entries.get(id);
    if (!e) return;
    if (!e.host) {
      forget(e);
      e.reject(new Error("Queued placement cancelled"));
      return;
    }
    const host = e.host;
    e.retiring = true;
    e.releasing ??= Promise.resolve()
      .then(async () => {
        // A provider may ignore cancellation and finish allocating. Wait for
        // that outcome before cleanup so a late result cannot escape release.
        await e.ready.catch(() => {});
        if (e.owner) await host.provider.release(id);
        if (e.started !== undefined) {
          const elapsed = performance.now() - e.started;
          host.meanMs = host.meanMs === undefined ? elapsed : (host.meanMs + elapsed) / 2;
        }
        forget(e);
      })
      .catch((error) => {
        delete e.releasing;
        throw error;
      });
    e.owner?.abort();
    return e.releasing;
  }
  async function resolve({ sandboxId, abortSignal }: Request): Promise<T> {
    abortSignal?.throwIfAborted();
    if (closed) throw new Error("Resolver closed");
    const id = key.parse(sandboxId);
    const eligible = candidates(id);
    if (!eligible.length) throw new Error("No compatible provider");
    let e = entries.get(id);
    if (!e) {
      let done!: (session: T) => void;
      let fail!: (error: unknown) => void;
      const ready = new Promise<T>((res, rej) => {
        done = res;
        fail = rej;
      });
      e = { id, eligible, ready, resolve: done, reject: fail, waiters: 0, delivered: false };
      entries.set(id, e);
      queue.add(e);
      wake();
    }
    if (e.retiring) throw new Error("Session unavailable");
    checkPolicy(e, eligible);
    e.waiters++;
    let counted = true;
    const detach = () => {
      if (counted) {
        e.waiters--;
        counted = false;
      }
      if (!e.waiters && queue.has(e)) {
        forget(e);
        e.reject(new Error("Queued request abandoned"));
      }
    };
    let abort: (() => void) | undefined;
    try {
      const session = abortSignal
        ? await Promise.race([
            e.ready,
            new Promise<never>((_, reject) => {
              abort = () => {
                reject(abortSignal.reason);
                detach();
              };
              abortSignal.addEventListener("abort", abort, { once: true });
              if (abortSignal.aborted) abort();
            }),
          ])
        : await e.ready;
      abortSignal?.throwIfAborted();
      if (closed || e.retiring || entries.get(id) !== e || session.id !== id)
        throw new Error("Session unavailable");
      checkPolicy(e);
      e.delivered = true;
      return session;
    } finally {
      if (abort) abortSignal?.removeEventListener("abort", abort);
      detach();
      if (e.waiters === 0 && !e.delivered && !e.retiring && entries.get(id) === e) {
        e.retiring = true;
        e.owner?.abort();
        // A cancelled waiter no longer owns a successful late result. An
        // ambiguous failure still needs explicit reconciliation by the host.
        await e.ready.then(
          () => (entries.get(id) === e ? release(id) : undefined),
          () => {},
        );
      }
    }
  }
  async function close() {
    closed = true;
    const results = await Promise.allSettled([...entries.keys()].map(release));
    const failures = results.filter((r) => r.status === "rejected");
    if (failures.length)
      throw new AggregateError(
        failures.map((f) => f.reason),
        "Retry resolver cleanup",
      );
    await Promise.all(hosts.map((h) => h.provider.close()));
  }
  return Object.assign(resolve, {
    release,
    close,
    stats: () => ({ reservedMicros: reserved, queued: queue.size, active }),
  });
}
