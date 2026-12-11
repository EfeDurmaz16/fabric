import assert from "node:assert/strict";
import { chmod, mkdtemp, rm, symlink, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import test from "node:test";
import { newAttemptCapability } from "./model-gateway.mjs";
import { registeredModelGate } from "./model-gate-registry.mjs";

const binding = { job: "01H7W9XMAJQKFG7ZH9D8J39MDS", node: "fab1runner", operation: null, attempt: null };

async function directoryFor(t) {
  const directory = await mkdtemp(join(tmpdir(), "fabric-registry-"));
  t.after(() => rm(directory, { recursive: true, force: true }));
  return directory;
}

test("startup waits for a private binding and a current grant, then admits concurrent requests individually", async t => {
  const directory = await directoryFor(t);
  const { digest } = newAttemptCapability();
  const file = join(directory, digest);
  const seen = [];
  let registered = false;
  let registrations = 0;
  const requests = ["a".repeat(32), "b".repeat(32)].map(requestId => ({ credentialHash: digest, requestId }));
  const ipc = {
    authorize(data) { seen.push(data.requestId); return registered; },
    register(data) {
      assert.deepEqual(data, { ...binding, digest });
      return (registered = ++registrations === 2);
    },
    complete(data) { assert.equal(data, requests[0]); return true; },
  };
  const gate = registeredModelGate(ipc, { directory, waitMs: 600, retryMs: 5 });
  const starting = Promise.all(requests.map(data => gate.authorize(data)));
  await delay(20);
  await writeFile(file, JSON.stringify(binding), { mode: 0o600 });
  assert.deepEqual(await starting, [true, true]);
  assert.equal(registrations, 2);
  assert.deepEqual(seen, [requests[0].requestId, requests[1].requestId, requests[0].requestId, requests[1].requestId]);
  assert.equal(gate.complete(requests[0]), true);
  assert.equal(await gate.authorize(requests[0]), true);
  assert.equal(registrations, 2);
});

test("registry rejects unfamiliar, broadly readable, malformed and linked binding records", async t => {
  const directory = await directoryFor(t);
  const { digest } = newAttemptCapability();
  const file = join(directory, digest);
  const data = { credentialHash: digest, requestId: "a".repeat(32) };
  const ipc = {
    authorize() { return false; },
    register() { assert.fail("unsafe trusted data reached registration"); },
    complete() { assert.fail("untouched model request was acknowledged"); },
  };
  const gate = registeredModelGate(ipc, { directory, waitMs: 18, retryMs: 4 });
  assert.equal(await gate.authorize(data), false);
  await writeFile(file, JSON.stringify(binding), { mode: 0o644 });
  assert.equal(await gate.authorize(data), false);
  await chmod(file, 0o600);
  await writeFile(file, JSON.stringify({ ...binding, forged: "any" }));
  assert.equal(await gate.authorize(data), false);
  await rm(file);
  const target = join(directory, "target");
  await writeFile(target, JSON.stringify(binding), { mode: 0o600 });
  await symlink(target, file);
  assert.equal(await gate.authorize(data), false);
});

test("late registration and refused final admission do not authorize any upstream request", async t => {
  const directory = await directoryFor(t);
  const { digest } = newAttemptCapability();
  const file = join(directory, digest);
  await writeFile(file, JSON.stringify(binding), { mode: 0o600 });
  let admissions = 0;
  let release;
  let entered;
  const registrationStarted = new Promise(resolve => { entered = resolve; });
  const registrationUnblock = new Promise(resolve => { release = resolve; });
  const ipc = {
    authorize() { admissions++; return false; },
    register() { entered(); return registrationUnblock; },
    complete() { assert.fail("untouched model request was acknowledged"); },
  };
  const gate = registeredModelGate(ipc, { directory, waitMs: 100, retryMs: 5 });
  const data = { credentialHash: digest, requestId: "a".repeat(32) };
  const guard = setTimeout(() => {}, 500);
  t.after(() => clearTimeout(guard));
  const result = gate.authorize(data);
  await registrationStarted;
  assert.equal(await result, false);
  release(true);
  await delay(10);
  assert.equal(admissions, 1);
  assert.equal(await gate.authorize(data), false);
  assert.equal(admissions, 3);
});
