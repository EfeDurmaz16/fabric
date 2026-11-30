import { expect, test } from "vitest";
import { readObservation } from "./observations.mjs";

function streamOf(...observations) {
  return new ReadableStream({
    start(controller) {
      for (const observation of observations) controller.enqueue(observation);
      controller.close();
    },
  });
}

test("a replayed acknowledgement does not shift the logical cursor", async () => {
  const replayed = { sequence: 1, outcome: "acknowledged" };
  const replacement = { sequence: 2, outcome: "replaced" };
  await expect(readObservation(streamOf(replayed, replayed, replacement), 2))
    .resolves.toEqual(replacement);
});

test("a later frame cannot silently replace a missing observation", async () => {
  await expect(readObservation(streamOf({ sequence: 3 }), 2))
    .rejects.toThrow("Workflow skipped observation 2");
});

test("a partial replay cannot be mistaken for progress", async () => {
  await expect(readObservation(streamOf({ sequence: 1 }), 2))
    .rejects.toThrow("Workflow ended before observation 2");
});
