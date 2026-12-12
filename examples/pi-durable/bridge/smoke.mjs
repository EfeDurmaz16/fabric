import { runFabric } from "./run.mjs";
import assert from "node:assert/strict";
const receipt = {
  sourceGone: true,
  conversation: "synthetic",
  submission: 8,
  hash: "a".repeat(64),
};
let opened = 0,
  resumed = 0;
const report = await runFabric({
  verified: !process.argv.includes("--timer"),
  async start() {
    assert.equal(++opened, 1);
    return receipt;
  },
  async resume(restored) {
    assert.equal(++resumed, 1);
    assert.deepEqual(restored, receipt);
    return { verified: true };
  },
});
assert.equal(opened, 1);
assert.equal(resumed, 1);
assert(report.cleaned && report.result.verified);
console.log(JSON.stringify(report, null, 2));
