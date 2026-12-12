import { runFabric } from "./run.mjs";
import assert from "node:assert/strict";

let startCount = 0;
let resumeCount = 0;
for (const [reply, expected] of [
  [
    () => {
      throw new Error("source cleanup unknown");
    },
    /source cleanup unknown/,
  ],
  [() => ({ payload: "a".repeat(65536) }), /Receipt limit/],
  [() => ({ sourceGone: false }), /Source stop unconfirmed/],
  [() => null, /Need an acknowledged/],
]) {
  await assert.rejects(
    runFabric({
      async start() {
        startCount++;
        return reply();
      },
      async resume() {
        resumeCount++;
      },
    }),
    expected,
  );
}
assert.equal(startCount, 4);
assert.equal(resumeCount, 0);
console.log(
  JSON.stringify({
    startCount,
    resumeCount,
    blocked: [
      "uncertain deletion",
      "oversized receipt",
      "negative confirmation",
      "absent receipt",
    ],
  }),
);
