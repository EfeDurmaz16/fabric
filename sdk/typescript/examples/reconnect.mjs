// Copy this script into an application that installed @fabric-jobs/client.
import { readFileSync } from "node:fs";
import { rename, rm, writeFile } from "node:fs/promises";
import { randomUUID } from "node:crypto";
import { Counter, FabricJobs, JobId } from "@fabric-jobs/client";

const [endpoint, caFile, stateFile, initialJob, ...extra] = process.argv.slice(2);
if (!endpoint || !caFile || !stateFile || extra.length) {
  throw new Error("Usage: node reconnect.mjs ENDPOINT CA_FILE STATE_FILE [JOB_ID] < read.token");
}
const origin = new URL(endpoint).origin;
let state;
try {
  state = JSON.parse(readFileSync(stateFile, "utf8"));
} catch (error) {
  if (error.code !== "ENOENT") throw error;
}
if (state !== undefined && (state === null || state.version !== 1 || state.origin !== origin)) {
  throw new Error("Reconnect state belongs to another gateway or uses an unsupported format");
}
const jobId = JobId.parse(state === undefined ? initialJob : state.job);
if (initialJob !== undefined && JobId.parse(initialJob) !== jobId) {
  throw new Error("Reconnect state already belongs to another job");
}
const cursor = state === undefined || state.cursor === null ? null : Counter.parse(state.cursor);
const jobs = new FabricJobs({
  endpoint,
  ca: readFileSync(caFile),
  token: readFileSync(0, "utf8").trim(),
});

const { job } = await jobs.inspect(jobId);
const page = await jobs.watch(jobId, { after: cursor, waitMs: 0 });
const attempts = job.attempts.map(({ attempt, generation, status, initial_checkpoint }) => ({
  attempt, generation, status, initialCheckpoint: initial_checkpoint ?? null,
}));

// Only advance after delivering the whole page to stdout. A crash after output
// and before rename can replay that page; callers can deduplicate by job and seq.
await new Promise((resolve, reject) => {
  const output = {
    job: jobId, after: cursor, next: page.next, lagged: page.lagged, closed: page.closed, attempts, events: page.events,
  };
  process.stdout.write(JSON.stringify(output) + "\n", (error) => error ? reject(error) : resolve());
});
const temporary = `${stateFile}.${randomUUID()}.tmp`;
try {
  await writeFile(temporary, JSON.stringify({ version: 1, origin, job: jobId, cursor: page.next }) + "\n", {
    flag: "wx", mode: 0o600,
  });
  await rename(temporary, stateFile);
} finally {
  await rm(temporary, { force: true });
}
