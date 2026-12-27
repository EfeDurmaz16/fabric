// The SDK against a real `fabric serve`: a job made, listed, read, decided
// and suspended over the client API, a refusal read as typed data, and a
// hello of another api answered `incompatible`. It needs FABRIC_BIN, the
// path to a built `fabric` binary; without it the suite is skipped.

import { afterAll, beforeAll, describe, expect, setDefaultTimeout, test } from "bun:test";
import { type ChildProcess, execFileSync, spawn } from "node:child_process";
import { createSocket } from "node:dgram";
import { once } from "node:events";
import { existsSync, readFileSync, mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { createConnection, createServer } from "node:net";
import { delimiter, dirname, join } from "node:path";

import { fleet, FleetError } from "../src/fleet.ts";
import {
  API_VERSION,
  ClientEnv,
  createFrameDecoder,
  type DoctorReport,
  decodeJson,
  encodeFrame,
  Epoch,
  FabricClient,
  FabricJobs,
  followProgress,
  HelloAnswer,
  JobId,
  type KnownEvent,
  newOperationKey,
  NoDaemonError,
  RefusedError,
  SystemPath,
  type Welcome,
} from "../src/index.ts";

const BIN = process.env["FABRIC_BIN"] ?? "";
const GOAL = "fix the flaky test";
const START_TIMEOUT_MS = 30_000;

if (BIN === "") {
  console.warn("e2e: FABRIC_BIN is not set, so the end-to-end suite against a real daemon is skipped");
}

setDefaultTimeout(120_000);

/** What the suite shares: one daemon's directories, a client of it and what it said first. */
type World = {
  home: string;
  repo: string;
  socketPath: string;
  client: FabricClient;
  welcome: Welcome;
  job?: JobId;
};

let world: World | undefined;
/** What afterAll stops and removes, set as soon as it exists so a failed start is cleaned up too. */
let started: { root: string; daemon?: ChildProcess } | undefined;

function the(): World {
  if (world === undefined) {
    throw new Error("the daemon did not start");
  }
  return world;
}

function theJob(): JobId {
  const { job } = the();
  if (job === undefined) {
    throw new Error("no job was made");
  }
  return job;
}

function git(cwd: string, ...args: string[]): void {
  execFileSync(
    "git",
    ["-c", "user.name=fabric", "-c", "user.email=fabric@example.com", "-c", "commit.gpgsign=false", ...args],
    { cwd, env: { ...process.env, GIT_CONFIG_GLOBAL: "/dev/null" }, stdio: "ignore" },
  );
}

function makeRepo(repo: string): void {
  mkdirSync(join(repo, "src"), { recursive: true });
  writeFileSync(join(repo, "README.md"), "hello\n");
  writeFileSync(join(repo, "src", "greet.txt"), "hello, world\n");
  git(repo, "init", "-q", "-b", "main");
  git(repo, "add", "-A");
  git(repo, "commit", "-q", "-m", "first");
}

/** A `PATH` that holds git and the base system, and nothing of the user's shell. */
function daemonPath(): string {
  const gitDir = (process.env["PATH"] ?? "")
    .split(delimiter)
    .find((dir) => dir !== "" && existsSync(join(dir, "git")));
  return [...(gitDir === undefined ? [] : [gitDir]), "/usr/bin", "/bin"].join(delimiter);
}

/** A loopback port free for both TCP and UDP, since the node listens on QUIC and on TCP. */
async function freePort(): Promise<number> {
  for (let attempt = 0; attempt < 50; attempt += 1) {
    const server = createServer();
    server.listen(0, "127.0.0.1");
    await once(server, "listening");
    const address = server.address();
    server.close();
    if (address === null || typeof address === "string") {
      continue;
    }
    const udp = createSocket("udp4");
    const bound = await new Promise<boolean>((resolve) => {
      udp.once("error", () => resolve(false));
      udp.bind(address.port, "127.0.0.1", () => resolve(true));
    });
    udp.close();
    if (bound) {
      return address.port;
    }
  }
  throw new Error("no loopback port is free for both TCP and UDP");
}

/** The daemon's welcome once its socket answers; only a socket not yet there is waited for. */
async function waitForHello(client: FabricClient, daemon: ChildProcess, output: () => string): Promise<Welcome> {
  const deadline = Date.now() + START_TIMEOUT_MS;
  for (;;) {
    if (daemon.exitCode !== null || daemon.signalCode !== null) {
      throw new Error(`the daemon exited before it answered:\n${output()}`);
    }
    try {
      return await client.hello();
    } catch (error) {
      if (!(error instanceof NoDaemonError) || Date.now() > deadline) {
        throw new Error(`the daemon did not welcome the client: ${String(error)}\n${output()}`, { cause: error });
      }
    }
    await new Promise((resolve) => setTimeout(resolve, 100));
  }
}

function installCodex(home: string): void {
  // Prepend a private fixture. Neither the planner nor the worker uses a model.
  writeFileSync(join(home, "codex"), `#!/bin/sh
set -eu
if [ "$1" = --version ]; then echo "codex-cli 0.155.1"; exit; fi
if [ "$1" = login ]; then exit; fi
test "$1" = exec
if [ "$2" = --sandbox ]; then
  cat >/dev/null
  while [ "$1" != --output-last-message ]; do shift; done
  echo '{"goals":["Change greeting","Document greeting"]}' > "$2"
  exit
fi
while [ "$1" != -- ]; do shift; done
case "$2" in
  "Change greeting") echo updated >src/greet.txt ;;
  "Document greeting") echo documented >README.md ;;
  *) exit 2 ;;
esac
id=$(basename "$(dirname "$(pwd -P)")")
d="$HOME/.codex/sessions/2026/10/21"
mkdir -p "$d"
printf '{"type":"session_meta","payload":{"id":"%s","cwd":"%s","cli_version":"0.155.1"}}\\n' "$id" "$(pwd -P)" >"$d/rollout-2026-10-21T10-00-00-$id.jsonl"
printf '{"type":"thread.started","thread_id":"%s"}\\n' "$id"
echo '{"type":"turn.started"}'
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}'
`, { mode: 0o700 });
}

describe.skipIf(BIN === "")("against a real fabric daemon", () => {
  beforeAll(async () => {
    // Under /tmp, resolved, so the socket path stays within the 104 bytes a
    // unix socket allows on macOS and the job root is the path the node computes.
    const root = realpathSync(mkdtempSync("/tmp/fsdke"));
    started = { root };
    const home = join(root, "home");
    const state = join(root, "state");
    const repo = join(root, "repo");
    mkdirSync(home, { mode: 0o700 });
    mkdirSync(state, { mode: 0o700 });
    makeRepo(repo);
    installCodex(home);
    const port = await freePort();
    const env: Record<string, string> = { HOME: home, FABRIC_HOME: state, PATH: home + delimiter + daemonPath() };
    const level = process.env["FABRIC_LOG"];
    if (level !== undefined) {
      env["FABRIC_LOG"] = level;
    }
    const daemon = spawn(BIN, ["serve", "--listen", `127.0.0.1:${port}`], {
      env,
      stdio: ["ignore", "pipe", "pipe"],
    });
    started.daemon = daemon;
    let log = "";
    daemon.stdout?.on("data", (chunk: Buffer) => {
      log += chunk.toString();
    });
    daemon.stderr?.on("data", (chunk: Buffer) => {
      log += chunk.toString();
    });
    const output = (): string => log;
    const socketPath = join(state, "fabric.sock");
    const client = new FabricClient({ socketPath, name: "fabric-sdk-typescript-e2e/0.1.0" });
    const welcome = await waitForHello(client, daemon, output);
    world = { home, repo, socketPath, client, welcome };
  });

  afterAll(async () => {
    if (started === undefined) {
      return;
    }
    const { daemon, root } = started;
    if (daemon !== undefined && daemon.exitCode === null && daemon.signalCode === null) {
      const exited = once(daemon, "exit");
      daemon.kill("SIGTERM");
      const killer = setTimeout(() => daemon.kill("SIGKILL"), 10_000);
      await exited;
      clearTimeout(killer);
    }
    rmSync(root, { recursive: true, force: true });
  });

  test("node_id names the node the welcome named", async () => {
    const { client, welcome } = the();
    const identity = await client.nodeId();
    expect(identity.node).toBe(welcome.node);
  });

  test("job_list is empty on a new node", async () => {
    const list = await the().client.jobList();
    expect(list.jobs).toHaveLength(0);
    expect(list.closed).toHaveLength(0);
  });

  test("job_new makes a job at epoch 1 rooted under the home", async () => {
    const { client, home, repo } = the();
    const created = await client.jobNew(SystemPath.parse(repo), GOAL, { kind: "claude_code" });
    expect<number>(created.epoch).toBe(1);
    expect(created.root).toBe(join(home, "fabric", "jobs", created.job, "work"));
    expect(created.repo).toBe(repo);
    expect(created.harness).toStrictEqual({ kind: "claude_code" });
    the().job = created.job;
  });

  test("job_list shows the job with this node as its owner", async () => {
    const list = await the().client.jobList();
    expect(list.jobs).toHaveLength(1);
    expect(list.jobs[0]).toMatchObject({ job: theJob(), standing: "owner", epoch: 1, goal: GOAL });
  });

  test("job_status says owner, a live workspace and no harness", async () => {
    const { client, home, welcome } = the();
    const status = await client.jobStatus(theJob());
    expect(status).toMatchObject({
      job: theJob(),
      node: welcome.node,
      owner: welcome.node,
      epoch: 1,
      goal: GOAL,
      view: { kind: "owner" },
      workspace: {
        root: join(home, "fabric", "jobs", theJob(), "work"),
        state: { kind: "current", marker: { kind: "live" } },
      },
      process: { kind: "not_running" },
    });
    expect(status.snapshot).toBeUndefined();
  });

  test("job_log starts with the created record", async () => {
    const { client, welcome } = the();
    const log = await client.jobLog(theJob());
    expect(log.records[0]?.event).toMatchObject({
      kind: "created",
      created_by: welcome.node,
      harness: { kind: "claude_code" },
      goal: GOAL,
    });
  });

  test("job_decide records the approval with its note", async () => {
    expect(await the().client.jobDecide(theJob(), "approve", "ship it")).toBe("approved: ship it");
  });

  test("job_suspend reports its steps as events and returns the snapshot they name", async () => {
    const events: KnownEvent[] = [];
    const suspended = await the().client.jobSuspend(theJob(), { onEvent: (event) => events.push(event) });
    const published = events.find((event) => event.kind === "snapshot_published");
    expect(published).toMatchObject({ kind: "snapshot_published", snapshot: suspended.snapshot });
    expect(events.at(-1)).toStrictEqual({ kind: "suspended", snapshot: suspended.snapshot, epoch: Epoch.parse(1) });
    const status = await the().client.jobStatus(theJob());
    // No harness ran, so the snapshot holds no session to continue.
    expect(status.snapshot).toStrictEqual({
      id: suspended.snapshot,
      suspended: true,
      session: { kind: "not_captured" },
    });
    const log = await the().client.jobLog(theJob());
    expect(log.records.map((record) => record.event.kind)).toStrictEqual([
      "created",
      "decision_recorded",
      "snapshot_published",
      "suspended",
    ]);
  });

  test("a job the node does not know is refused as not_owner with the reason unknown_job", async () => {
    const unknown = JobId.parse("7ZZZZZZZZZZZZZZZZZZZZZZZZZ");
    let refused: unknown;
    try {
      await the().client.jobStatus(unknown);
    } catch (error) {
      refused = error;
    }
    expect(refused).toBeInstanceOf(RefusedError);
    expect(refused).toMatchObject({ kind: "not_owner", reason: { code: "unknown_job", job: unknown } });
  });

  // The node measures in the environment the client sends, not its own (review finding on PR #8).
  // Without one it measures in the last one a client sent, or its own until a client sends one, as
  // it does for a peer (review finding on PR #13). No earlier test sends an environment.
  test("doctor measures with the client's roots, and without them with the last a client sent", async () => {
    const { client, home } = the();
    const cargoHome = (report: DoctorReport): string | undefined =>
      report.kind === "facts" ? report.facts.find((fact) => fact.name === "cargo.home")?.value : undefined;
    const env = ClientEnv.parse({ path: daemonPath().split(delimiter), roots: { cargo_home: "/x/cargo" } });
    expect(cargoHome(await client.doctor())).toBe(join(home, ".cargo"));
    expect(cargoHome(await client.doctor({ env }))).toBe("/x/cargo");
    expect(cargoHome(await client.doctor())).toBe("/x/cargo");
  });

  test("managed_create answers the same operation for the same key, and conflicts for another command", async () => {
    const { client, repo } = the();
    const operationKey = newOperationKey();
    const made = await client.managedCreate(SystemPath.parse(repo), GOAL, { kind: "codex" }, { operationKey });
    expect(made).toMatchObject({ operation_key: operationKey, replayed: false });
    expect(made.job).toMatchObject({ revision: "1", generation: "1", state: "active", goal: GOAL });
    const again = await client.managedCreate(SystemPath.parse(repo), GOAL, { kind: "codex" }, { operationKey });
    expect(again).toMatchObject({ operation: made.operation, replayed: true, job: { job: made.job.job } });
    let refused: unknown;
    try {
      await client.managedCreate(SystemPath.parse(repo), "another goal", { kind: "codex" }, { operationKey });
    } catch (error) {
      refused = error;
    }
    expect(refused).toMatchObject({ kind: "failed", reason: { code: "operation_conflict", operation_key: operationKey } });
    const list = await client.managedList();
    expect(list.jobs.map((job) => job.job)).toContain(made.job.job);
    const cancelled = await client.managedCancel(made.job.job, "done", { expectedRevision: made.job.revision });
    expect(cancelled.job).toMatchObject({ state: "cancelled", revision: "2" });
    expect(await client.managedStatus(made.job.job)).toMatchObject({ kind: "managed_status", state: "cancelled" });
  });

  test("the facade reaches this node's own authority through facade_call", async () => {
    const { client, welcome } = the();
    const minted = await client.facadeMint("sdk-e2e", "any", "any", Date.now() + 600_000, { allow: ["submit", "inspect", "watch", "cancel"] });
    expect(minted.bearer).toMatch(/^[0-9a-f]{64}$/);
    const operationKey = newOperationKey();
    const accepted = await client.facadeCall(welcome.node, {
      type: "submit",
      token: minted.bearer,
      key: operationKey,
      submit: { goal: "submitted over the facade", harness: { kind: "codex" }, acceptance: [], source: { kind: "empty" } },
    });
    if (accepted.type !== "accepted") throw new Error(`not accepted: ${JSON.stringify(accepted)}`);
    expect(accepted).toMatchObject({ key: operationKey, replayed: false, revision: "1" });
    const again = await client.facadeCall(welcome.node, {
      type: "submit",
      token: minted.bearer,
      key: operationKey,
      submit: { goal: "submitted over the facade", harness: { kind: "codex" }, acceptance: [], source: { kind: "empty" } },
    });
    expect(again).toMatchObject({ type: "accepted", replayed: true, job: accepted.job });
    const inspected = await client.facadeCall(welcome.node, { type: "inspect", token: minted.bearer, job: accepted.job });
    if (inspected.type !== "inspection") throw new Error(`not an inspection: ${JSON.stringify(inspected)}`);
    expect(inspected.inspection.job).toMatchObject({ job: accepted.job, goal: "submitted over the facade" });
    expect(inspected.inspection.job.tasks[0]?.class).toBe("harness");
    let facadeJob = inspected.inspection.job;
    let local = await client.managedInspect(accepted.job);
    // Background placement can advance the job between the two reads.
    for (let retry = 0; retry < 5 && local.job.revision !== facadeJob.revision; retry++) {
      const refreshed = await client.facadeCall(welcome.node, { type: "inspect", token: minted.bearer, job: accepted.job });
      if (refreshed.type !== "inspection") throw new Error(`not an inspection: ${JSON.stringify(refreshed)}`);
      facadeJob = refreshed.inspection.job;
      local = await client.managedInspect(accepted.job);
    }
    expect(local.job).toStrictEqual(facadeJob);
    const preview = await client.managedPlacementPlan(accepted.job);
    expect(preview).toMatchObject({ job: accepted.job, kind: "managed_placement_plan" });
    expect(preview.candidates).toHaveLength(1);
    expect(preview.candidates[0]).toMatchObject({ node: welcome.node });
    const events = await client.facadeCall(welcome.node, {
      type: "watch",
      token: minted.bearer,
      job: accepted.job,
      after: null,
      wait_ms: 0,
    });
    if (events.type !== "events") throw new Error(`not events: ${JSON.stringify(events)}`);
    expect(events.events[0]?.event.kind).toBe("command_accepted");
    expect(events.lagged).toBe(false);
    const revoked = await client.facadeRevoke(minted.token_id);
    expect(revoked.revoked).toBe(true);
    const refused = await client.facadeCall(welcome.node, { type: "inspect", token: minted.bearer, job: accepted.job });
    expect(refused).toMatchObject({ type: "refused", refusal: { code: "unauthorized", reason: "revoked" } });
  });

  test("job client reconnects its scoped observer and uses an explicit key for every effect", async () => {
    const { client, socketPath, welcome } = the();
    const authority = welcome.node;
    const until = Date.now() + 60_000;
    const writer = await client.facadeMint("sdk-submitter", "any", "any", until, { allow: ["submit", "cancel"] });
    const jobs = new FabricJobs({ socketPath, authority, token: writer.bearer });
    const spec = { goal: "job client smoke", source: { kind: "empty" } as const, harness: { kind: "codex" } as const, acceptance: [] };
    const submitKey = newOperationKey();
    const { job, operation } = await jobs.submit(spec, { key: submitKey });
    expect(await jobs.submit(spec, { key: submitKey })).toMatchObject({ job, operation, replayed: true });

    const grant = await client.facadeMint("sdk-observer", [job], [authority], until);
    const connect = () => new FabricJobs({ socketPath, authority, token: grant.bearer });
    expect((await connect().inspect(job)).job.job).toBe(job);
    const before = await connect().watch(job, { waitMs: 0 });
    expect(before.events.length).toBeGreaterThan(0);
    const stream = followProgress(connect(), job);
    const submitted = (await stream.next()).value!;
    expect(submitted.kind).toBe("submitted");
    await stream.return();
    const epoch = await connect().inspect(job);
    const readOnlyKey = newOperationKey();
    for (const call of [
      () => connect().cancel(job, { key: readOnlyKey, reason: "done" }),
      () => connect().checkpoint(job, { key: readOnlyKey }),
      () => connect().move(job, { key: readOnlyKey, pin: authority }),
    ]) {
      await expect(call()).rejects.toMatchObject({ refusal: { code: "scope", reason: "operation" } });
    }

    const cancelKey = newOperationKey();
    expect(await jobs.cancel(job, { key: cancelKey, reason: "done" })).toMatchObject({ job, key: cancelKey });
    const milestones = [];
    for await (const update of followProgress(connect(), job, { cursor: submitted.cursor })) {
      milestones.push(update.kind);
    }
    expect(milestones).toContain("cancelled");
    expect(milestones).not.toContain("submitted");
    const after = await connect().watch(job, { after: before.next, waitMs: 0 });
    expect(after.events.length).toBeGreaterThan(0);
    expect(BigInt(after.events[0]!.seq)).toBeGreaterThan(BigInt(before.next!));
    expect((await connect().inspect(job)).job.revision).not.toBe(epoch.job.revision);
    await client.facadeRevoke(grant.token_id);
    await expect(connect().inspect(job)).rejects.toMatchObject({ refusal: { code: "unauthorized", reason: "revoked" } });
  });

  test("fleet owner reviews a batch, verifies in a copy and applies with a second digest", async () => {
    const { client, home, repo, socketPath } = the();
    // Restore the fixture path after the doctor test changed the node's cached environment.
    await client.doctor({ env: ClientEnv.parse({ path: [home, ...daemonPath().split(delimiter)], roots: {} }) });
    writeFileSync(join(repo, ".git/fabric-scope.json"),
      JSON.stringify({ goals: [["src/greet.txt"], ["README.md"]] }), { mode: 0o600 });
    const f = fleet({
      cwd: repo, binary: BIN,
      env: { HOME: home, FABRIC_HOME: dirname(socketPath), PATH: home + delimiter + daemonPath() },
    });
    const plan = await f.plan("--approve x; touch injected", { agents: 2, model: "test-model" });
    expect(plan.goals).toEqual(["Change greeting", "Document greeting"]);
    expect(existsSync(join(repo, "injected"))).toBe(false);
    const route = await f.route(plan.digest, {
      primary: "fab1aeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaq", eligibleGoals: [2], replaySafe: true,
    });
    expect(route.scope?.goals).toEqual([["src/greet.txt"], ["README.md"]]);
    expect(route.automatic?.goal_indices).toEqual([1]);
    // Deliberately approve only the ordinary plan. No provider is configured.
    const batch = await f.run({ approve: plan.digest });
    expect(batch.jobs).toHaveLength(2);
    expect(await f.run({ approve: plan.digest })).toEqual(batch);
    const deadline = Date.now() + 30_000;
    for (;;) {
      const { outcomes } = await f.inspect(batch.batch);
      if (outcomes.every(row => row.state === "succeeded")) break;
      if (Date.now() > deadline || outcomes.some(row => row.state === "failed" || row.diagnostic?.reason === "harness_unavailable")) {
        throw new Error(JSON.stringify(outcomes));
      }
      await Bun.sleep(150);
    }
    const file = join(repo, ".git/fabric-verify");
    writeFileSync(file, "grep -q updated src/greet.txt && grep -q documented README.md\n", { mode: 0o600 });
    const preview = await f.preview(batch);
    expect(preview.patch).toContain("documented");
    await expect(f.apply(batch, { approve: preview.digest })).rejects.toBeInstanceOf(FleetError);
    const verified = await f.verify(batch, { approve: preview.digest });
    expect(verified.verification?.status).toBe("passed");
    expect(readFileSync(join(repo, "README.md"), "utf8")).toBe("hello\n");
    expect((await f.apply(batch, { approve: verified.digest })).applied).toBe(true);
    expect(readFileSync(join(repo, "README.md"), "utf8")).toBe("documented\n");
  });

  test("a hello of another api version is answered incompatible", async () => {
    const socket = createConnection({ path: the().socketPath });
    await once(socket, "connect");
    socket.write(encodeFrame({ api: 999, client: "fabric-sdk-typescript-e2e/0.1.0" }));
    const decoder = createFrameDecoder();
    const body = await new Promise<Uint8Array>((resolve, reject) => {
      socket.on("data", (chunk: Buffer) => {
        decoder.push(chunk);
        const frame = decoder.next();
        if (frame !== undefined) {
          resolve(frame);
        }
      });
      socket.on("error", reject);
      socket.on("close", () => reject(new Error("the node closed before it answered the hello")));
    });
    socket.destroy();
    expect(HelloAnswer.parse(decodeJson(body))).toMatchObject({ type: "incompatible", api: API_VERSION });
  });
});
