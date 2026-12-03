import { spawn } from "node:child_process";
import { once } from "node:events";
import { randomUUID } from "node:crypto";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { waitForHook } from "@workflow/vitest";
import { expect, test } from "vitest";
import { getRun, resumeHook, start } from "workflow/api";
import { recoveryCoordinator, type Command, type Observation } from "./coordinator.js";
import contract from "./recovery-contract.json" with { type: "json" };

const workerScript = `
  const fs = require("node:fs");
  const crypto = require("node:crypto");
  const workspace = fs.readFileSync("work.txt", "utf8");
  process.send({
    workspace,
    digest: crypto.createHash("sha256").update(workspace).digest("hex")
  });
  process.on("disconnect", () => process.exit(0));
`;

test("a replacement worker restores the acknowledged checkpoint and fences a late result", async () => {
  const base = await mkdtemp(join(tmpdir(), "fabric-workflow-recovery-"));
  const workspace = "synthetic workspace state before the first worker stopped\n";
  const children: ReturnType<typeof spawn>[] = [];

  async function worker(contents: string) {
    const directory = await mkdtemp(join(base, "worker-"));
    await writeFile(join(directory, "work.txt"), contents);
    const child = spawn(process.execPath, ["-e", workerScript], {
      cwd: directory,
      stdio: ["ignore", "ignore", "inherit", "ipc"],
    });
    children.push(child);
    const [proof]: unknown[] = await once(child, "message");
    if (
      typeof proof !== "object" || proof === null ||
      !("workspace" in proof) || typeof proof.workspace !== "string" ||
      !("digest" in proof) || typeof proof.digest !== "string"
    ) throw new Error("Worker returned an invalid proof");
    return { child, workspace: proof.workspace, digest: proof.digest };
  }

  try {
    const first = await worker(workspace);
    const jobId = randomUUID();
    const channel = randomUUID();
    const startedRun = await start(recoveryCoordinator, [jobId, channel, "worker-a"]);
    // Use a fresh client handle to drive the durable run.
    const run = getRun<Observation>(startedRun.runId);
    const reader = run.getReadable<Observation>().getReader();
    const observations: Observation[] = [];
    let sequence = 0;

    async function readObservation() {
      const next = await reader.read();
      if (next.done) throw new Error("Workflow ended before responding");
      expect(next.value.sequence).toBe(observations.length);
      observations.push(next.value);
      return next.value;
    }

    async function send(command: Command) {
      const token = `${channel}:${sequence++}`;
      await waitForHook(run, { token });
      await resumeHook(token, command);
      return readObservation();
    }

    const initial = await readObservation();
    const checkpointRequest = { kind: "checkpoint", attempt: initial.attempt.number, artifact: { format: "inline", workspace: first.workspace } } as const;
    const acknowledged = await send(checkpointRequest);
    expect(acknowledged.outcome).toBe("acknowledged");
    expect(acknowledged.checkpoint).toEqual({
      workspace,
      format: "inline",
      digest: first.digest,
      acknowledgedBy: initial.attempt.number,
    });

    const stopped = once(first.child, "exit");
    first.child.kill("SIGKILL");
    expect(await stopped).toEqual([null, "SIGKILL"]);

    const replacement = await send({ kind: "replace", attempt: initial.attempt.number, worker: "worker-b" });
    expect(replacement.outcome).toBe("replaced");
    if (replacement.checkpoint?.format !== "inline") throw new Error("Replacement received no checkpoint");
    const second = await worker(replacement.checkpoint.workspace);

    const retry = await send(checkpointRequest);
    const lateCheckpoint = await send({
      kind: "checkpoint",
      attempt: initial.attempt.number,
      artifact: { format: "inline", workspace: "a late write after replacement" },
    });
    expect(lateCheckpoint.outcome).toBe("stale");
    expect(lateCheckpoint.checkpoint).toEqual(acknowledged.checkpoint);

    const stale = await send({ kind: "publish", attempt: initial.attempt.number, digest: first.digest });
    // Hook payloads arrive at runtime even when the sender is not TypeScript.
    const unknown = await send({
      kind: "unexpected", attempt: replacement.attempt.number, digest: second.digest,
    } as unknown as Command);
    expect(unknown.outcome).toBe("invalid");
    const published = await send({ kind: "publish", attempt: replacement.attempt.number, digest: second.digest });
    expect(published.outcome).toBe("published");
    expect(await run.returnValue).toEqual(published);
    await reader.cancel();

    expect({
      stableJobId: observations.every((event) => event.jobId === jobId),
      replacementStartsFromAcknowledgedCheckpoint:
        acknowledged.checkpoint?.format === "inline" &&
        second.workspace === acknowledged.checkpoint.workspace &&
        second.digest === acknowledged.checkpoint.digest,
      distinctReplacementAttempt:
        replacement.attempt.number === initial.attempt.number + 1 &&
        replacement.attempt.worker !== initial.attempt.worker,
      staleAttemptRejected: stale.outcome === "stale" && stale.attempt.number === replacement.attempt.number,
      acceptedCheckpointCount: observations.filter((event) => event.outcome === "acknowledged").length,
      sameRetryConverges: retry.outcome === "duplicate" &&
        retry.checkpoint?.digest === acknowledged.checkpoint?.digest &&
        retry.attempt.number === replacement.attempt.number,
    }).toEqual(contract);
  } finally {
    for (const child of children) child.kill();
    await rm(base, { recursive: true, force: true });
  }
});
