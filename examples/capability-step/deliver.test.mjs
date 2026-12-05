import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { mkdtempSync, readFileSync, readdirSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { deliverStep } from "./deliver.mjs";

const authority = "fab1" + "a".repeat(52);
const worker = "fab1" + "b".repeat(51) + "q";
const child = "01J00000000000000000000002";
const marker = "synthetic-private-f13b78";
const parent = "01J00000000000000000000001";
const request = { parent, capability: "fixture-echo", input: "blue jay",
  output: "status-only", destination: "team-receipts" };

function fixture(t, alter = () => {}) {
  const outbox = mkdtempSync(join(tmpdir(), "fabric-routed-step-"));
  t.after(() => rmSync(outbox, { recursive: true, force: true }));
  const route = { authority, parent, capability: request.capability, input: request.input,
    worker, destination: request.destination, outbox };
  const calls = [];
  let spec;
  const jobs = {
    async submit(value, { key }) {
      calls.push({ value, key });
      assert.deepEqual(value.source, { kind: "empty" });
      assert.deepEqual(value.policy, { pin: worker, recovery: "block" });
      spec = value;
      return { job: child };
    },
    async inspect(id) {
      if (id === parent) return { job: { goal: marker } };
      const view = {
        placements: [{ chosen: worker, candidates: [{ node: worker, verdict: { eligible: {} } }] }],
        job: { ...spec, generation: "2", job: child, primary_task: "primary",
          state: "finished", privateOutput: marker,
          attempts: [{ task: "primary", attempt: "last", status: "succeeded",
            generation: "2", assigned_runner: worker, running_observation_seq: "41" }] },
      };
      alter(view);
      return view;
    },
  };
  return { route, calls, jobs };
}

test("delivers only a verified input-bound receipt to the owner-selected outbox and replays it", async (t) => {
  const { route, calls, jobs } = fixture(t);
  for (const response of await Promise.all([
    deliverStep(jobs, authority, route, request),
    deliverStep(jobs, authority, route, request),
  ])) {
    assert.deepEqual(response, { status: "delivered" });
  }
  assert.equal(calls[0].key, calls[1].key);
  assert.equal(calls[0].value.goal.includes(marker), false);
  const { outbox } = route;
  assert.deepEqual(readdirSync(outbox), [child + ".json"]);
  const saved = readFileSync(join(outbox, child + ".json"), "utf8");
  assert.equal(saved.includes(marker), false);
  assert.deepEqual(JSON.parse(saved), { parent, child, attempt: "last", worker, capability: "fixture-echo",
    inputDigest: createHash("sha256").update(request.input).digest("hex"), status: "succeeded",
    generation: "2", runningObservationSeq: "41", authority, destination: request.destination });
});

test("denies mismatched parent, authority, input, output mode, or destination before dispatch and delivery", async (t) => {
  const { route, calls, jobs } = fixture(t);
  for (const invalid of [
    { destination: "sibling" }, { input: marker }, { parent: child }, { input: "amber fox" },
    { output: "logs" }, { outbox: "/tmp/caller-path" },
  ]) {
    await assert.rejects(deliverStep(jobs, authority, route, { ...request, ...invalid }), /denied|Unsupported|Invalid/);
  }
  await assert.rejects(deliverStep(jobs, worker, route, request), /denied/);
  assert.equal(calls.length, 0);
  assert.deepEqual(readdirSync(route.outbox), []);
});

test("a placement alone, stale generation and unrelated runner never authorize an export", async (t) => {
  for (const altered of [
    { running_observation_seq: undefined },
    { running_observation_seq: "0" },
    { generation: "1" },
    { assigned_runner: authority },
  ]) {
    const { route, jobs } = fixture(t, ({ job }) => Object.assign(job.attempts[0], altered));
    await assert.rejects(deliverStep(jobs, authority, route, request), /no accepted running observation/);
    assert.deepEqual(readdirSync(route.outbox), []);
  }
});

test("an existing different receipt or symlink is never replaced", async (t) => {
  const { route, jobs } = fixture(t);
  const target = join(route.outbox, child + ".json");
  writeFileSync(target, marker);
  await assert.rejects(deliverStep(jobs, authority, route, request), /different receipt/);
  assert.equal(readFileSync(target, "utf8"), marker);
  const other = fixture(t);
  symlinkSync(target, join(other.route.outbox, child + ".json"));
  await assert.rejects(deliverStep(other.jobs, authority, other.route, request), { code: "ELOOP" });
  assert.equal(readFileSync(target, "utf8"), marker);
});
