import { test } from "node:test";
import assert from "node:assert/strict";
import { setTimeout as delay } from "node:timers/promises";
import { Pool } from "./pool.mjs";

const route = {
  job: "job-1",
  runner: "runner-b",
  provider: "modal",
  scope: "conversation-1",
};
const grant = { ...route, generation: 2, sourceGone: true };

function fixture({ ttlMs, barrier, cleanup, failure } = {}) {
  const calls = { create: 0, cleanup: 0 };
  const resource = {
    async cleanup() {
      calls.cleanup++;
      return cleanup ? cleanup() : { removed: true };
    },
  };
  const pool = new Pool({
    ...route,
    ttlMs,
    async create() {
      calls.create++;
      if (barrier) await barrier;
      if (failure) throw failure;
      return resource;
    },
  });
  return { pool, calls, resource };
}

test("rejects ambiguous routes and invalid timer ranges before creation", () => {
  for (const props of [
    { scope: "" },
    { job: "" },
    { runner: undefined },
    { provider: " " },
    { create: null },
    ...[0, -1, NaN, 1.5, Infinity, 2 ** 31].map((ttlMs) => ({ ttlMs })),
  ]) {
    assert.throws(
      () => new Pool({ ...route, create: async () => {}, ...props }),
    );
  }
});

test("preparing concurrently never exposes the resource or double provisions", async () => {
  const gate = Promise.withResolvers();
  const { pool, calls } = fixture({ barrier: gate.promise });
  const ready = [pool.prepare(), pool.prepare()];
  assert.equal(calls.create, 1);
  gate.resolve();
  assert.deepEqual(await Promise.all(ready), [undefined, undefined]);
  assert.equal(JSON.stringify(pool), "{}");
  await pool.close();
  assert.deepEqual(calls, { create: 1, cleanup: 1 });
});

test("wrong route, missing confirmation, stale and future generations are refused", async () => {
  const { pool, calls, resource } = fixture();
  for (const patch of [
    { provider: "vercel" },
    { job: "other" },
    { runner: "runner-a" },
    { scope: "conversation-2" },
    { sourceGone: false },
    { sourceGone: 1 },
    { sourceGone: undefined },
    { generation: 1 },
    { generation: "2" },
    { generation: 3 },
  ]) {
    await assert.rejects(pool.claim({ ...grant, ...patch }), /grant rejected/);
  }
  assert.equal(calls.create, 0);
  assert.equal(await pool.claim(grant), resource);
  await pool.close();
});

test("a pending claim excludes all concurrent claimants and future replay", async () => {
  const gate = Promise.withResolvers();
  const { pool, calls, resource } = fixture({ barrier: gate.promise });
  const first = pool.claim(grant);
  await Promise.all(
    Array.from({ length: 16 }, () =>
      assert.rejects(pool.claim(grant), /reserved/),
    ),
  );
  gate.resolve();
  assert.equal(await first, resource);
  await assert.rejects(pool.claim(grant), /reserved/);
  const done = pool.close();
  assert.equal(pool.close(), done);
  assert.deepEqual(await done, { removed: true });
  await assert.rejects(pool.claim(grant), /closed/);
  await assert.rejects(pool.prepare(), /closed/);
  assert.deepEqual(calls, { create: 1, cleanup: 1 });
});

test("close while creating rejects the grant and waits for cleanup", async () => {
  const gate = Promise.withResolvers();
  const cleanup = Promise.withResolvers();
  const { pool, calls } = fixture({
    barrier: gate.promise,
    cleanup: () => cleanup.promise,
  });
  const waiting = assert.rejects(pool.claim(grant), /closed/);
  let finished = false;
  const closing = pool.close().then(() => (finished = true));
  assert.equal(calls.cleanup, 0);
  gate.resolve();
  await waiting;
  assert.equal(calls.cleanup, 1);
  assert.equal(finished, false);
  cleanup.resolve({ removed: true });
  await closing;
  assert.deepEqual(calls, { create: 1, cleanup: 1 });
});

test("unprepared close never starts creation", async () => {
  const { pool, calls } = fixture();
  await pool.close();
  await assert.rejects(pool.claim(grant), /closed/);
  assert.deepEqual(calls, { create: 0, cleanup: 0 });
});

test("an expired unclaimed slot is cleaned up automatically", async () => {
  const { pool, calls } = fixture({ ttlMs: 30 });
  await pool.prepare();
  await delay(60);
  assert.equal(calls.cleanup, 1);
  await assert.rejects(pool.claim(grant), /closed/);
  await pool.close();
  assert.equal(calls.cleanup, 1);
});

test("expiry while provisioning blocks the claim and cleans up late creation", async () => {
  const gate = Promise.withResolvers();
  const { pool, calls } = fixture({ ttlMs: 20, barrier: gate.promise });
  const waiting = assert.rejects(pool.claim(grant), /closed|expired/);
  await delay(50);
  gate.resolve();
  await waiting;
  await pool.close();
  assert.deepEqual(calls, { create: 1, cleanup: 1 });
});

test("an active lease cannot be cleaned up by the idle deadline", async () => {
  const { pool, calls } = fixture({ ttlMs: 30 });
  await pool.prepare();
  await pool.claim(grant);
  await delay(60);
  await assert.rejects(pool.claim(grant), /reserved/);
  assert.equal(calls.cleanup, 0);
  await pool.close();
  assert.equal(calls.cleanup, 1);
});

test("creation errors are sanitized and never retried", async () => {
  const { pool, calls } = fixture({ failure: Error("private details") });
  await assert.rejects(pool.prepare(), /^Error: Sandbox creation unconfirmed$/);
  await assert.rejects(pool.claim(grant), /creation unconfirmed/);
  await assert.rejects(pool.close(), /creation unconfirmed/);
  assert.equal(calls.create, 1);
});

test("unknown cleanup cannot become success or expose provider diagnostics", async () => {
  for (const cleanup of [
    () => ({ removed: false }),
    () => {
      throw Error("private details");
    },
  ]) {
    const { pool, calls } = fixture({ cleanup });
    await pool.prepare();
    await assert.rejects(pool.close(), /^Error: Sandbox cleanup unconfirmed$/);
    await assert.rejects(pool.close(), /cleanup unconfirmed/);
    assert.equal(calls.cleanup, 1);
  }
});
