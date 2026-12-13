#!/usr/bin/env node
import { execFileSync, spawn } from "node:child_process";
import { createHash, randomUUID } from "node:crypto";
import {
  closeSync, createReadStream, existsSync, mkdtempSync, openSync, readFileSync,
  renameSync, rmSync, writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { isAbsolute, join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";

const work = "/fabric-workspace";
const workspace = `${work}/repo`;
const label = "org.fabric.amp.run";
const hex = /^[a-f0-9]{64}$/;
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

async function dispatch(state) {
  const config = JSON.parse(readFileSync(join(state, "config.json"), "utf8"));
  const { ORB_ID: orb, ORB_OPERATION: operation } = process.env;
  if (!orb || !/^amp-[a-zA-Z0-9-]{1,80}$/.test(orb)) throw new Error("Invalid Amp Orb ID");
  const name = `fabric-${config.run}-${orb}`;
  const owned = () => docker("ps", "-aq", "--filter", `label=${label}=${config.run}`,
    "--filter", `name=^${name}$`) !== "";
  if (operation === "pause" || operation === "delete") {
    if (owned()) docker(...(operation === "pause" ? ["stop", name] : ["rm", "-f", name]));
    return;
  }
  if (operation !== "spawn" || !process.env.ORB_TOKEN) throw new Error("Invalid Amp Orb operation");

  const orbPath = join(state, "orb-id");
  if (!existsSync(orbPath)) writeFileSync(orbPath, orb, { flag: "wx" });
  if (readFileSync(orbPath, "utf8") !== orb) {
    throw new Error("Use a dedicated Amp provider for this restore");
  }

  const receiptPath = join(state, "restore.json");
  if (owned()) {
    docker("start", name);
    if (!existsSync(receiptPath)) throw new Error("Previous restore did not complete");
  } else {
    if (existsSync(receiptPath)) throw new Error("The verified Orb container was removed");
    const dockerId = docker("run", "--init", "--detach", "--platform", config.platform,
      "--name", name, "--label", `${label}=${config.run}`, "--cpus", "2", "--memory", "4g",
      config.image, "sleep", "infinity");
    const uid = docker("exec", name, "id", "-u");
    const gid = docker("exec", name, "id", "-g");
    docker("exec", "-u", "0", name, "mkdir", "-p", work);
    docker("cp", config.store, `${name}:${work}/store.tgz`);
    docker("cp", config.binary, `${name}:${work}/checkpoint`);
    docker("cp", config.fingerprint, `${name}:${work}/fingerprint.mjs`);
    docker("exec", "-u", "0", name, "chown", "-R", `${uid}:${gid}`, work);
    if (docker("exec", name, "sha256sum", `${work}/store.tgz`).split(/\s/)[0] !== config.archiveSha256) {
      throw new Error("Checkpoint archive checksum mismatch in Orb");
    }
    docker("exec", "-w", work, name, "tar", "--no-same-owner", "-xzf", "store.tgz");
    const restored = docker("exec", name, `${work}/checkpoint`, "restore", `${work}/store`,
      config.jobId, config.snapshot, workspace);
    if (restored !== config.snapshot) throw new Error("Fabric checkpoint digest mismatch");
    const workspaceFingerprint = docker("exec", name, "node", `${work}/fingerprint.mjs`, workspace);
    if (workspaceFingerprint !== config.expectedFingerprint) {
      throw new Error("Restored workspace fingerprint mismatch");
    }
    writeFileSync(receiptPath, JSON.stringify({
      jobId: config.jobId, snapshot: restored, archiveSha256: config.archiveSha256,
      workspaceFingerprint, orbId: orb, dockerId, workspace,
    }), { flag: "wx" });
  }
  docker("exec", "-d", "--env", "ORB_TOKEN", name, "amp", "orb", "bootstrap");
}

async function finish(child, timeoutMs) {
  const timer = setTimeout(() => child.kill("SIGKILL"), timeoutMs);
  try {
    return await new Promise((done, reject) => {
      child.once("error", reject);
      child.once("close", done);
    });
  } finally {
    clearTimeout(timer);
  }
}

async function run(args) {
  const [provider, jobId, snapshot, store, archiveSha256, expectedFingerprint] = args;
  if (args.length !== 6 || !/^[a-zA-Z0-9][a-zA-Z0-9._-]*$/.test(provider) ||
      !/^[0-7][0-9A-HJKMNP-TV-Z]{25}$/.test(jobId) || ![snapshot, archiveSha256, expectedFingerprint].every((value) => hex.test(value))) {
    throw new Error("Usage: orb.mjs PROVIDER JOB SNAPSHOT STORE_TGZ ARCHIVE_SHA256 WORKSPACE_SHA256 < prompt");
  }
  const binary = process.env.FABRIC_CHECKPOINT_BIN;
  if (!binary || !isAbsolute(binary)) throw new Error("Set FABRIC_CHECKPOINT_BIN to an absolute Linux checkpoint executable path");
  const fingerprint = resolve(process.env.FABRIC_WORKSPACE_FINGERPRINT ??
    fileURLToPath(new URL("../../workspace-fingerprint.mjs", import.meta.url)));
  if (!existsSync(fingerprint)) throw new Error("Fabric workspace fingerprint helper is missing");
  if (await sha256(store) !== archiveSha256) throw new Error("Checkpoint archive checksum mismatch");
  const prompt = readFileSync(0, "utf8");
  if (!prompt.trim()) throw new Error("Provide the Amp task prompt on stdin");

  const run = randomUUID();
  const state = mkdtempSync(join(tmpdir(), "fabric-amp-"));
  const amp = process.env.FABRIC_AMP_BIN ?? "amp";
  let controller;
  let turn;
  let output;
  const stop = () => {
    turn?.kill("SIGKILL");
    controller?.kill("SIGKILL");
  };
  process.once("SIGINT", stop);
  process.once("SIGTERM", stop);
  try {
    writeFileSync(join(state, "config.json"), JSON.stringify({
      run, jobId, snapshot, store: resolve(store), archiveSha256, expectedFingerprint, binary, fingerprint,
      platform: process.env.FABRIC_AMP_PLATFORM ?? "linux/amd64",
      image: process.env.FABRIC_AMP_IMAGE ?? orbImage,
    }), { mode: 0o600 });
    const launcher = join(state, "dispatch");
    // The Amp provider protocol takes an executable path without arguments.
    writeFileSync(launcher, "#!/bin/sh\nexec \"$FABRIC_AMP_NODE\" \"$FABRIC_AMP_ADAPTER\" dispatch \"$FABRIC_AMP_STATE\"\n",
      { mode: 0o700 });
    controller = spawn(amp, ["orb", "provider", launcher], {
      cwd: state, stdio: ["ignore", "ignore", "inherit"],
      env: {
        ...process.env, FABRIC_AMP_NODE: process.execPath, FABRIC_AMP_ADAPTER: fileURLToPath(import.meta.url),
        FABRIC_AMP_STATE: state,
      },
    });
    const controllerExited = finish(controller, 11 * 60_000);
    controllerExited.catch(() => {});
    const started = await Promise.race([delay(2_000, true), controllerExited.then(() => false)]);
    if (!started) throw new Error("Amp provider exited before accepting a job");

    const streamFile = process.env.FABRIC_AMP_STREAM_FILE;
    output = streamFile ? openSync(streamFile, "wx", 0o600) : 2;
    const model = process.env.FABRIC_AMP_MODEL;
    turn = spawn(amp, [
      "-ox", prompt, "--orb-provider", provider, "--stream-json", "--no-archive-after-execute",
      "--visibility", "private", ...(model ? ["--model", model] : []),
    ], { cwd: state, stdio: ["ignore", output, "inherit"] });
    if (await finish(turn, 10 * 60_000) !== 0) throw new Error("Amp turn failed");
    const evidence = JSON.parse(readFileSync(join(state, "restore.json"), "utf8"));
    const destination = process.env.FABRIC_AMP_OUTPUT_DIR;
    if (destination) {
      const target = mkdtempSync(join(resolve(destination), ".fabric-amp-"));
      try {
        const container = evidence.dockerId;
        const exportDir = `${work}/output`;
        docker("exec", container, "mkdir", "-p", exportDir);
        const snapshot = docker("exec", container, `${work}/checkpoint`, "capture", `${exportDir}/store`, jobId, workspace);
        const fingerprint = docker("exec", container, "node", `${work}/fingerprint.mjs`, workspace);
        if (!hex.test(snapshot) || !hex.test(fingerprint)) throw new Error("Invalid final checkpoint or fingerprint");
        docker("exec", "-w", exportDir, container, "tar", "-czf", "checkpoint.tgz", "store");
        const bundle = join(target, "checkpoint.tgz");
        docker("cp", `${container}:${exportDir}/checkpoint.tgz`, bundle);
        const archiveSha256 = await sha256(bundle);
        const exported = join(resolve(destination), `fabric-amp-${run}`);
        renameSync(target, exported);
        evidence.output = {
          snapshot, workspaceFingerprint: fingerprint, archiveSha256,
          archive: join(exported, "checkpoint.tgz"),
        };
      } finally {
        rmSync(target, { recursive: true, force: true });
      }
    }
    process.stdout.write(`${JSON.stringify(evidence)}\n`);
  } finally {
    if (output !== undefined && output !== 2) closeSync(output);
    stop();
    if (controller) {
      await new Promise((done) => {
        if (controller.exitCode !== null || controller.signalCode !== null || !controller.pid) done();
        else controller.once("close", done);
      });
    }
    const containers = docker("ps", "-aq", "--filter", `label=${label}=${run}`);
    if (containers) docker("rm", "-f", ...containers.split("\n"));
    rmSync(state, { recursive: true, force: true });
  }
}

try {
  const args = process.argv.slice(2);
  if (args[0] === "dispatch") await dispatch(args[1]);
  else await run(args);
} catch (error) {
  process.stderr.write(`${error.message}\n`);
  process.exitCode = 1;
}
