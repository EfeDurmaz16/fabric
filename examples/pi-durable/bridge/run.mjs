// Real Fabric daemons, one trusted host callback broker. Never give cloud credentials to a runner.
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import {
  generateKeyPairSync,
  sign,
  createHash,
  createHmac,
  randomBytes,
  randomUUID,
} from "node:crypto";
import { once } from "node:events";
import {
  chmodSync,
  copyFileSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  renameSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { dirname, join, resolve } from "node:path";
import { tmpdir } from "node:os";
import { setTimeout as delay } from "node:timers/promises";
import { Pool } from "./pool.mjs";
import { reserveOne } from "./reserve.mjs";
const sha = (bytes) => createHash("sha256").update(bytes).digest("hex");
export async function runFabric({ start, resume, verified = true, target }) {
  assert.equal(typeof verified, "boolean");
  assert.equal(typeof start, "function");
  assert.equal(typeof resume, "function");
  const { create, provider, ttlMs, warm: requested = false } = target ?? {};
  if (target !== undefined) {
    assert.equal(typeof create, "function");
    assert.equal(typeof requested, "boolean");
    assert(
      typeof provider === "string" && /^[a-z][a-z0-9-]{0,39}$/.test(provider),
    );
  }
  const fabric = resolve(
    process.env.FABRIC_BIN ??
      join(import.meta.dirname, "../../../target/debug/fabric"),
  );
  assert(existsSync(fabric), "Set FABRIC_BIN to the built fabric executable");
  const root = mkdtempSync(join(tmpdir(), "pi-broker-"));
  const nodes = [],
    scope = randomUUID(),
    times = { started: Date.now() };
  const path = (name) => join(root, name);
  const read = (name) => readFileSync(path(name), "utf8");
  const publish = (name, data) => {
    writeFileSync(path(name + ".tmp"), data, { flag: "wx", mode: 0o600 });
    renameSync(path(name + ".tmp"), path(name));
  };
  const mark = (k) => {
    times[k] = Date.now();
  };
  let stopping = false;
  const stop = () => {
    stopping = true;
  };
  for (const signal of ["SIGTERM", "SIGINT"]) process.on(signal, stop);
  async function until(label, predicate) {
    const deadline = Date.now() + 90000;
    while (!stopping && Date.now() < deadline) {
      if (existsSync(path("fault")))
        throw Error("ACP agent failed " + read("fault"));
      const value = predicate();
      if (value) return value;
      await delay(10);
    }
    throw Error("Interrupted or timed out waiting for " + label);
  }
  async function call(fn, arg, current) {
    const controller = new AbortController();
    const timer = setTimeout(() => controller.abort(), 180000);
    try {
      // A timeout forbids reassignment. Never let an outstanding provider call race B.
      const assertCurrent = () => {
        controller.signal.throwIfAborted();
        assert(!stopping);
        return current();
      };
      const value = await fn(arg, { signal: controller.signal, assertCurrent });
      controller.signal.throwIfAborted();
      assert(!stopping);
      return value;
    } finally {
      clearTimeout(timer);
      controller.abort();
    }
  }
  async function node(name) {
    const home = path(name + "/home"),
      state = path(name + "/state");
    mkdirSync(home, { recursive: true, mode: 0o700 });
    mkdirSync(state, { mode: 0o700 });
    const env = {
      HOME: home,
      FABRIC_HOME: state,
      PATH: [
        path(name),
        dirname(process.execPath),
        "/usr/local/bin",
        "/opt/homebrew/bin",
        "/usr/bin",
        "/bin",
      ].join(":"),
    };
    const key = randomBytes(32).toString("hex");
    if (name !== "authority") {
      copyFileSync(
        join(import.meta.dirname, "worker.mjs"),
        path(name + "/pi-workspace"),
      );
      chmodSync(path(name + "/pi-workspace"), 0o700);
      if (name !== "control")
        writeFileSync(path(name + "/key"), key, { mode: 0o600 });
    } else {
      writeFileSync(
        join(state, "capsule-pool.toml"),
        [
          "command = " +
            JSON.stringify([
              process.execPath,
              join(import.meta.dirname, "stop.mjs"),
              root,
              publicKey.export({ type: "spki", format: "pem" }),
            ]),
          "ttl_ms = 300000",
          "verified_provider_stop = " + verified,
          "prewarmed_replacements = " + JSON.stringify([second.node]),
          "[routes]",
          '"' + first.node + '" = "' + second.node + '"',
        ].join("\n"),
        { mode: 0o600 },
      );
    }
    writeFileSync(
      join(state, "harness.toml"),
      '[acp.pi-workspace]\nstate_dir = ".pi-workspace"\n',
    );
    const child = spawn(
      fabric,
      ["--json", "serve", "--listen", "127.0.0.1:0", "--wire", "tcp-tls"],
      { env },
    );
    let failed = false,
      out = "";
    child.on("error", () => {
      failed = true;
    });
    nodes.push(child);
    child.stdout.on("data", (chunk) => {
      if (!out.includes("\n")) out += chunk;
    });
    child.stderr.resume();
    const info = await until(name, () => {
      assert(
        !failed && child.exitCode === null && child.signalCode === null,
        "Node failed: " + name,
      );
      return out.includes("\n") && JSON.parse(out.split("\n")[0]).node;
    });
    function cli(...args) {
      try {
        const value = execFileSync(fabric, ["--json", ...args], {
          env,
          encoding: "utf8",
          timeout: 20000,
          stdio: ["ignore", "pipe", "pipe"],
        });
        return value && JSON.parse(value);
      } catch {
        throw Error("Fabric command failed: " + args.slice(0, 2).join(" "));
      }
    }
    return { ...info, child, cli, key };
  }
  const { publicKey, privateKey } = generateKeyPairSync("ed25519");
  let report, first, second, oldPid, pool, retainedBytes;
  let warm = false;
  try {
    publish("scope", scope);
    const control = await node("control");
    first = await node("first");
    second = await node("second");
    const authority = await node("authority"),
      { cli } = authority;
    for (const runner of [control, first, second]) {
      runner.cli("node", "add", authority.node);
      cli("node", "add", runner.node, runner.listen);
    }
    mkdirSync(path("fixture"));
    publish("fixture/fixture.txt", scope);
    cli("node", "ping", second.node);
    const base = cli("managed", "import", path("fixture")).snapshot.snapshot;
    const { a, b: job } = cli(
      "managed",
      "branch",
      "--base",
      base,
      "--goal-a",
      "Check fixture",
      "--goal-b",
      "Recover the synthetic Pi task",
      "--pin-a",
      control.node,
      "--pin-b",
      first.node,
      "--recovery-b",
      "restart_from_acknowledged",
      "--operation-key",
      scope,
      "--harness",
      "acp:pi-workspace",
    );
    assert(job);
    mark("created");
    const inspect = () => {
      const {
        job: { attempts },
        placements,
      } = cli("managed", "inspect", job).job;
      const status = attempts.at(-1)?.status;
      assert(!["failed", "cancelled"].includes(status), "Attempt " + status);
      return { attempts, placements };
    };
    const audit = () =>
      cli("audit", "export").records.filter(
        (r) => r.type === "event" && r.job === job,
      );
    const events = () => audit().map((r) => r.kind);
    function grant(runner, n) {
      const { attempts, placements } = inspect(),
        current = attempts.at(-1);
      assert.equal(attempts.length, n);
      assert.equal(current.generation, String(n));
      assert.equal(current.status, "running");
      assert.equal(current.assigned_runner, runner.node);
      assert.equal(placements.at(-1).chosen, runner.node);
      if (n === 2) {
        assert(current.initial_checkpoint);
        assert.equal(attempts[0].status, "superseded");
        assert.equal(current.task, attempts[0].task);
        const history = events();
        for (const kind of [
          "checkpoint_acknowledged",
          "attempt_unavailable",
          "grant_superseded",
        ])
          assert(history.includes(kind));
      }
      return Number(current.generation);
    }
    async function request(mode, runner, n) {
      await until(
        mode,
        () =>
          existsSync(path(mode + ".request")) &&
          inspect().attempts[n - 1]?.status === "running",
      );
      grant(runner, n);
      const { receipt, mac, pid } = JSON.parse(read(mode + ".request"));
      const expected = createHmac("sha256", runner.key)
        .update(JSON.stringify([scope, mode, receipt, pid]))
        .digest("hex");
      assert(mac === expected, "Unexpected runner request");
      assert(Number.isSafeInteger(pid) && pid > 1);
      if (n === 1) oldPid = pid;
      return receipt;
    }
    assert.equal(await request("start", first, 1), "");
    const route = Object.freeze({ scope, provider, job, runner: second.node });
    if (target) {
      let open;
      pool = new Pool({
        ...route,
        ttlMs,
        create: async () => {
          mark("preparing");
          const resource = open ? await open() : await create(route);
          mark("prepared");
          return resource;
        },
      });
      if (requested) open = reserveOne(route, target.reserve);
      warm = Boolean(open);
      if (warm) await pool.prepare();
      assert(!stopping);
      grant(first, 1);
    }
    mark("start");
    const receipt = await call(start, undefined, () => grant(first, 1));
    assert(
      receipt && typeof receipt === "object",
      "Need an acknowledged, non-secret receipt",
    );
    const text = JSON.stringify(receipt);
    assert(Buffer.byteLength(text) <= 65536, "Receipt limit exceeded");
    assert.equal(JSON.parse(text)?.sourceGone, true, "Source stop unconfirmed");
    const digest = sha(text);
    mark("receipt");
    grant(first, 1);
    publish("start.response", text);
    await until("checkpoint file", () => existsSync(path("ready")));
    assert.equal(read("ready"), digest);
    cli("managed", "checkpoint", job, "--operation-key", scope + "-cut");
    await until("checkpoint acknowledgement", () => {
      const history = events();
      assert(!history.includes("handoff_blocked"), "Checkpoint refused");
      return history.includes("checkpoint_acknowledged");
    });
    mark("ack");
    await until(
      "fixture check",
      () =>
        cli("managed", "inspect", a).job.job.attempts[0]?.status ===
        "succeeded",
    );
    const lease = JSON.parse(read("lease"));
    assert.equal(lease[0], first.node);
    assert.equal(lease[1], job);
    assert.equal(
      lease[2],
      audit().find((r) => r.kind === "command_accepted")?.operation,
    );
    cli("node", "ping", second.node);
    grant(first, 1);
    process.kill(oldPid, 0);
    mark("kill");
    const exited = once(first.child, "exit");
    assert(first.child.kill("SIGKILL"));
    await exited;
    assert.equal(first.child.signalCode, "SIGKILL");
    publish("crash", "kill");
    // A successful signal send alone does not prove termination.
    await until("old ACP exit", () => {
      try {
        process.kill(oldPid, 0);
        return false;
      } catch (error) {
        if (error.code === "ESRCH") return true;
        throw error;
      }
    });
    mark("reaped");
    publish(
      "proof",
      sign(null, Buffer.from(JSON.stringify(lease)), privateKey),
    );
    const restored = await request("resume", second, 2);
    assert(sha(restored) === digest, "Restored checkpoint mismatch");
    mark("resume");
    async function onResume(checkpoint, context) {
      if (!pool) return resume(checkpoint, context);
      mark("claim");
      const generation = context.assertCurrent();
      const resource = await pool.claim({
        ...route,
        generation,
        sourceGone: checkpoint.sourceGone,
      });
      context.assertCurrent();
      assert(resource.env != null, "Missing target environment");
      mark("claimed");
      const lease = Object.freeze({
        get env() {
          context.assertCurrent();
          return resource.env;
        },
      });
      return resume(checkpoint, { ...context, target: lease });
    }
    const result = await call(onResume, JSON.parse(restored), () =>
      grant(second, 2),
    );
    mark("completed");
    if (pool) {
      ({ retainedBytes } = await pool.close());
      mark("removed");
    }
    grant(second, 2);
    publish("resume.response", "completed");
    const { attempts } = await until("recovery", () => {
      const current = inspect();
      return current.attempts[1]?.status === "succeeded" && current;
    });
    assert.deepEqual(
      attempts.map((r) => r.status),
      ["superseded", "succeeded"],
    );
    assert.deepEqual(
      attempts.map((r) => r.assigned_runner),
      [first.node, second.node],
    );
    assert.notEqual(first.node, second.node);
    assert.deepEqual(
      attempts.map((r) => r.generation),
      ["1", "2"],
    );
    mark("succeeded");
    const history = audit();
    times.unavailable = Number(
      history.find((r) => r.kind === "attempt_unavailable").at_ms,
    );
    times.granted = Number(
      history.filter((r) => r.kind === "attempt_granted")[1].at_ms,
    );
    report = {
      verified,
      job,
      nodes: nodes.length,
      attempts,
      events: events(),
      times,
      ...(pool
        ? {
            target: {
              provider,
              warm,
              job,
              runner: second.node,
              generation: Number(attempts[1].generation),
              removed: true,
              retainedBytes,
            },
          }
        : {}),
      receiptSha256: digest,
      runnerSignal: first.child.signalCode,
      result,
    };
  } finally {
    try {
      publish("stop", "stop");
      await Promise.all(
        nodes.map(async (child) => {
          if (
            !child.pid ||
            child.exitCode !== null ||
            child.signalCode !== null
          )
            return;
          const closed = once(child, "close");
          child.kill();
          const timer = setTimeout(() => child.kill("SIGKILL"), 5000);
          await closed;
          clearTimeout(timer);
        }),
      );
      for (const signal of ["SIGINT", "SIGTERM"]) process.off(signal, stop);
      rmSync(root, { recursive: true, force: true });
    } finally {
      await pool?.close();
    }
    mark("cleaned");
  }
  return { ...report, cleaned: true };
}
