import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { mkdtemp, readFile, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { pathToFileURL } from "node:url";
import { fabric } from "../../../sdk/typescript/dist/harness.js";
import { handPool } from "../route.mjs";
import { capture, restore } from "../checkpoint.mjs";
import { gateway } from "./gateway.mjs";
import { listen } from "./fixture.mjs";
import { build, verify, file, initial, extra, result } from "./task.mjs";

const { local, daytona, createHandProvider } = await import(
  pathToFileURL(process.env.CAPSULE_PROVIDERS)
);
const live = process.argv[2] === "--live";
const paid = process.argv.at(-1) === "--gateway";
assert.deepEqual(process.argv.slice(2), [
  ...(live ? ["--live"] : []),
  ...(paid ? ["--gateway"] : []),
]);
const infer = paid ? gateway(process.env.VERCEL_OIDC_TOKEN) : undefined;
const hash = (text) => createHash("sha256").update(text).digest("hex");
const root = await mkdtemp(join(tmpdir(), "nanocode-"));
const proof = {};
const leases = new Map();
const open = live
  ? (await import("./cloud.mjs")).open
  : async (phase) => {
      const cwd = await mkdtemp(join(root, phase));
      return {
        run: () =>
          execFileSync("/bin/sh", ["-c", phase === "a" ? build : verify], {
            cwd,
            encoding: "utf8",
            env: { PATH: process.env.PATH },
            timeout: 10000,
          }).trim(),
        get: () => readFile(join(cwd, file), "utf8"),
        put: (text) => writeFile(join(cwd, file), text, { flag: "wx" }),
        async destroy() {
          await rm(cwd, { recursive: true });
          await assert.rejects(stat(cwd), { code: "ENOENT" });
        },
      };
    };
function pool(phase, name, factory) {
  let attempted = false;
  const provider = factory({
    capacity: 1,
    capabilities: [phase],
    costMicros: 0,
    async create({ sandboxId }) {
      assert.ok(!attempted);
      attempted = true;
      try {
        return { id: sandboxId, ...(await open(phase)) };
      } catch (error) {
        if (live) console.error("Sandbox allocation failed", phase);
        throw error;
      }
    },
  });
  const size = "default";
  const hands = createHandProvider({ provider, size, nanoUsdPerHour: 0 });
  leases.set(phase, hands);
  return handPool({ name, provider, hands, size });
}
const resolve = fabric({
  providers: [
    pool("a", live ? "e2b" : "source", local),
    pool("b", live ? "daytona" : "target", live ? daytona : local),
  ],
  maxConcurrency: 1,
  requirements: (id) => [id],
});

async function turn(phase) {
  const first = phase === "a";
  const expected = first
    ? ["status", "run", "get", "capture", "release"]
    : ["status", "restore", "put", "run", "get", "capture", "release"];
  const fixture = await listen(phase, proof, infer);
  const child = spawn(
    process.env.HAND_BIN,
    [join(root, "store"), first ? "-" : proof.session, fixture.port],
    {
      cwd: root,
      env: { PATH: process.env.PATH, HOME: root, HAND_PHASE: phase },
      timeout: 220000,
    },
  );
  const exit = once(child, "close");
  let log = "";
  child.stderr.on("data", (data) => {
    log = (log + data).slice(-4096);
  });
  let lease, saved, recovered;
  const hands = leases.get(phase);
  const current = () => hands.session(lease.handId);
  async function handle(message) {
    const { op, session, path, text, sha256 } = message;
    assert.equal(message.phase, phase);
    assert.equal(op, expected.shift());
    if (first && op === "status") {
      assert.ok(typeof session === "string" && session.length > 0);
      proof.session = session;
      proof.pid = child.pid;
    }
    assert.equal(session, proof.session);
    const paths = [file];
    if (["put", "get", "capture"].includes(op)) assert.equal(path, file);
    switch (op) {
      case "status":
        if (!first) assert.ok(proof.gone && proof.pid !== child.pid);
        lease = await resolve({ sandboxId: phase });
        assert.equal(current(), lease.workspace);
        return;
      case "restore": {
        const source = { ...proof.receipt, session, epoch: 1, paths };
        await assert.rejects(
          restore({ ...source, authorize: () => false, put: assert.fail }),
          /denied/,
        );
        await restore({
          ...source,
          authorize: () => proof.gone && !!current(),
          put: (_, bytes) => {
            recovered = bytes.toString();
          },
        });
        assert.equal(recovered, initial(proof.marker));
        return { text: recovered, sha256: hash(recovered) };
      }
      case "put":
        assert.equal(text, recovered);
        assert.equal(sha256, hash(text));
        await current().put(text);
        assert.equal(await current().get(), text);
        console.log(
          "Restored bytes verified after",
          elapsed(proof.start),
          "ms",
        );
        return { sha256 };
      case "run": {
        assert.equal(message.tool, "native");
        assert.ok(message.step);
        const output = await current().run();
        result(phase, proof, output);
        console.log(phase, "native step passed");
        return { output };
      }
      case "get":
        saved = await current().get();
        assert.equal(saved, initial(proof.marker) + (first ? "" : extra));
        return { text: saved };
      case "capture":
        assert.equal(text, saved);
        assert.equal(sha256, hash(saved));
        proof.receipt = await capture({
          session,
          epoch: first ? 1 : 2,
          paths,
          get: () => Buffer.from(saved),
        });
        return;
      case "release":
        if (first) proof.start = performance.now();
        else proof.elapsed = elapsed(proof.start);
        await resolve.release(phase);
        assert.throws(current);
        if (first) proof.gone = true;
        return;
    }
  }
  try {
    for await (const line of createInterface({ input: child.stdout })) {
      const response = await handle(JSON.parse(line));
      child.stdin.write(JSON.stringify({ ok: true, ...response }) + "\n");
    }
    const [code] = await exit;
    assert.equal(code, 0, log);
    fixture.check();
    assert.deepEqual(expected, []);
    assert.ok(log.includes("session " + proof.session + "\n"));
    assert.ok(log.includes("persisted " + (first ? 1 : 2) + " turns"));
    console.log(phase, "session persisted and Hand released");
  } finally {
    child.kill();
    await exit.catch(() => {});
    fixture.close();
  }
}
function elapsed(t) {
  return Math.round(performance.now() - t);
}
try {
  await turn("a");
  await turn("b");
  console.log(
    live ? "E2B to Daytona" : "Local only",
    "PASS, same session, two processes, two turns,",
    paid ? "real model" : "scripted model",
  );
  console.log(
    "From release request through durable second turn:",
    proof.elapsed,
    "ms",
  );
} finally {
  try {
    await resolve.close();
  } finally {
    await rm(root, { recursive: true, force: true });
  }
}
