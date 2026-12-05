// Run with Node 22 in an application with @fabric-jobs/client installed.
import { createHash } from "node:crypto";
import { existsSync, readFileSync, realpathSync } from "node:fs";
import { pathToFileURL } from "node:url";
import { setTimeout as delay } from "node:timers/promises";

const digest = (text) => createHash("sha256").update(text, "utf8").digest("hex");
const capability = "fixture-echo";
const harness = { kind: "acp", program: "fabric-fake-agent", args: [] };

// The worker is chosen by the operator, outside the request. Only these two
// public fixtures may leave the caller. No parent workspace or token is input.
export function checkRequest(request) {
  if (!request || Object.keys(request).sort().join(",") !== "capability,input,output,parent" ||
      request.capability !== capability || request.output !== "status-only" ||
      !["amber fox", "blue jay"].includes(request.input) || typeof request.parent !== "string" ||
      !/^[0-7][0-9A-HJKMNP-TV-Z]{25}$/.test(request.parent)) {
    throw new Error("Unsupported capability, input, parent or output constraint");
  }
}

export async function runStep(jobs, worker, request, { polls = 60, interval = 500 } = {}) {
  return executeStep(jobs, worker, request, { polls, interval });
}

export async function executeStep(jobs, worker, request, { polls = 60, interval = 500, route } = {}) {
  checkRequest(request);
  await jobs.inspect(request.parent);
  const inputDigest = digest(request.input);
  const goal = JSON.stringify({ capability, input: request.input, inputDigest });
  const identity = [request.parent, worker, goal, request.output];
  if (route) identity.push(route);
  const key = digest(JSON.stringify(identity));
  const accepted = await jobs.submit({
    goal, harness, acceptance: [], source: { kind: "empty" },
    policy: { pin: worker, recovery: "block" },
  }, { key });
  for (let i = 0; i < polls; i++) {
    const { job, parked, placements } = await jobs.inspect(accepted.job);
    if (job.job !== accepted.job || job.goal !== goal || job.harness.kind !== harness.kind ||
        job.harness.program !== harness.program || job.harness.args.length !== 0) {
      throw new Error("Child intent differs from requested step");
    }
    if (parked && placements.at(-1)?.chosen === null) throw new Error("The requested worker is ineligible");
    const attempt = job.attempts.findLast((a) => a.task === job.primary_task);
    if (attempt?.status === "succeeded" && job.state !== "cancelled") {
      if (job.attempts.length !== 1 || placements.length !== 1 ||
          placements[0].chosen !== worker ||
          !placements[0].candidates.some((c) => c.node === worker && c.verdict.eligible)) {
        throw new Error("Cannot attribute the result to the requested worker");
      }
      const receipt = { parent: request.parent, child: job.job, attempt: attempt.attempt,
        worker, capability, inputDigest, status: "succeeded" };
      if (!route) return receipt;
      if (attempt.assigned_runner !== worker || attempt.generation !== job.generation ||
          !/^[1-9][0-9]*$/.test(attempt.generation ?? "") ||
          !/^[1-9][0-9]*$/.test(attempt.running_observation_seq ?? "")) {
        throw new Error("The current generation has no accepted running observation on the approved runner");
      }
      return { ...receipt, generation: attempt.generation, runningObservationSeq: attempt.running_observation_seq };
    }
    if (job.state !== "active" || ["lost", "unknown", "failed", "cancelled"].includes(attempt?.status)) {
      throw new Error("Child ended without an accepted result");
    }
    if (i + 1 < polls) await delay(interval);
  }
  throw new Error("Polling expired. Repeat the identical request to observe the same job.");
}

if (process.argv[1] && existsSync(process.argv[1]) && import.meta.url === pathToFileURL(realpathSync(process.argv[1])).href) {
  const [socketPath, authority, target, ...args] = process.argv.slice(2);
  const pooled = target === "--pool";
  if (!socketPath || !authority || !target || args.length !== (pooled ? 3 : 1)) {
    throw new Error("Usage: node run.mjs SOCKET AUTHORITY (WORKER | --pool INVENTORY.json BINDINGS.sqlite) REQUEST.json < token");
  }
  const { FabricJobs, NodeId } = await import("@fabric-jobs/client");
  const jobs = new FabricJobs({ socketPath, authority: NodeId.parse(authority), token: readFileSync(0, "utf8").trim() });
  const request = JSON.parse(readFileSync(args.at(-1), "utf8"));
  checkRequest(request);
  let worker;
  if (pooled) {
    const { chooseWorker } = await import("./pool.mjs");
    worker = chooseWorker(args[1], authority, JSON.parse(readFileSync(args[0], "utf8")), request);
  } else {
    worker = NodeId.parse(target);
  }
  console.log(JSON.stringify(await runStep(jobs, worker, request)));
}
