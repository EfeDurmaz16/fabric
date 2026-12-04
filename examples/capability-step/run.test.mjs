import assert from "node:assert/strict";
import test from "node:test";
import { createHash } from "node:crypto";
import { runStep } from "./run.mjs";

const request = { parent: "01J00000000000000000000001", capability: "fixture-echo", input: "amber fox", output: "status-only" };
function fixture(transform = () => {}) {
  const calls = [];
  let spec;
  return {
    calls,
    async submit(value, { key }) {
      calls.push(key);
      assert.deepEqual(value.policy, { pin: "worker", recovery: "block" });
      assert.deepEqual(value.source, { kind: "empty" });
      spec = value;
      return { job: "child" };
    },
    async inspect(id) {
      if (id === request.parent) return {};
      const view = {
        placements: [{ chosen: "worker", candidates: [{ node: "worker", verdict: { eligible: {} } }] }],
        parked: true,
        job: { ...spec, job: "child", primary_task: "primary", state: "active",
          attempts: [{ task: "primary", attempt: "one", status: "succeeded" }] },
      };
      transform(view);
      return view;
    },
  };
}
test("replay binds parent, pinned worker and exact public input to a status receipt", async () => {
  const jobs = fixture();
  const receipt = await runStep(jobs, "worker", request);
  assert.deepEqual(receipt, { parent: request.parent, child: "child", attempt: "one", worker: "worker",
    capability: "fixture-echo", inputDigest: createHash("sha256").update("amber fox").digest("hex"), status: "succeeded" });
  await runStep(jobs, "worker", request);
  await runStep(jobs, "worker", { ...request, input: "blue jay" });
  assert.equal(jobs.calls[0], jobs.calls[1]);
  assert.notEqual(jobs.calls[0], jobs.calls[2]);
});
test("reject unsupported restrictions and non-fixture input before submission", async () => {
  const jobs = fixture();
  for (const extra of [{ capability: "ios" }, { region: "eu" }, { input: "other" }, { output: "logs" }]) {
    await assert.rejects(runStep(jobs, "worker", { ...request, ...extra }), /Unsupported/);
  }
  assert.equal(jobs.calls.length, 0);
});
test("reject parked, different worker, altered goal, or ambiguous execution", async () => {
  for (const change of [
    (v) => { v.parked = true; v.placements[0].chosen = null; }, (v) => { v.placements[0].chosen = "other"; },
    (v) => { v.job.job = "other-child"; }, (v) => { v.job.goal += "!"; }, (v) => { v.job.attempts.push(v.job.attempts[0]); },
  ]) await assert.rejects(runStep(fixture(change), "worker", request));
});
