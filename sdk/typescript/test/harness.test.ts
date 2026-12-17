import { expect, test } from "bun:test";
import { fabric, type SandboxProvider } from "../src/harness.ts";

type Session = { id: string; host: string };
function provider(name: string, options: Partial<SandboxProvider<Session>> = {}): SandboxProvider<Session> {
  return {
    name,
    capacity: 1,
    capabilities: [],
    costMicros: 0,
    async getSandboxSession({ sandboxId }) {
      return { id: sandboxId, host: name };
    },
    async release() {},
    async close() {},
    ...options,
  };
}

test("retain the only private slot for the constrained job and refuse unsupported work", async () => {
  const local = provider("local", { capabilities: ["private"] });
  const cloud = provider("cloud", { costMicros: 10 });
  const resolve = fabric({
    providers: [local, cloud],
    maxConcurrency: 2,
    budget: { usd: 0.01 },
    requirements: (id) => (id === "portable" ? [] : [id]),
  });
  const portable = resolve({ sandboxId: "portable" });
  const restricted = resolve({ sandboxId: "private" });
  expect((await restricted).host).toBe("local");
  expect((await portable).host).toBe("cloud");
  await expect(resolve({ sandboxId: "gpu" })).rejects.toThrow("compatible");
  expect(resolve.stats()).toEqual({ active: 2, queued: 0, reservedMicros: 10 });
  await resolve.close();
});

test("global limit applies even with spare provider capacity, close rejects queued and future lookups", async () => {
  const released: string[] = [];
  const local = provider("local", {
    capacity: 3,
    async release(id) {
      released.push(id);
    },
  });
  const resolve = fabric({ providers: [local], maxConcurrency: 1 });
  const first = resolve({ sandboxId: "a" });
  const second = resolve({ sandboxId: "b" });
  const third = resolve({ sandboxId: "c" });
  expect((await first).id).toBe("a");
  expect(resolve.stats().queued).toBe(2);
  await resolve.release("a");
  expect((await second).id).toBe("b");
  const cancelled = third.catch((error: unknown) => error);
  await resolve.close();
  expect(await cancelled).toBeInstanceOf(Error);
  expect(released).toEqual(["a", "b"]);
  await expect(resolve({ sandboxId: "d" })).rejects.toThrow("closed");
  expect(resolve.stats().active).toBe(0);
});

test("shared lookups reserve once and caller cancellation leaves a peer's session intact", async () => {
  let opens = 0;
  const cloud = provider("cloud", {
    costMicros: 250_000,
    async getSandboxSession({ sandboxId }) {
      opens++;
      return { id: sandboxId, host: "cloud" };
    },
  });
  const resolve = fabric({ providers: [cloud], maxConcurrency: 2, budget: { usd: 0.25 } });
  const abort = new AbortController();
  const first = resolve({ sandboxId: "same", abortSignal: abort.signal });
  const peer = resolve({ sandboxId: "same" });
  abort.abort(new Error("left"));
  await expect(first).rejects.toThrow("left");
  const live = await peer;
  expect(await resolve({ sandboxId: "same" })).toBe(live);
  await resolve.release("same");
  await expect(resolve({ sandboxId: "next" })).rejects.toThrow("budget");
  expect(resolve.stats().reservedMicros).toBe(250_000);
  expect(opens).toBe(1);
  await resolve.close();
});

test("an aborted last waiter leaves the queue without allocating", async () => {
  const resolve = fabric({ providers: [provider("local")], maxConcurrency: 2 });
  await resolve({ sandboxId: "first" });
  const abort = new AbortController();
  const waiting = resolve({ sandboxId: "next", abortSignal: abort.signal });
  expect(resolve.stats().queued).toBe(1);
  abort.abort(new Error("cancelled"));
  await expect(waiting).rejects.toThrow("cancelled");
  expect(resolve.stats().queued).toBe(0);
  await resolve.close();
});

test("a failed destroy neither frees capacity nor hands out the retiring session", async () => {
  let tries = 0;
  const local = provider("local", {
    async release() {
      if (++tries === 1) throw new Error("destroy failed");
    },
  });
  const resolve = fabric({ providers: [local], maxConcurrency: 2 });
  const old = await resolve({ sandboxId: "old" });
  await expect(resolve.release("old")).rejects.toThrow("destroy failed");
  expect(resolve.stats().active).toBe(1);
  await expect(resolve({ sandboxId: "old" })).rejects.toThrow();
  const pending = resolve({ sandboxId: "other" });
  expect(resolve.stats().queued).toBe(1);
  await resolve.release("old");
  expect((await pending).id).toBe("other");
  await resolve.release("other");
  expect(await resolve({ sandboxId: "old" })).not.toBe(old);
  await resolve.close();
});

test("no silent fallback or budget refund after an ambiguous create failure", async () => {
  const cloud = provider("cloud", {
    costMicros: 100,
    async getSandboxSession() {
      throw new Error("network failure");
    },
  });
  const fallback = provider("other", { costMicros: 100 });
  expect(() => fabric({ providers: [cloud], maxConcurrency: 1 })).toThrow("budget");
  const resolve = fabric({ providers: [cloud, fallback], maxConcurrency: 2, budget: { usd: 0.0001 } });
  await expect(resolve({ sandboxId: "test" })).rejects.toThrow("network failure");
  await expect(resolve({ sandboxId: "next" })).rejects.toThrow("budget");
  await resolve.close();
});

test("a policy change cannot reuse a previously admitted sandbox", async () => {
  let privateOnly = false;
  const resolve = fabric({
    providers: [provider("remote"), provider("private", { capabilities: ["private"] })],
    maxConcurrency: 2,
    requirements: () => (privateOnly ? ["private"] : []),
  });
  expect((await resolve({ sandboxId: "job" })).host).toBe("remote");
  privateOnly = true;
  await expect(resolve({ sandboxId: "job" })).rejects.toThrow("policy changed");
  await resolve.close();
});

test("close blocks admission even when teardown fails, then retries the failed slot", async () => {
  const released: string[] = [];
  const local = provider("local", {
    capacity: 2,
    async release(id) {
      const first = !released.includes(id);
      released.push(id);
      if (id === "a" && first) throw new Error("destroy failed");
    },
  });
  const resolve = fabric({ providers: [local], maxConcurrency: 2 });
  await Promise.all(["a", "b"].map((sandboxId) => resolve({ sandboxId })));
  await expect(resolve.close()).rejects.toThrow();
  expect(resolve.stats().active).toBe(1);
  await expect(resolve({ sandboxId: "c" })).rejects.toThrow("closed");
  await resolve.close();
  expect(released.sort()).toEqual(["a", "a", "b"]);
  expect(resolve.stats().active).toBe(0);
});

test("abort before provider invocation reserves nothing, even after dispatch", async () => {
  let opens = 0;
  const p = provider("paid", {
    costMicros: 249,
    async getSandboxSession({ sandboxId }) {
      opens++;
      return { id: sandboxId, host: "paid" };
    },
  });
  const resolve = fabric({ providers: [p], maxConcurrency: 1, budget: { usd: 0.000249 } });
  for (const immediate of [true, false]) {
    const ctrl = new AbortController();
    const result = resolve({ sandboxId: "cancel", abortSignal: ctrl.signal });
    if (immediate) ctrl.abort();
    else queueMicrotask(() => ctrl.abort());
    await expect(result).rejects.toThrow();
    expect(resolve.stats()).toEqual({ reservedMicros: 0, active: 0, queued: 0 });
    expect(opens).toBe(0);
  }
  await resolve({ sandboxId: "ok" });
  expect(resolve.stats().reservedMicros).toBe(249);
  await resolve.close();
});

test("policy is checked again before creation and delivery", async () => {
  for (const changeDuringCreate of [true, false]) {
    let revoked = false;
    let opens = 0;
    const resolve = fabric({
      providers: [
        provider("remote", {
          async getSandboxSession({ sandboxId }) {
            opens++;
            revoked = true;
            return { id: sandboxId, host: "remote" };
          },
        }),
      ],
      maxConcurrency: 1,
      requirements: () => (revoked ? ["private"] : []),
    });
    const pending = resolve({ sandboxId: "sensitive" });
    if (!changeDuringCreate) revoked = true;
    await expect(pending).rejects.toThrow("policy changed");
    expect(opens).toBe(Number(changeDuringCreate));
    expect(resolve.stats().active).toBe(0);
    await resolve.close();
  }
});

test("a pinned fast session cannot block a child indefinitely", async () => {
  const resolve = fabric({ providers: [provider("fast"), provider("slow")], maxConcurrency: 2, maxWaitMs: 10 });
  await Promise.all(["a", "b"].map((sandboxId) => resolve({ sandboxId })));
  await resolve.release("a");
  await Bun.sleep(20);
  await resolve.release("b");
  await resolve({ sandboxId: "parent" });
  const child = await resolve({ sandboxId: "child", abortSignal: AbortSignal.timeout(1000) });
  expect(child.host).toBe("slow");
  await resolve.close();
});

test("release and close wait for a late allocation before destroying it", async () => {
  for (const closing of [false, true]) {
    const opened = Promise.withResolvers<AbortSignal>();
    const late = Promise.withResolvers<void>();
    const events: string[] = [];
    const resolve = fabric({
      providers: [
        provider("remote", {
          async getSandboxSession({ sandboxId, abortSignal }) {
            opened.resolve(abortSignal!);
            await late.promise;
            events.push("allocated");
            return { id: sandboxId, host: "remote" };
          },
          async release() {
            events.push("released");
          },
          async close() {
            events.push("closed");
          },
        }),
      ],
      maxConcurrency: 1,
    });
    const lookup = resolve({ sandboxId: "pending" }).catch((error: unknown) => error);
    const signal = await opened.promise;
    const teardown = closing ? resolve.close() : resolve.release("pending");
    expect(signal.aborted).toBe(true);
    await Bun.sleep(0);
    expect(events).toEqual([]);
    expect(resolve.stats().active).toBe(1);
    late.resolve();
    await teardown;
    expect(await lookup).toBeInstanceOf(Error);
    expect(events).toEqual(closing ? ["allocated", "released", "closed"] : ["allocated", "released"]);
    expect(resolve.stats().active).toBe(0);
    if (!closing) await resolve.close();
  }
});

test("only the last departing waiter aborts a shared acquisition and cleans up a late success", async () => {
  const opened = Promise.withResolvers<AbortSignal>();
  const late = Promise.withResolvers<void>();
  let released = 0;
  const resolve = fabric({
    providers: [
      provider("remote", {
        async getSandboxSession({ sandboxId, abortSignal }) {
          opened.resolve(abortSignal!);
          await late.promise;
          return { id: sandboxId, host: "remote" };
        },
        async release() {
          released++;
        },
      }),
    ],
    maxConcurrency: 1,
  });
  const a = new AbortController();
  const b = new AbortController();
  const first = resolve({ sandboxId: "same", abortSignal: a.signal });
  const second = resolve({ sandboxId: "same", abortSignal: b.signal });
  const signal = await opened.promise;
  a.abort(new Error("first left"));
  await expect(first).rejects.toThrow("first left");
  expect(signal.aborted).toBe(false);
  b.abort(new Error("second left"));
  await Bun.sleep(0);
  expect(signal.aborted).toBe(true);
  expect(released).toBe(0);
  late.resolve();
  await expect(second).rejects.toThrow("second left");
  expect(released).toBe(1);
  expect(resolve.stats().active).toBe(0);
  await resolve.close();
});

test("ambiguous failure pins the ID and capacity until explicit reconciliation succeeds", async () => {
  let reconciled = false;
  const attempts: string[] = [];
  const resolve = fabric({
    providers: [
      provider("cloud", {
        costMicros: 100,
        async getSandboxSession({ sandboxId }) {
          attempts.push(sandboxId);
          if (!reconciled) throw new Error("lost reply");
          return { id: sandboxId, host: "cloud" };
        },
        async release() {
          if (!reconciled) throw new Error("unresolved");
        },
      }),
      provider("other", { costMicros: 200 }),
    ],
    maxConcurrency: 2,
    budget: { usd: 1 },
  });
  await expect(resolve({ sandboxId: "job" })).rejects.toThrow("lost reply");
  await expect(resolve({ sandboxId: "job" })).rejects.toThrow("unavailable");
  await expect(resolve.release("job")).rejects.toThrow("unresolved");
  await expect(resolve({ sandboxId: "job" })).rejects.toThrow("unavailable");
  expect(resolve.stats()).toEqual({ active: 1, queued: 0, reservedMicros: 100 });
  expect(attempts).toEqual(["job"]);
  reconciled = true;
  await resolve.release("job");
  expect((await resolve({ sandboxId: "job" })).host).toBe("cloud");
  expect(attempts).toEqual(["job", "job"]);
  expect(resolve.stats().reservedMicros).toBe(200);
  await resolve.close();
});
