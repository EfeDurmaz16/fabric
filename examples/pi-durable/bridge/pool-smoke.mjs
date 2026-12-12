import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { join } from "node:path";
import { tmpdir } from "node:os";
import { runFabric } from "./run.mjs";

const root = mkdtempSync(join(tmpdir(), "pi-reserve-"));
process.on("exit", () => rmSync(root, { recursive: true, force: true }));
for (const mode of [
  "warm",
  "cold",
  "unsupported",
  "unconfirmed",
  "failed-restore",
  "unknown-cleanup",
]) {
  const warm = !["cold", "unsupported"].includes(mode);
  const env = {};
  const calls = [];
  let route, stale, old;
  const run = runFabric({
    target: {
      provider: "fixture",
      ...(mode === "cold" ? {} : { warm: true }),
      reserve: {
        path: join(root, mode),
        provider: "fixture",
        enforcesExpiry: mode !== "unsupported",
        trust: () => true,
        maxMicrousd: 0, quoteMicrousd: 0, leaseMs: 120_000,
        report: { schema: 1, suggested_extra_warm_slots: 1 },
        async open(intent) {
          route = intent;
          calls.push("create");
          return { id: intent.id, env, expiresAt: intent.expiresAt };
        },
        async drain({ id }) {
          calls.push("drain");
          return { id, drained: true };
        },
        async remove({ id }) {
          calls.push("cleanup");
          return { id, removed: mode !== "unknown-cleanup", retainedBytes: 10 };
        },
      },
      async create(binding) {
        route = binding;
        calls.push("create");
        return {
          env,
          async cleanup() {
            calls.push("cleanup");
            return { removed: mode !== "unknown-cleanup" };
          },
        };
      },
    },
    async start(_, { assertCurrent, target }) {
      assert.equal(target, undefined);
      assert.equal(assertCurrent(), 1);
      old = assertCurrent;
      calls.push("start");
      return { sourceGone: mode !== "unconfirmed", hash: "fixture" };
    },
    async resume(receipt, { assertCurrent, target }) {
      assert.throws(old, { name: "AbortError" });
      assert.deepEqual(receipt, { sourceGone: true, hash: "fixture" });
      assert.equal(assertCurrent(), 2);
      assert.equal(target.env, env);
      assert.equal(target.cleanup, undefined);
      stale = () => target.env;
      calls.push("resume");
      if (mode === "failed-restore") throw Error("restore refused");
    },
  });
  if (mode === "unconfirmed") {
    await assert.rejects(run, /Source stop unconfirmed/);
    assert.deepEqual(calls, ["create", "start", "drain", "cleanup"]);
  } else {
    if (mode === "failed-restore") await assert.rejects(run, /restore refused/);
    else if (mode === "unknown-cleanup")
      await assert.rejects(run, /cleanup unconfirmed/);
    else {
      const { job, target, attempts, times } = await run;
      assert.equal(route.job, job);
      assert.equal(route.runner, attempts[1].assigned_runner);
      assert.deepEqual(target, {
        provider: "fixture",
        warm,
        job,
        runner: route.runner,
        generation: 2,
        removed: true,
        retainedBytes: warm ? 10 : undefined,
      });
      assert(
        warm ? times.prepared <= times.start : times.preparing >= times.resume,
      );
      assert(
        times.claimed >= times.granted && times.removed <= times.succeeded,
      );
    }
    assert.throws(stale, { name: "AbortError" });
    assert.deepEqual(calls, [
      ...(warm ? ["create", "start"] : ["start", "create"]),
      "resume",
      ...(warm ? ["drain"] : []),
      "cleanup",
    ]);
  }
  console.log(mode, "passed");
}
