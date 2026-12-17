import { expect, test } from "bun:test";
import { createHash } from "node:crypto";
import { runRecoverable, type RecoveryAttempt } from "../src/recovery.ts";

const hash = (bytes: Uint8Array) => createHash("sha256").update(bytes).digest("hex");

function setup() {
  const events: string[] = [];
  const resolver = Object.assign(
    async ({ sandboxId }: { sandboxId: string }) => {
      events.push("open " + sandboxId);
      return { id: sandboxId };
    },
    {
      async release(id: string) {
        events.push("close " + id);
      },
    },
  );
  return { jobId: "job", replaySafe: true as const, resolver, events };
}

test("release before replacement, restore only verified bytes and reject late writes and results", async () => {
  const options = setup();
  let old!: RecoveryAttempt<{ id: string }>;
  let finish!: (value: string) => void;
  const result = await runRecoverable({
    ...options,
    async run(ctx) {
      expect(ctx.jobId).toBe("job");
      expect(ctx.session.id).toBe(ctx.sandboxId);
      if (ctx.attempt === 1) {
        expect(ctx.checkpoint).toBeUndefined();
        const bytes = Buffer.from("progress");
        ctx.save(bytes, hash(bytes));
        bytes.fill(0);
        expect(() => ctx.save(bytes, "0".repeat(64))).toThrow("digest");
        expect(() => ctx.save(new Uint8Array(1048577), "")).toThrow("1 MiB");
        old = ctx;
        ctx.confirmLoss();
        return new Promise<string>((resolve) => {
          finish = resolve;
        });
      }

      expect(old.signal.aborted).toBe(true);
      expect(() => old.save(Buffer.of(1), hash(Buffer.of(1)))).toThrow();
      expect(ctx.sandboxId).not.toBe(old.sandboxId);
      expect(Buffer.from(ctx.checkpoint!).toString()).toBe("progress");
      finish("stale");
      await Promise.resolve();
      return "accepted";
    },
  });
  expect(result).toBe("accepted");
  const second = options.events[2]!.slice(5);
  expect(options.events).toEqual([
    "open " + old.sandboxId,
    "close " + old.sandboxId,
    "open " + second,
    "close " + second,
  ]);
});

test("a second confirmed loss is terminal even if run returns success", async () => {
  const options = setup();
  await expect(
    runRecoverable({
      ...options,
      async run(ctx) {
        expect(ctx.checkpoint).toBeUndefined();
        ctx.confirmLoss();
        return "ignored";
      },
    }),
  ).rejects.toThrow("Confirmed worker loss");
  expect(options.events.length).toBe(4);
});

test("never open without replay approval, retry ambiguous errors or ignore cleanup failure", async () => {
  const options = setup();
  // @ts-expect-error JavaScript callers must also opt in.
  await expect(runRecoverable({ ...options, replaySafe: false, run: async () => 1 })).rejects.toThrow(
    "replaySafe",
  );
  expect(options.events).toBeEmpty();
  await expect(
    runRecoverable({
      ...options,
      async run() {
        throw new Error("timeout");
      },
    }),
  ).rejects.toThrow("timeout");
  expect(options.events.length).toBe(2);
  options.resolver.release = async () => {
    throw new Error("cleanup failed");
  };
  await expect(
    runRecoverable({
      ...options,
      async run(ctx) {
        ctx.confirmLoss();
      },
    }),
  ).rejects.toThrow("cleanup failed");
  expect(options.events.length).toBe(3);
});

test("parent cancellation stops waiting and prevents retry", async () => {
  const options = setup();
  const parent = new AbortController();
  await expect(
    runRecoverable({
      ...options,
      signal: parent.signal,
      async run(ctx) {
        parent.abort(new Error("cancelled"));
        ctx.confirmLoss();
        return new Promise<never>(() => {});
      },
    }),
  ).rejects.toThrow("cancelled");
  expect(options.events.length).toBe(2);
});

test("cannot save after success or publish if cancelled during cleanup", async () => {
  const options = setup();
  const parent = new AbortController();
  let completed!: RecoveryAttempt<{ id: string }>;
  options.resolver.release = async () => {
    expect(completed.signal.aborted).toBe(true);
    expect(() => completed.save(Buffer.of(1), hash(Buffer.of(1)))).toThrow();
    parent.abort(new Error("cancelled during release"));
  };
  await expect(
    runRecoverable({
      ...options,
      signal: parent.signal,
      async run(ctx) {
        completed = ctx;
        return "ignored";
      },
    }),
  ).rejects.toThrow("cancelled during release");
});
