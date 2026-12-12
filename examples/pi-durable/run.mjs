// Three TLS nodes with independent homes and a shared local Capsule installation.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { setTimeout as delay } from "node:timers/promises";

const args = process.argv.slice(2);
const check = args[0] === "--check";
if (check) args.shift();
const [pkg, image = "node@sha256:be979e5523c76fa4d5ca4ebd3099078f220aa47ec39c48ad5b5df9314debd6eb"] = args;
function fail(message) {
  console.error("Pi preflight: " + message);
  process.exit(1);
}
if (!pkg || pkg.startsWith("-") || args.length > 2 || !/^[a-z0-9][a-z0-9./:_-]*@sha256:[0-9a-f]{64}$/.test(image)) {
  fail("Usage: node run.mjs [--check] CAPSULE_PACKAGE [IMAGE@sha256:DIGEST]");
}
const [major, minor] = process.versions.node.split(".").map(Number);
if (major < 22 || (major === 22 && minor < 19)) fail("Use Node 22.19 or newer.");
const capsule = resolve(pkg);
const entry = join(capsule, "dist/index.js");
if (!existsSync(entry)) fail("Build @capsule-sdk/pi-durable and pass the path to its packages/pi-durable directory.");
if (!existsSync(join(capsule, "node_modules/@earendil-works/pi-ai"))) {
  fail("Install Capsule with dev dependencies using pnpm install --frozen-lockfile.");
}
const { cleanupWorkspace, workspaceStatus, openWorkspace } = await import(pathToFileURL(entry).href)
  .catch(() => fail("Cannot load Capsule. Rebuild the pinned workspace and its dependencies."));
if (![cleanupWorkspace, workspaceStatus, openWorkspace].every(fn => typeof fn === "function")) {
  fail("Missing Capsule workspace APIs. Use the pinned Capsule revision.");
}
const fabric = resolve(process.env.FABRIC_BIN ?? "target/debug/fabric");
function probe(binary, argv, hint) {
  try {
    return execFileSync(binary, argv, { encoding: "utf8", timeout: 15000, stdio: ["ignore", "pipe", "pipe"] }).trim();
  } catch {
    fail(hint);
  }
}
probe(fabric, ["--version"], "Build Fabric or set FABRIC_BIN.");
const host = process.env.DOCKER_HOST ?? probe("docker", ["context", "inspect", "--format", "{{.Endpoints.docker.Host}}"], "Install Docker and select a local context.");
if (!host.startsWith("unix:///")) fail("Select a local Docker socket.");
process.env.DOCKER_HOST = host;
delete process.env.DOCKER_CONTEXT;
probe("docker", ["version", "--format", "{{.Server.Version}}"], "Start the local Docker engine.");
const os = probe("docker", ["image", "inspect", "--format", "{{.Os}}", image], "Pull the image first: docker pull " + image);
if (os !== "linux") fail("Use a Linux Docker image.");
if (check) {
  console.log(JSON.stringify({ ready: true, image }));
  process.exit(0);
}
const docker = (...args) => execFileSync("docker", args, { encoding: "utf8", timeout: 15000 }).trim();
process.umask(0o077);
const root = mkdtempSync("/tmp/pi-fabric-");
const nodes = [];
const read = (name) => JSON.parse(readFileSync(join(root, name)));
const scope = randomUUID();
const identity = () => ({ scope, stateDir: join(root, "state"), conversationId: read("owner.json").conversationId });
let stopping = false;
for (const signal of ["SIGTERM", "SIGINT"]) process.on(signal, () => { stopping = true; });

async function until(label, predicate) {
  const deadline = Date.now() + 90000;
  while (!stopping && Date.now() < deadline) {
    if (existsSync(join(root, "fault"))) throw Error("Pi worker failed " + JSON.stringify(read("fault")));
    const value = predicate();
    if (value) return value;
    await delay(250);
  }
  throw Error("Interrupted or timed out waiting for " + label);
}

async function start(name) {
  const dir = join(root, name);
  const home = join(dir, "home");
  const state = join(dir, "state");
  mkdirSync(home, { recursive: true });
  mkdirSync(state);
  const env = { HOME: home, FABRIC_HOME: state, PATH: [root, dirname(process.execPath), "/usr/local/bin", "/opt/homebrew/bin", "/usr/bin", "/bin"].join(":") };
  if (name !== "authority") env.FABRIC_SECRET_PI_WORKSPACE = "local-demo";
  writeFileSync(join(state, "harness.toml"), '[acp.pi-workspace]\nstate_dir = ".pi-workspace"\n');
  const child = spawn(fabric, ["--json", "serve", "--listen", "127.0.0.1:0", "--wire", "tcp-tls"], { env });
  let failed = false;
  child.on("error", () => { failed = true; });
  nodes.push(child);
  let out = "";
  child.stdout.on("data", chunk => { out += chunk; });
  child.stderr.resume();
  const info = await until(name, () => {
    assert(!failed && child.exitCode === null && child.signalCode === null, "Node failed: " + name);
    return out.includes("\n") && JSON.parse(out.split("\n")[0]).node;
  });
  function cli(...args) {
    try {
      const result = execFileSync(fabric, ["--json", ...args], {
        env, encoding: "utf8", timeout: 20000, stdio: ["ignore", "pipe", "pipe"]
      });
      return result && JSON.parse(result);
    } catch {
      throw Error("Fabric command failed: " + args.slice(0, 2).join(" "));
    }
  }
  return { ...info, child, cli };
}

async function prove() {
  // Stage only the ACP executable and its local SDKs, outside every job snapshot.
  mkdirSync(join(root, "node_modules/@capsule-sdk"), { recursive: true });
  symlinkSync(capsule, join(root, "node_modules/@capsule-sdk/pi-durable"));
  symlinkSync(join(capsule, "node_modules/@earendil-works"), join(root, "node_modules/@earendil-works"));
  copyFileSync(join(import.meta.dirname, "worker.mjs"), join(root, "pi-workspace"));
  chmodSync(join(root, "pi-workspace"), 0o700);
  writeFileSync(join(root, "settings.json"), JSON.stringify({ scope, image, host }));
  const authority = await start("authority");
  const { cli } = authority;
  async function pair(name) {
    const worker = await start(name);
    worker.cli("node", "add", authority.node);
    cli("node", "add", worker.node, worker.listen);
    return worker;
  }
  const first = await pair("first");
  const job = cli("managed", "create", "--empty", "--goal", "Verify the Pi workspace",
    "--harness", "acp:pi-workspace", "--secret", "PI_WORKSPACE",
    "--recovery", "restart_from_acknowledged", "--operation-key", scope).operation.job.job;
  function inspect() {
    const { job: { attempts }, placements } = cli("managed", "inspect", job).job;
    const status = attempts.at(-1)?.status;
    assert(!["failed", "cancelled"].includes(status), "Attempt " + status);
    return { attempts, placements };
  }
  await until("Pi write", () => inspect().attempts[0]?.status === "running" && existsSync(join(root, "ready.json")));
  const proof = read("ready.json");
  assert.equal(inspect().placements[0].chosen, first.node);
  cli("managed", "checkpoint", job, "--operation-key", scope + "-cut");
  const events = () => cli("audit", "export").records.filter(row => row.type === "event").map(row => row.kind);
  await until("acknowledgement", () => {
    const list = events();
    assert(!list.includes("handoff_blocked"), "Checkpoint refused");
    return list.includes("checkpoint_acknowledged");
  });
  const second = await pair("second");
  writeFileSync(join(root, "reopen"), "");
  await until("active writer", () => existsSync(join(root, "active")));
  assert.throws(() => workspaceStatus(identity()), /busy|lease unavailable/i);
  // Simulate loss of the worker and its agent, leaving the authority and Docker up.
  assert(first.child.kill("SIGKILL"));
  writeFileSync(join(root, "crash"), "kill");
  const { attempts, placements } = await until("automatic recovery", () => {
    const current = inspect();
    return current.attempts[1]?.status === "succeeded" && current;
  });
  assert.deepEqual(attempts.map(row => row.status), ["superseded", "succeeded"]);
  assert.equal(placements.at(-1).chosen, second.node);
  assert.equal(first.child.signalCode, "SIGKILL");
  assert.equal(attempts[0].assigned_runner, first.node);
  assert.equal(attempts[1].assigned_runner, second.node);
  assert.deepEqual(attempts.map(row => row.generation), ["1", "2"]);
  assert.equal(attempts[0].task, attempts[1].task);
  assert(attempts[1].initial_checkpoint);
  assert.equal(workspaceStatus(identity()).sandboxId, proof.sandboxId);
  assert.deepEqual(read("verified.json"), proof);
  const history = events();
  for (const kind of ["attempt_unavailable", "grant_superseded"]) assert(history.includes(kind));
  return { job, nodes: nodes.length, attempts, events: history, workspaceSha256: proof.digest,
    sameContainer: true, samePiEntry: true, concurrentLeaseRefused: true };
}

let report;
try {
  report = await prove();
} finally {
  writeFileSync(join(root, "stop"), "stop");
  await Promise.all(nodes.map(async child => {
    if (!child.pid || child.exitCode !== null || child.signalCode !== null) return;
    const closed = once(child, "close");
    child.kill();
    const timer = setTimeout(() => child.kill("SIGKILL"), 5000);
    await closed;
    clearTimeout(timer);
  }));
  if (existsSync(join(root, "owner.json"))) {
    assert.equal(await cleanupWorkspace(identity(), 0), false);
    if (report) {
      const remaining = docker("ps", "-aq", "--no-trunc", "--filter", "id=" + read("ready.json").sandboxId);
      assert.equal(remaining, "");
    }
  }
  rmSync(root, { recursive: true });
}
console.log(JSON.stringify({ ...report, cleaned: true }));
