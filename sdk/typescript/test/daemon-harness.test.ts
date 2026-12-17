import { expect, test } from "bun:test";
import { daemonFabric, SpillHistory, type DaemonHarnessOptions } from "../src/daemon-harness.ts";
import type { SandboxProvider } from "../src/harness.ts";
import { JobId, NodeId, type ManagedInspection, type ManagedOperation } from "../src/schema.ts";

const local = NodeId.parse("fab1" + "a".repeat(52));
const remote = NodeId.parse("fab1" + "b".repeat(51) + "q");
const other = NodeId.parse("fab1" + "c".repeat(51) + "q");
const job = JobId.parse("01JABCDEFGHJKMNPQRSTVWXYZ0");
const sandboxId = "customer-id";
type Session = { id: string; runner: NodeId };
function fixture() {
  const opened: NodeId[] = [];
  const released: string[] = [];
  const cancelled: JobId[] = [];
  const attempts: string[] = [];
  const pins: (NodeId | null)[] = [];
  const submitted = Promise.withResolvers<string>();
  const state = {
    jobState: "active",
    task: "01JABCDEFGHJKMNPQRSTVWXYZ1",
    generation: "1",
    chosen: local,
    assigned: local,
    status: "granted",
    privateOnly: false,
    loseReply: false,
  };
  function provider(node: NodeId, capabilities: string[]): SandboxProvider<Session> {
    return {
      name: node,
      capacity: 1,
      capabilities,
      costMicros: 0,
      async getSandboxSession({ sandboxId }) {
        opened.push(node);
        return { id: sandboxId, runner: node };
      },
      async release(id) {
        released.push(id);
      },
      async close() {},
    };
  }
  const runners = [
    { node: local, provider: provider(local, ["private", "cpu"]) },
    { node: remote, provider: provider(remote, ["cpu"]) },
  ];
  // Return only the fields consumed by the bridge. Wire parsing is tested in the client suite.
  const client: DaemonHarnessOptions<Session>["client"] = {
    async managedSubmit(key, request) {
      attempts.push(key);
      pins.push(request.policy?.pin ?? null);
      expect(request.goal).toBe(key);
      expect(JSON.stringify(request)).not.toContain(sandboxId);
      submitted.resolve(key);
      if (state.loseReply && attempts.length === 1) throw new Error("Lost response");
      return { job: { job, goal: String(key) } } as ManagedOperation;
    },
    async managedInspect(id) {
      expect(id).toBe(job);
      return {
        job: {
          job,
          goal: attempts[0],
          state: state.jobState,
          generation: "1",
          primary_task: "01JABCDEFGHJKMNPQRSTVWXYZ1",
          attempts: [
            {
              task: state.task,
              generation: state.generation,
              assigned_runner: state.assigned,
              status: state.status,
            },
          ],
        },
        placements: [{ chosen: state.chosen }],
      } as ManagedInspection;
    },
    async managedCancel(id) {
      cancelled.push(id);
      return { job: { job: id } } as ManagedOperation;
    },
  };
  const options = { runners, client, requirements: () => (state.privateOnly ? ["private"] : []) };
  return { options, state, submitted: submitted.promise, opened, released, cancelled, attempts, pins, provider };
}

test("reject unsupported runner configurations or unexpressible policies before admission", async () => {
  const f = fixture();
  const [a, b] = f.options.runners;
  if (!a || !b) throw new Error("Missing fixture runners");
  for (const runners of [
    [],
    [a, a],
    [a, { ...b, provider: a.provider }],
    [{ ...a, provider: { ...a.provider, costMicros: 1 } }],
  ]) {
    expect(() => daemonFabric({ ...f.options, runners })).toThrow();
  }
  const runners = [a, b, { node: other, provider: f.provider(other, []) }];
  for (const required of ["gpu", "cpu"]) {
    const resolve = daemonFabric({ ...f.options, runners, requirements: () => [required] });
    await expect(resolve({ sandboxId })).rejects.toThrow();
    await resolve.close();
  }
  expect(f.attempts).toEqual([]);
});

test("only a matching claim opens one shared session and release ends the grant", async () => {
  const f = fixture();
  f.state.privateOnly = true;
  const resolve = daemonFabric(f.options);
  const pending = Promise.all([resolve({ sandboxId }), resolve({ sandboxId })]);
  const key = await f.submitted;
  const signal = new AbortController().signal;
  for (const [node, goal] of [
    [remote, key],
    [other, key],
    [local, "unknown"],
  ] as const)
    await expect(resolve.claim(node, goal, signal)).rejects.toThrow();
  expect(f.opened).toEqual([]);
  let done = false;
  const claim = resolve.claim(local, key, signal).then(() => {
    done = true;
  });
  await expect(resolve.claim(local, key, signal)).rejects.toThrow();
  const [a, b] = await pending;
  expect(a).toBe(b);
  expect(f.attempts).toEqual([key]);
  expect(f.pins).toEqual([local]);
  expect(f.opened).toEqual([local]);
  expect(resolve.stats()).toEqual({ active: 1, queued: 0, reservedMicros: 0 });
  expect(resolve.assignment(sandboxId)).toEqual({ job, node: local });
  expect(done).toBe(false);
  await Promise.all([resolve.release(sandboxId), resolve.release(sandboxId), claim]);
  expect(resolve.assignment(sandboxId)).toBeUndefined();
  expect(f.released).toEqual([sandboxId]);
  expect(f.cancelled).toEqual([]);
  await expect(resolve.claim(local, key, signal)).rejects.toThrow();
  await resolve.close();
});

test("reject inconsistent journal placements, stale attempts and changed requirements", async () => {
  for (const override of [
    { chosen: remote },
    { assigned: remote },
    { status: "succeeded" },
    { jobState: "cancelled" },
    { task: "01JABCDEFGHJKMNPQRSTVWXYZ2" },
    { generation: "0" },
    { privateOnly: true },
  ]) {
    const f = fixture();
    const resolve = daemonFabric(f.options);
    const pending = resolve({ sandboxId });
    const key = await f.submitted;
    Object.assign(f.state, override);
    const claim = resolve.claim(local, key, new AbortController().signal).then(
      () => true,
      () => false,
    );
    await expect(pending).rejects.toThrow();
    expect(await claim).toBe(false);
    expect(f.opened).toEqual([]);
    await resolve.close();
    expect(f.cancelled).toEqual([job]);
  }
});

test("abort before a grant cancels the submitted job and blocks late claims", async () => {
  const f = fixture();
  const resolve = daemonFabric(f.options);
  const ctrl = new AbortController();
  const pending = resolve({ sandboxId, abortSignal: ctrl.signal });
  const key = await f.submitted;
  ctrl.abort();
  await expect(pending).rejects.toThrow();
  await resolve.release(sandboxId);
  await expect(resolve.claim(local, key, new AbortController().signal)).rejects.toThrow();
  await resolve.close();
  expect(f.cancelled).toEqual([job]);
  expect(f.opened).toEqual([]);
});

test("reconcile a lost submit with the same operation key before cancellation", async () => {
  const f = fixture();
  f.state.loseReply = true;
  const resolve = daemonFabric(f.options);
  await expect(resolve({ sandboxId })).rejects.toThrow("Lost response");
  await resolve.close();
  expect(f.attempts).toEqual([await f.submitted, await f.submitted]);
  expect(f.cancelled).toEqual([job]);
});

test("a disconnected runner cannot deliver an old sandbox on another lookup", async () => {
  const f = fixture();
  f.state.chosen = f.state.assigned = remote;
  f.state.status = "running";
  const resolve = daemonFabric(f.options);
  const ctrl = new AbortController();
  const pending = resolve({ sandboxId });
  const claimed = resolve.claim(remote, await f.submitted, ctrl.signal).then(
    () => true,
    () => false,
  );
  expect((await pending).runner).toBe(remote);
  ctrl.abort();
  await expect(resolve({ sandboxId })).rejects.toThrow();
  await resolve.close();
  expect(await claimed).toBe(false);
  expect(f.released).toEqual([sandboxId]);
  expect(f.cancelled).toEqual([job]);
});

test("a failed check releases its provider and rejects the pending runner claim", async () => {
  const f = fixture();
  const resolve = daemonFabric(f.options);
  const pending = resolve({ sandboxId });
  const claimed = resolve.claim(local, await f.submitted, new AbortController().signal).then(
    () => true,
    () => false,
  );
  await pending;
  await resolve.fail(sandboxId);
  expect(await claimed).toBe(false);
  expect(resolve.assignment(sandboxId)).toBeUndefined();
  await resolve.close();
  expect(f.released).toEqual([sandboxId]);
});

test("one verified local grant drains several checks in order and releases the session once", async () => {
  const f = fixture();
  f.state.privateOnly = true;
  const resolve = daemonFabric(f.options);
  const ids = ["syntax", "types", "unit"];
  const started: string[] = [];
  const sessions = new Set<Session>();
  const pending = resolve.runBatch({
    ids, local,
    async execute(id, session) {
      expect(resolve.assignment(session.id)).toEqual({ job, node: local });
      expect(f.released).toHaveLength(0);
      sessions.add(session);
      started.push(id);
    },
  });
  const key = await f.submitted;
  await expect(resolve.claim(remote, key, new AbortController().signal)).rejects.toThrow();
  expect(started).toEqual([]);
  const claim = resolve.claim(local, key, new AbortController().signal);
  expect(await pending).toEqual([{ job, node: local, checks: ids, declined: false }]);
  await claim;
  await resolve.close();
  expect(started).toEqual(ids);
  expect(sessions.size).toBe(1);
  expect(f.pins).toEqual([local]);
  expect(f.opened).toEqual([local]);
  expect(f.released).toEqual([[...sessions][0]!.id]);
  expect(f.cancelled).toEqual([]);
});

test("a short public batch keeps a local lane when every remote lane would decline", async () => {
  const f = fixture();
  const resolve = daemonFabric(f.options);
  const history = new SpillHistory();
  history.observe(local, 10);
  history.observe(remote, 500);
  const pending = resolve.runBatch({
    ids: ["public"], local, history,
    async execute(_, session) { expect(session.runner).toBe(local); },
  });
  const key = await f.submitted;
  expect(f.pins).toEqual([local]);
  await Promise.all([resolve.claim(local, key, new AbortController().signal), pending]);
  await resolve.close();
  expect(f.released).toHaveLength(1);
});

test("reject invalid batches and remote-only checks before acquiring any slots", async () => {
  const f = fixture();
  f.state.privateOnly = true;
  const resolve = daemonFabric(f.options);
  const execute = async () => { throw new Error("Unexpected check"); };
  for (const ids of [[], ["a", "a"], ["../bad"], Array.from({ length: 1025 }, (_, i) => String(i))]) {
    await expect(resolve.runBatch({ ids, local, execute })).rejects.toThrow();
  }
  await expect(resolve.runBatch({ ids: ["private"], local: remote, execute })).rejects.toThrow("eligible locally");
  await resolve.close();
  expect(f.attempts).toEqual([]);
});

async function expectFailedBatch(claim: Promise<void>, pending: Promise<unknown>, reason: string) {
  const [grant, batch] = await Promise.allSettled([claim, pending]);
  expect(grant.status).toBe("rejected");
  if (grant.status === "rejected") expect(grant.reason.message).toContain(reason);
  expect(batch.status).toBe("rejected");
  if (batch.status === "rejected") expect(batch.reason).toBeInstanceOf(AggregateError);
}

test("batch work requires a current grant for the primary task", async () => {
  const f = fixture();
  f.state.generation = "0";
  const resolve = daemonFabric(f.options);
  const pending = resolve.runBatch({ ids: ["a"], local, async execute() {} });
  const claim = resolve.claim(local, await f.submitted, new AbortController().signal);
  await expectFailedBatch(claim, pending, "Unverified");
  await resolve.close();
  expect(f.opened).toEqual([]);
  expect(f.cancelled).toEqual([job]);
});

test("discard failed or stale checks, skip remaining work and settle the lane", async () => {
  for (const cause of ["failed", "policy", "disconnect", "cancel"]) {
    const f = fixture();
    f.state.privateOnly = true;
    const resolve = daemonFabric(f.options);
    const runner = new AbortController();
    const caller = new AbortController();
    const started: string[] = [];
    const history = new SpillHistory();
    const pending = resolve.runBatch({
      ids: ["first", "second"], local, history, signal: caller.signal,
      async execute(id, _, signal) {
        started.push(id);
        if (cause === "failed") throw new Error("Bad output");
        if (cause === "policy") f.state.privateOnly = false;
        if (cause === "disconnect") runner.abort();
        if (cause === "cancel") caller.abort();
        if (cause !== "policy") expect(signal.aborted).toBe(true);
      },
    });
    const claim = resolve.claim(local, await f.submitted, runner.signal);
    await expectFailedBatch(claim, pending, "Lease failed");
    expect(started).toEqual(["first"]);
    expect(history.estimate(local)).toBeUndefined();
    expect(resolve.stats().active).toBe(0);
    await resolve.close();
    expect(f.released).toHaveLength(1);
    expect(f.cancelled).toEqual(cause === "disconnect" ? [job] : []);
  }
});

test("disconnect during provider release invalidates even a finished batch", async () => {
  const f = fixture();
  const runner = new AbortController();
  const provider = f.options.runners[0]!.provider;
  const release = provider.release;
  provider.release = async id => {
    runner.abort();
    await release(id);
  };
  const resolve = daemonFabric(f.options);
  const pending = resolve.runBatch({ ids: ["a"], local, async execute() {} });
  const claim = resolve.claim(local, await f.submitted, runner.signal);
  await expectFailedBatch(claim, pending, "Lease failed");
  await resolve.close();
  expect(f.released).toHaveLength(1);
  expect(f.cancelled).toEqual([job]);
});

test("ordinary requests cannot steal a lane and closing waits for in-flight work", async () => {
  const f = fixture();
  const resolve = daemonFabric(f.options);
  const started = Promise.withResolvers<Session>();
  const finish = Promise.withResolvers<void>();
  const batch = resolve.runBatch({
    ids: ["test"], local,
    async execute(_, session) {
      started.resolve(session);
      await finish.promise;
    },
  });
  const claim = resolve.claim(local, await f.submitted, new AbortController().signal);
  const { id } = await started.promise;
  await expect(resolve({ sandboxId: id })).rejects.toThrow("Batch owns");
  await expect(resolve.release(id)).rejects.toThrow("Batch owns");
  await expect(resolve.fail(id)).rejects.toThrow("Batch owns");
  const close = resolve.close();
  expect(f.released).toHaveLength(0);
  finish.resolve();
  await expectFailedBatch(claim, batch, "Lease failed");
  await close;
  expect(f.released).toEqual([id]);
});
