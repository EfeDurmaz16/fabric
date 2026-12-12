import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { Pool } from "./pool.mjs";
import { reserveOne, reconcileReserve } from "./reserve.mjs";

const route = Object.freeze({
  job: "a", provider: "fixture", scope: "tenant", runner: "replacement",
});

function fixture(t) {
  const dir = mkdtempSync(join(tmpdir(), "warm-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const calls = [];
  const policy = {
    path: join(dir, "reserve.sqlite"),
    provider: route.provider,
    trust: binding => binding.scope === route.scope,
    enforcesExpiry: true,
    maxMicrousd: 100,
    quoteMicrousd: 100,
    leaseMs: 30_000,
    report: { schema: 1, suggested_extra_warm_slots: 3 },
    async open({ id, expiresAt }) {
      calls.push(["open", id]);
      return { id, expiresAt, env: {} };
    },
    async drain({ id }) {
      calls.push(["drain", id]);
      return { id, drained: true };
    },
    async remove({ id }) {
      calls.push(["remove", id]);
      return { id, removed: true, retainedBytes: 27 };
    },
  };
  return { policy, calls };
}

test("unsafe, unpriced, incompatible or unneeded reserves stay on demand", t => {
  const { policy, calls } = fixture(t);
  for (const patch of [
    { quoteMicrousd: null }, { maxMicrousd: undefined }, { quoteMicrousd: 101 },
    { leaseMs: 0 }, { leaseMs: Infinity }, { trust: () => false },
    { provider: "other" }, { enforcesExpiry: false }, { remove: undefined },
    { report: { schema: 1, suggested_extra_warm_slots: 0 } },
  ]) assert.equal(reserveOne(route, { ...policy, ...patch }), null);
  assert.equal(reserveOne(route), null);
  assert.equal(reserveOne({ ...route, job: "" }, policy), null);
  assert.deepEqual(calls, []);
});

test("two bursts use one slot at a time and an idle interval releases it", async t => {
  const { policy, calls } = fixture(t);
  const pool = new Pool({ ...route, ttlMs: 60, create: reserveOne(route, policy) });
  await pool.prepare();
  assert.equal(reserveOne({ ...route, job: "b" }, policy), null);
  await delay(100);
  assert.deepEqual(await reconcileReserve(policy), { occupied: false });
  assert.deepEqual(await pool.close(), { removed: true, retainedBytes: 27 });

  const second = { ...route, job: "c" };
  const next = new Pool({ ...second, create: reserveOne(second, policy) });
  await next.prepare();
  assert.equal(reserveOne({ ...route, job: "d" }, policy), null);
  await next.claim({ ...second, generation: 2, sourceGone: true });
  await next.close();
  assert.deepEqual(calls.map(([name]) => name), [
    "open", "drain", "remove", "open", "drain", "remove",
  ]);
  assert.notEqual(calls[0][1], calls[3][1]);
});

test("broker restart uses the original pending id and waits for provider expiry", async t => {
  const { policy, calls } = fixture(t);
  const code = `
    import { reserveOne } from "./reserve.mjs";
    await reserveOne(${JSON.stringify(route)}, {
      ...${JSON.stringify(policy)}, trust: () => true, drain() {}, remove() {},
      open(intent) { process.stdout.write(JSON.stringify(intent)); process.exit(0); },
    })();
  `;
  const intent = JSON.parse(execFileSync(process.execPath,
    ["--input-type=module", "-e", code], { cwd: import.meta.dirname }));
  assert.deepEqual(await reconcileReserve(policy), { occupied: true, expiresAt: intent.expiresAt });
  assert.equal(reserveOne({ ...route, job: "new" }, policy), null);
  assert.throws(() => reserveOne(route, policy), /already recorded/);
  t.mock.method(Date, "now", () => intent.expiresAt);
  await assert.rejects(reconcileReserve({ ...policy, trust: () => false }), /ownership/);
  assert.deepEqual(await reconcileReserve(policy), { occupied: false, removed: true, retainedBytes: 27 });
  assert.deepEqual(calls, [["drain", intent.id], ["remove", intent.id]]);
});

test("lost create reply and failed drain keep capacity occupied until reconciliation", async t => {
  const { policy, calls } = fixture(t);
  let id;
  const create = reserveOne(route, {
    ...policy,
    async open(intent) {
      id = intent.id;
      throw Error("secret");
    },
  });
  await assert.rejects(create(), /^Error: Reserve creation unconfirmed$/);
  await assert.rejects(create(), /already opened/);
  await assert.rejects(reconcileReserve({
    ...policy, drain: async () => ({ id: "other", drained: true }),
  }), /cleanup unconfirmed/);
  assert.equal(reserveOne({ ...route, job: "other" }, policy), null);
  assert.deepEqual(calls, []);
  await reconcileReserve(policy);
  assert.deepEqual(calls, [["drain", id], ["remove", id]]);
});

test("lost delete reply never frees a slot and unknown storage stays unknown", async t => {
  const { policy, calls } = fixture(t);
  const lease = await reserveOne(route, {
    ...policy, remove: async () => { throw Error("secret"); },
  })();
  await assert.rejects(lease.cleanup(), /^Error: Sandbox cleanup unconfirmed$/);
  assert.equal(reserveOne({ ...route, job: "other" }, policy), null);
  const result = await reconcileReserve({
    ...policy, remove: async ({ id }) => ({ id, removed: true }),
  });
  assert.equal(result.retainedBytes, null);
  assert.equal(result.removed, true);
  assert.deepEqual(calls[1], calls[2]);
});
