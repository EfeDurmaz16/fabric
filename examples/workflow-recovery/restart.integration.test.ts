import { execFileSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { expect, test } from "vitest";
import { openRecoveryHost } from "./recovery-client.js";
import contract from "./recovery-contract.json" with { type: "json" };

function checkpointBinary() {
  if (process.env.FABRIC_CHECKPOINT_BIN) return process.env.FABRIC_CHECKPOINT_BIN;
  const output = execFileSync("cargo", [
    "build", "--locked", "-p", "fabric-store", "--example", "workflow_checkpoint",
    "--message-format=json-render-diagnostics",
  ], { encoding: "utf8" });
  for (const line of output.split("\n").filter(Boolean)) {
    const message = JSON.parse(line) as {
      reason?: string;
      target?: { name?: string };
      executable?: string;
    };
    if (message.reason === "compiler-artifact" &&
        message.target?.name === "workflow_checkpoint" && message.executable) {
      return message.executable;
    }
  }
  throw new Error("Cargo did not report the Fabric checkpoint fixture binary");
}

function git(cwd: string, ...args: string[]) {
  return execFileSync("git", ["-c", "core.autocrlf=false", "-c", "core.filemode=false", ...args], {
    cwd, encoding: "utf8", env: { ...process.env, GIT_CONFIG_NOSYSTEM: "1", GIT_CONFIG_GLOBAL: "/dev/null" },
  });
}

async function fingerprint(cwd: string) {
  return {
    head: git(cwd, "rev-parse", "HEAD"),
    status: git(cwd, "status", "--porcelain=v1", "--untracked-files=all"),
    staged: git(cwd, "diff", "--cached", "--binary"),
    unstaged: git(cwd, "diff", "--binary"),
    untracked: await readFile(join(cwd, "untracked.txt"), "utf8"),
  };
}

test("Workflow reopens a persisted run and restores a native Fabric Git checkpoint", async () => {
  const binary = checkpointBinary();
  const base = await mkdtemp(join(tmpdir(), "fabric-workflow-host-restart-"));
  const worldDir = join(base, "world");
  const workerA = join(base, "worker-a");
  const workerB = join(base, "worker-b");
  const store = join(base, "checkpoints");
  const jobId = "01J00000000000000000000000";
  const channel = randomUUID();
  let host: Awaited<ReturnType<typeof openRecoveryHost>> | undefined;
  try {
    await mkdir(workerA);
    git(workerA, "init", "-q", "-b", "main");
    await writeFile(join(workerA, "tracked.txt"), "original\n");
    git(workerA, "add", "tracked.txt");
    git(workerA, "-c", "user.name=Fabric Test", "-c", "user.email=fabric@example.invalid", "commit", "-qm", "initial");
    await writeFile(join(workerA, "tracked.txt"), "staged change\n");
    git(workerA, "add", "tracked.txt");
    await writeFile(join(workerA, "tracked.txt"), "staged change\nunstaged change\n");
    await writeFile(join(workerA, "untracked.txt"), "untracked change\n");
    const before = await fingerprint(workerA);
    expect(before.status).toBe("MM tracked.txt\n?? untracked.txt\n");

    function checkpoint(...args: string[]) {
      return execFileSync(binary, args, { encoding: "utf8" }).trim();
    }
    const snapshot = checkpoint("capture", store, jobId, workerA);
    expect(snapshot).toMatch(/^[a-f0-9]{64}$/);

    host = await openRecoveryHost(worldDir);
    const originalPid = host.pid;
    const runId = await host.start(jobId, channel, "worker-a");
    const started = await host.observe(runId, 0);
    const acknowledge = {
      kind: "checkpoint", attempt: started.attempt.number,
      artifact: { format: "fabric", snapshot },
    } as const;
    await host.send(runId, `${channel}:0`, acknowledge);
    const ack = await host.observe(runId, 1);
    expect(ack.outcome).toBe("acknowledged");
    expect(ack.checkpoint?.digest).toBe(snapshot);
    expect(await host.stop("SIGKILL")).toBe("SIGKILL");
    await rm(workerA, { recursive: true });

    host = await openRecoveryHost(worldDir);
    const replacementPid = host.pid;
    expect(replacementPid).not.toBe(originalPid);
    expect(await host.status(runId)).toBe("running");
    expect(await host.observe(runId, 1)).toEqual(ack);

    await host.send(runId, `${channel}:1`, { kind: "replace", attempt: 1, worker: "worker-b" });
    const replaced = await host.observe(runId, 2);
    expect(replaced.outcome).toBe("replaced");
    expect(replaced.checkpoint).toEqual(ack.checkpoint);
    if (replaced.checkpoint?.format !== "fabric") throw new Error("Replacement is missing its Fabric snapshot");
    const restoredSnapshot = checkpoint("restore", store, jobId, replaced.checkpoint.snapshot, workerB);
    const after = await fingerprint(workerB);
    expect(after).toEqual(before);

    await host.send(runId, `${channel}:2`, acknowledge);
    const duplicate = await host.observe(runId, 3);
    await host.send(runId, `${channel}:3`, { kind: "publish", attempt: 1, digest: snapshot });
    const stale = await host.observe(runId, 4);
    await host.send(runId, `${channel}:4`, { kind: "publish", attempt: replaced.attempt.number, digest: restoredSnapshot });
    const published = await host.observe(runId, 5);
    expect(published.outcome).toBe("published");
    expect(await host.result(runId)).toEqual(published);
    expect(await host.status(runId)).toBe("completed");

    const observations = [started, ack, replaced, duplicate, stale, published];
    const recovery = {
      stableJobId: observations.every((event) => event.jobId === jobId),
      replacementStartsFromAcknowledgedCheckpoint: restoredSnapshot === ack.checkpoint?.digest,
      distinctReplacementAttempt: replaced.attempt.number === 2 && replaced.attempt.worker === "worker-b",
      staleAttemptRejected: stale.outcome === "stale",
      acceptedCheckpointCount: observations.filter((event) => event.outcome === "acknowledged").length,
      sameRetryConverges: duplicate.outcome === "duplicate" &&
        duplicate.attempt.number === replaced.attempt.number && duplicate.checkpoint?.digest === snapshot,
    };
    expect(recovery).toEqual(contract);

    const receiptPath = process.env.FABRIC_RECOVERY_RECEIPT;
    if (receiptPath) {
      await writeFile(receiptPath, JSON.stringify({
        runId, jobId, snapshot, originalPid, replacementPid,
        workerA: started.attempt, workerB: replaced.attempt,
        gitStatus: after.status, gitHead: after.head, recovery,
      }, null, 2) + "\n");
    }
  } finally {
    await host?.stop();
    await rm(base, { recursive: true, force: true });
  }
}, 180_000);
