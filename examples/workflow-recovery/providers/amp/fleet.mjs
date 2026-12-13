#!/usr/bin/env node
// Multi-host dispatch for self-hosted Amp Orbs, backed by Fabric checkpoints kept off-host.
//
// orb.mjs restores one checkpoint into one Orb on one host. This program lets any
// host that runs it take an Amp spawn for an ORB_ID: when the host has no live,
// current container for that Orb it claims the next generation, restores the
// newest checkpoint from the off-host directory, verifies it and bootstraps Amp.
// `checkpoint` (and every pause) ships the Orb's workspace off-host, fenced by
// generation, so a host that lost the Orb cannot overwrite the newer head.
import { execFileSync, spawn } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import {
  closeSync, copyFileSync, createReadStream, existsSync, fsyncSync, mkdirSync, openSync,
  readFileSync, readdirSync, renameSync, rmSync, writeFileSync, writeSync,
} from "node:fs";
import { basename, dirname, isAbsolute, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const work = "/fabric-workspace";
const workspace = `${work}/repo`;
const label = "org.fabric.amp.fleet";
const hex = /^[a-f0-9]{64}$/;
const orbPattern = /^amp-[a-zA-Z0-9-]{1,80}$/;
const jobPattern = /^[0-7][0-9A-HJKMNP-TV-Z]{25}$/;
const orbImage = "us-central1-docker.pkg.dev/amp-prod-0/amp-orb/amp-orb:latest";

function docker(...args) {
  // Keep tool arguments and output out of exception messages.
  try {
    return execFileSync("docker", args, { stdio: ["ignore", "pipe", "ignore"] }).toString().trim();
  } catch {
    throw new Error(`Docker ${args[0]} failed`);
  }
}

async function sha256(path) {
  const hash = createHash("sha256");
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest("hex");
}

const readJson = (path) => JSON.parse(readFileSync(path, "utf8"));
const now = () => new Date().toISOString();

function fsyncDir(dir) {
  const fd = openSync(dir, "r");
  try { fsyncSync(fd); } finally { closeSync(fd); }
}

// Write to a temporary name, fsync, rename, fsync the directory: a reader on another
// host sees the old file or the new one, never half of one.
function writeAtomic(path, data) {
  const tmp = `${path}.${randomUUID()}.part`;
  const fd = openSync(tmp, "wx", 0o600);
  try { writeSync(fd, data); fsyncSync(fd); } finally { closeSync(fd); }
  renameSync(tmp, path);
  fsyncDir(dirname(path));
}

function copyAtomic(from, to) {
  const tmp = `${to}.${randomUUID()}.part`;
  copyFileSync(from, tmp);
  const fd = openSync(tmp, "r");
  try { fsyncSync(fd); } finally { closeSync(fd); }
  renameSync(tmp, to);
  fsyncDir(dirname(to));
}

function settings() {
  const offhost = process.env.FABRIC_AMP_OFFHOST;
  const local = process.env.FABRIC_AMP_LOCAL;
  const host = process.env.FABRIC_AMP_HOST;
  const binary = process.env.FABRIC_CHECKPOINT_BIN;
  if (!offhost || !isAbsolute(offhost)) throw new Error("Set FABRIC_AMP_OFFHOST to an absolute directory every host can reach");
  if (!local || !isAbsolute(local)) throw new Error("Set FABRIC_AMP_LOCAL to an absolute directory on this host's own disk");
  if (!host || !/^[a-zA-Z0-9._-]{1,64}$/.test(host)) throw new Error("Set FABRIC_AMP_HOST to a short name for this host");
  if (!binary || !isAbsolute(binary)) throw new Error("Set FABRIC_CHECKPOINT_BIN to an absolute Linux checkpoint executable path");
  const fingerprint = resolve(process.env.FABRIC_WORKSPACE_FINGERPRINT ??
    fileURLToPath(new URL("../../workspace-fingerprint.mjs", import.meta.url)));
  if (!existsSync(fingerprint)) throw new Error("Fabric workspace fingerprint helper is missing");
  return {
    offhost, local, host, binary, fingerprint,
    image: process.env.FABRIC_AMP_IMAGE ?? orbImage,
    platform: process.env.FABRIC_AMP_PLATFORM ?? "linux/amd64",
  };
}

function orbPaths(s, orb, create = true) {
  if (!orbPattern.test(orb)) throw new Error("Invalid Amp Orb ID");
  const root = join(s.offhost, "orbs", orb);
  const paths = {
    root,
    generations: join(root, "generations"),
    checkpoints: join(root, "checkpoints"),
    restores: join(root, "restores"),
    head: join(root, "head.json"),
    localRoot: join(s.local, orb),
    receipt: join(s.local, orb, "receipt.json"),
    container: `fabric-amp-${s.host}-${orb}`,
  };
  if (create) {
    for (const dir of [paths.generations, paths.checkpoints, paths.restores, paths.localRoot]) {
      mkdirSync(dir, { recursive: true });
    }
  }
  return paths;
}

function currentGeneration(p) {
  const numbers = readdirSync(p.generations)
    .map((name) => /^(\d+)\.json$/.exec(name)).filter(Boolean).map((m) => Number(m[1]));
  return numbers.length ? Math.max(...numbers) : 0;
}

// Exclusive create of the next generation file. Two hosts that race both see EEXIST
// on the same number and only one wins it.
function claimGeneration(p, record) {
  for (let n = currentGeneration(p) + 1; ; n += 1) {
    const path = join(p.generations, `${n}.json`);
    try {
      const fd = openSync(path, "wx", 0o600);
      try { writeSync(fd, JSON.stringify({ generation: n, ...record })); fsyncSync(fd); } finally { closeSync(fd); }
      fsyncDir(p.generations);
      return n;
    } catch (error) {
      if (error.code !== "EEXIST") throw error;
    }
  }
}

const containerExists = (name) => docker("ps", "-aq", "--filter", `label=${label}`, "--filter", `name=^${name}$`) !== "";

function seedRecord(s) {
  const path = join(s.offhost, "seed.json");
  if (!existsSync(path)) throw new Error("No off-host head and no seed checkpoint for this provider");
  return { ...readJson(path), archive: join(s.offhost, readJson(path).archive) };
}

function bootstrap(name) {
  docker("exec", "-d", "--env", "ORB_TOKEN", name, "amp", "orb", "bootstrap");
}

async function spawnOrb(s, orb) {
  const p = orbPaths(s, orb);
  const live = currentGeneration(p);
  if (existsSync(p.receipt)) {
    const receipt = readJson(p.receipt);
    if (receipt.generation === live && containerExists(p.container)) {
      docker("start", p.container);
      bootstrap(p.container);
      return;
    }
    // A newer generation exists elsewhere, or this host lost the container.
    if (containerExists(p.container)) docker("rm", "-f", p.container);
    rmSync(p.receipt);
  } else if (containerExists(p.container)) {
    docker("rm", "-f", p.container);
  }

  const started = Date.now();
  const source = existsSync(p.head)
    ? { ...readJson(p.head), archive: join(p.root, readJson(p.head).archive), from: "head" }
    : { ...seedRecord(s), from: "seed" };
  if (!jobPattern.test(source.jobId) || ![source.snapshot, source.archiveSha256, source.fingerprint].every((v) => hex.test(v))) {
    throw new Error("Invalid off-host checkpoint record");
  }
  // Copy to this host's own disk first and check it there, so a half-read file is never
  // used, and so a bad archive is refused before this host fences anyone out.
  const local = join(p.localRoot, `in-${randomUUID()}.tgz`);
  copyFileSync(source.archive, local);
  if (await sha256(local) !== source.archiveSha256) {
    rmSync(local);
    throw new Error("Checkpoint archive checksum mismatch");
  }
  const generation = claimGeneration(p, {
    host: s.host, claimedAt: now(), source: { from: source.from, generation: source.generation ?? 0, snapshot: source.snapshot },
  });
  // The holder that just lost its generation may have moved the head before the claim.
  if (source.from === "head" && readJson(p.head).snapshot !== source.snapshot) {
    rmSync(local);
    throw new Error("The off-host head moved during spawn; retry the spawn");
  }

  const name = p.container;
  const dockerId = docker("run", "--init", "--detach", "--platform", s.platform,
    "--name", name, "--label", label, "--label", `${label}.orb=${orb}`, "--cpus", "2", "--memory", "4g",
    s.image, "sleep", "infinity");
  const uid = docker("exec", name, "id", "-u");
  const gid = docker("exec", name, "id", "-g");
  docker("exec", "-u", "0", name, "mkdir", "-p", work);
  docker("cp", local, `${name}:${work}/store.tgz`);
  docker("cp", s.binary, `${name}:${work}/checkpoint`);
  docker("cp", s.fingerprint, `${name}:${work}/fingerprint.mjs`);
  docker("exec", "-u", "0", name, "chown", "-R", `${uid}:${gid}`, work);
  if (docker("exec", name, "sha256sum", `${work}/store.tgz`).split(/\s/)[0] !== source.archiveSha256) {
    throw new Error("Checkpoint archive checksum mismatch in Orb");
  }
  docker("exec", "-w", work, name, "tar", "--no-same-owner", "-xzf", "store.tgz");
  const restored = docker("exec", name, `${work}/checkpoint`, "restore", `${work}/store`,
    source.jobId, source.snapshot, workspace);
  if (restored !== source.snapshot) throw new Error("Fabric checkpoint digest mismatch");
  const workspaceFingerprint = docker("exec", name, "node", `${work}/fingerprint.mjs`, workspace);
  if (workspaceFingerprint !== source.fingerprint) throw new Error("Restored workspace fingerprint mismatch");
  docker("exec", "-u", "0", name, "rm", "-rf", `${work}/store`, `${work}/store.tgz`);
  rmSync(local);

  const receipt = {
    orbId: orb, generation, host: s.host, jobId: source.jobId, snapshot: restored,
    archiveSha256: source.archiveSha256, workspaceFingerprint, from: source.from,
    fromGeneration: source.generation ?? 0, dockerId, workspace,
    restoredAt: now(), restoreMs: Date.now() - started,
  };
  writeAtomic(p.receipt, JSON.stringify(receipt));
  writeAtomic(join(p.restores, `${generation}.json`), JSON.stringify(receipt));
  bootstrap(name);
}

// Capture the Orb's workspace and make it the off-host head. Stop writes first: run it
// between Amp turns. Refused, and the local container stopped, once another host holds
// a newer generation.
async function checkpointOrb(s, orb) {
  const p = orbPaths(s, orb);
  if (!existsSync(p.receipt)) throw new Error("This host does not hold that Orb");
  const receipt = readJson(p.receipt);
  const fence = () => {
    const live = currentGeneration(p);
    if (live !== receipt.generation) {
      if (containerExists(p.container)) docker("stop", p.container);
      throw new Error(`Superseded: this host holds generation ${receipt.generation}, generation ${live} is current`);
    }
  };
  fence();
  const started = Date.now();
  const name = p.container;
  const out = `${work}/out-${randomUUID()}`;
  docker("exec", name, "mkdir", "-p", out);
  try {
    const snapshot = docker("exec", name, `${work}/checkpoint`, "capture", `${out}/store`, receipt.jobId, workspace);
    const fingerprint = docker("exec", name, "node", `${work}/fingerprint.mjs`, workspace);
    if (!hex.test(snapshot) || !hex.test(fingerprint)) throw new Error("Invalid checkpoint or fingerprint");
    docker("exec", "-w", out, name, "tar", "-czf", "checkpoint.tgz", "store");
    const bundle = join(p.localRoot, `out-${snapshot}.tgz`);
    docker("cp", `${name}:${out}/checkpoint.tgz`, bundle);
    const archiveSha256 = await sha256(bundle);
    const archive = `checkpoints/${receipt.generation}-${snapshot}.tgz`;
    copyAtomic(bundle, join(p.root, archive));
    rmSync(bundle);
    fence(); // checked again just before the head moves
    const head = {
      orbId: orb, generation: receipt.generation, host: s.host, jobId: receipt.jobId,
      snapshot, archiveSha256, fingerprint, archive, savedAt: now(), captureMs: Date.now() - started,
    };
    writeAtomic(p.head, JSON.stringify(head));
    return head;
  } finally {
    docker("exec", "-u", "0", name, "rm", "-rf", out);
  }
}

async function dispatch() {
  const s = settings();
  const { ORB_ID: orb, ORB_OPERATION: operation } = process.env;
  if (!orb || !orbPattern.test(orb)) throw new Error("Invalid Amp Orb ID");
  const p = orbPaths(s, orb);
  if (operation === "pause") {
    if (existsSync(p.receipt) && containerExists(p.container)) {
      try { await checkpointOrb(s, orb); } catch (error) { process.stderr.write(`pause checkpoint: ${error.message}\n`); }
      if (containerExists(p.container)) docker("stop", p.container);
    }
    return;
  }
  if (operation === "delete") {
    if (containerExists(p.container)) docker("rm", "-f", p.container);
    rmSync(p.receipt, { force: true });
    return;
  }
  if (operation !== "spawn" || !process.env.ORB_TOKEN) throw new Error("Invalid Amp Orb operation");
  await spawnOrb(s, orb);
}

async function seed(args) {
  const [jobId, snapshot, store, archiveSha256, fingerprint] = args;
  if (args.length !== 5 || !jobPattern.test(jobId) || ![snapshot, archiveSha256, fingerprint].every((v) => hex.test(v))) {
    throw new Error("Usage: fleet.mjs seed JOB SNAPSHOT STORE_TGZ ARCHIVE_SHA256 WORKSPACE_SHA256");
  }
  const offhost = process.env.FABRIC_AMP_OFFHOST;
  if (!offhost || !isAbsolute(offhost)) throw new Error("Set FABRIC_AMP_OFFHOST to an absolute directory every host can reach");
  if (await sha256(store) !== archiveSha256) throw new Error("Checkpoint archive checksum mismatch");
  mkdirSync(offhost, { recursive: true });
  if (existsSync(join(offhost, "seed.json"))) throw new Error("This off-host directory already has a seed");
  copyAtomic(store, join(offhost, "seed.tgz"));
  writeAtomic(join(offhost, "seed.json"), JSON.stringify({ jobId, snapshot, archiveSha256, fingerprint, archive: "seed.tgz" }));
}

function provider(args) {
  const [name] = args;
  if (args.length !== 1 || !/^[a-zA-Z0-9][a-zA-Z0-9._-]*$/.test(name)) throw new Error("Usage: fleet.mjs provider PROVIDER");
  const s = settings();
  mkdirSync(s.local, { recursive: true });
  const launcher = join(s.local, "dispatch");
  // The Amp provider protocol takes an executable path without arguments.
  writeFileSync(launcher, "#!/bin/sh\nexec \"$FABRIC_AMP_NODE\" \"$FABRIC_AMP_ADAPTER\" dispatch\n", { mode: 0o700 });
  const child = spawn(process.env.FABRIC_AMP_BIN ?? "amp", ["orb", "provider", launcher], {
    cwd: s.local, stdio: "inherit",
    env: { ...process.env, FABRIC_AMP_NODE: process.execPath, FABRIC_AMP_ADAPTER: fileURLToPath(import.meta.url) },
  });
  for (const signal of ["SIGINT", "SIGTERM"]) process.once(signal, () => child.kill(signal));
  child.once("close", (code) => { process.exitCode = code ?? 1; });
}

function status(args) {
  const [orb] = args;
  const s = { offhost: process.env.FABRIC_AMP_OFFHOST, local: "/", host: "status" };
  if (!s.offhost) throw new Error("Set FABRIC_AMP_OFFHOST");
  const p = orbPaths(s, orb ?? "", false);
  const list = (dir) => (existsSync(dir) ? readdirSync(dir) : []).filter((n) => n.endsWith(".json")).sort((a, b) => parseInt(a) - parseInt(b))
    .map((n) => readJson(join(dir, n)));
  process.stdout.write(`${JSON.stringify({
    head: existsSync(p.head) ? readJson(p.head) : null,
    generations: list(p.generations), restores: list(p.restores),
  }, null, 2)}\n`);
}

try {
  const [command, ...args] = process.argv.slice(2);
  if (command === "dispatch") await dispatch();
  else if (command === "checkpoint") {
    if (args.length !== 1) throw new Error("Usage: fleet.mjs checkpoint ORB_ID");
    process.stdout.write(`${JSON.stringify(await checkpointOrb(settings(), args[0]))}\n`);
  } else if (command === "seed") await seed(args);
  else if (command === "provider") provider(args);
  else if (command === "status") status(args);
  else throw new Error(`Usage: ${basename(process.argv[1])} seed|provider|dispatch|checkpoint|status`);
} catch (error) {
  process.stderr.write(`${error.message}\n`);
  process.exitCode = 1;
}
