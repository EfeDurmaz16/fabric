import { expect, test } from "bun:test";
import { Counter, followProgress, JobId, type JobEvents, type Progress } from "../src/index.ts";

const job = JobId.parse("01JABCDEFGHJKMNPQRSTVWXYZ0");
const task = "01JABCDEFGHJKMNPQRSTVWXYZ1";
const a = { attempt: "01JABCDEFGHJKMNPQRSTVWXYZ2", generation: "1" };
const b = { attempt: "01JABCDEFGHJKMNPQRSTVWXYZ3", generation: "2" };
const testResult = { class: "test", status: "exited", exit: 1, interrupted: false };
const frame = (n: number, event: JobEvents["events"][number]["event"]) => ({
  seq: Counter.parse(String(n)), revision: Counter.parse("1"), at_ms: n * 10, event,
});
const initial = [
  frame(1, { kind: "command_accepted" }),
  frame(2, { kind: "job_created", primary: task, intent: { goal: "private" } }),
  frame(3, { kind: "attempt_granted", task, ...a }),
];

function source(...pages: JobEvents["events"][]) {
  const reads: (string | null)[] = [];
  return {
    reads,
    async watch(_: JobId, { after = null }: { after?: Counter | null } = {}): Promise<JobEvents> {
      reads.push(after);
      const events = pages.shift() ?? [];
      return { type: "events", job, events, next: events.at(-1)?.seq ?? after,
        lagged: pages.length > 0, closed: !events.length && !pages.length ? "finished" : null };
    },
  };
}

test("pull only, resume mid page, reject superseded work, measure the first completed test", async () => {
  const stop = frame(4, { kind: "grant_superseded", ...a });
  const first = source([...initial, stop], []);
  const stream = followProgress(first, job);
  const submitted = (await stream.next()).value!;
  expect(submitted.kind).toBe("submitted");
  const assigned = (await stream.next()).value!;
  expect(first.reads).toEqual([null]);
  expect(submitted.cursor.current).toBeNull();
  expect(JSON.stringify(submitted)).not.toContain("private");
  await stream.return();
  const second = source([stop], [], [
    frame(5, { kind: "receipts_recorded", attempt: a.attempt, receipts: [testResult] }),
    frame(6, { kind: "attempt_granted", task, ...b }),
    frame(7, { kind: "attempt_observed", ...b, generation: "1", status: "running" }),
    frame(8, { kind: "attempt_observed", ...b, status: "running" }),
    frame(9, { kind: "checkpoint_acknowledged", ...a }),
    frame(10, { kind: "receipts_recorded", attempt: b.attempt, receipts: [{ ...testResult, interrupted: true }] }),
    frame(11, { kind: "checkpoint_cut_recorded", attempt: b.attempt, receipts: [testResult] }),
    frame(12, { kind: "receipts_recorded", attempt: b.attempt, receipts: [testResult] }),
    frame(13, { kind: "checkpoint_acknowledged", ...b }),
    frame(14, { kind: "task_finished", task, outcome: "failed" }),
  ]);
  const output: Progress[] = [];
  for await (const update of followProgress(second, job, { cursor: assigned.cursor })) output.push(update);
  expect(output.map((u) => [u.kind, u.elapsedMs])).toEqual([
    ["superseded", 20], ["assigned", 40], ["running", 60], ["first_test_result", 90], ["checkpoint", 110], ["failed", 120],
  ]);
  expect(second.reads).toEqual(["3", "4", "4"]);
});

test("abort while a page is held, or reject a cursor for another job before reading", async () => {
  const jobs = source(initial);
  const controller = new AbortController();
  const stream = followProgress(jobs, job, { signal: controller.signal });
  const { cursor } = (await stream.next()).value!;
  controller.abort();
  expect((await stream.next()).done).toBe(true);
  await expect(followProgress(jobs, JobId.parse(task), { cursor }).next()).rejects.toMatchObject({ reason: "job_mismatch" });
  expect(jobs.reads).toEqual([null]);
});

test("revocation never looks like completion", async () => {
  const jobs = { async watch(): Promise<JobEvents> {
    return { type: "events", job, events: [], next: null, lagged: false, closed: "revoked" };
  } };
  await expect(followProgress(jobs, job).next()).rejects.toMatchObject({ reason: "watch_closed" });
});

test("a frame that breaks the wire contract is a protocol violation", async () => {
  const created = followProgress(source([frame(2, { kind: "job_created" })]), job);
  await expect(created.next()).rejects.toMatchObject({ name: "ProtocolViolation", reason: "missing_field" });
  const granted = followProgress(source([...initial.slice(0, 2), frame(3, { kind: "attempt_granted", task, attempt: a.attempt })]), job);
  await granted.next();
  await expect(granted.next()).rejects.toMatchObject({ name: "ProtocolViolation", reason: "missing_field" });
});

test("a child task, a replaced attempt and a build receipt do not speak for the primary's live attempt", async () => {
  const child = "01JABCDEFGHJKMNPQRSTVWXYZ4";
  const jobs = source([
    ...initial,
    frame(4, { kind: "attempt_granted", task, ...b }),
    frame(5, { kind: "attempt_granted", task: child, attempt: "01JABCDEFGHJKMNPQRSTVWXYZ5", generation: "3" }),
    frame(6, { kind: "task_finished", task: child, outcome: "succeeded" }),
    frame(7, { kind: "receipts_recorded", attempt: a.attempt, receipts: [testResult] }),
    frame(8, { kind: "receipts_recorded", attempt: b.attempt, receipts: [{ ...testResult, class: "build" }] }),
    frame(9, { kind: "task_finished", task, outcome: "failed" }),
  ]);
  const kinds: Progress["kind"][] = [];
  for await (const update of followProgress(jobs, job)) kinds.push(update.kind);
  expect(kinds).toEqual(["submitted", "assigned", "assigned", "failed"]);
});

test("an attempt that exits ends the stream, and the cursor follows a continue", async () => {
  const exit = frame(5, { kind: "attempt_observed", ...a, status: "succeeded" });
  const open = source([...initial, frame(4, { kind: "attempt_observed", ...a, status: "running" }), exit,
    frame(6, { kind: "attempt_granted", task, ...b })], []);
  const first: Progress[] = [];
  for await (const update of followProgress(open, job)) first.push(update);
  expect(first.map((u) => u.kind)).toEqual(["submitted", "assigned", "running", "succeeded"]);
  expect(open.reads).toEqual([null]);

  const resumed = source(
    [frame(7, { kind: "attempt_granted", task, ...b }), frame(8, { kind: "attempt_observed", ...a, status: "failed" }),
      frame(9, { kind: "attempt_observed", ...b, status: "lost" }), frame(10, { kind: "attempt_observed", ...b, status: "failed" }),
      frame(11, { kind: "attempt_observed", ...b, status: "running" })],
    [],
  );
  const second: string[] = [];
  for await (const update of followProgress(resumed, job, { cursor: first.at(-1)!.cursor })) second.push(update.kind);
  expect(second).toEqual(["assigned", "failed"]);
  expect(resumed.reads).toEqual(["5"]);
});

test("an exit written with the cancel that raced it reads as cancelled only", async () => {
  const raced = source([...initial, frame(4, { kind: "attempt_observed", ...a, status: "failed" }),
    frame(5, { kind: "job_cancelled" })], []);
  const kinds: string[] = [];
  for await (const update of followProgress(raced, job)) kinds.push(update.kind);
  expect(kinds).toEqual(["submitted", "assigned", "cancelled"]);
});
