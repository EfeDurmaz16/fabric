// Opt in separately. Only this host module can read sandbox credentials.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { constants, existsSync } from "node:fs";
import { open as openFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

import { build, verify as check } from "./task.mjs";

const file = "/tmp/answer.mjs";

async function keys() {
  assert.equal(
    process.env.PI_FREE_CONFIRMED,
    "yes",
    "Check both accounts and confirm the budget first",
  );
  assert.ok(!existsSync(".env") && !existsSync(".env.local"));
  assert.ok(
    !Object.keys(process.env).some((k) =>
      /^(E2B_|DAYTONA_|NODE_DEBUG|OTEL_)/.test(k),
    ),
  );
  const fd = await openFile(
    process.env.PI_PROVIDER_FILE,
    constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK,
  );
  try {
    const stat = await fd.stat();
    assert.ok(
      stat.isFile() &&
        stat.uid === process.getuid() &&
        stat.nlink === 1 &&
        (stat.mode & 0o777) === 0o600 &&
        stat.size <= 16384,
    );
    const lines = (await fd.readFile("utf8")).split(/\r?\n/);
    return ["E2B_API_KEY", "DAYTONA_API_KEY"].map((name) => {
      const entries = lines.filter((line) => line.startsWith(name + "="));
      assert.equal(entries.length, 1);
      const key = entries[0].slice(name.length + 1).trim();
      assert.ok(/^[a-zA-Z0-9_.=+\/-]{1,1024}$/.test(key));
      return key;
    });
  } finally {
    await fd.close();
  }
}

// Both positive identification and independent absence checks use fixed origins.
async function verify(e2b, id, key, deleted) {
  assert.match(id, /^[a-z0-9-]{1,128}$/);
  const url =
    (e2b
      ? "https://api.e2b.app/sandboxes/"
      : "https://app.daytona.io/api/sandbox/") + id;
  for (let n = 0; n < 10; n++) {
    const response = await fetch(url, {
      redirect: "error",
      signal: AbortSignal.timeout(8000),
      headers: e2b ? { "X-API-Key": key } : { Authorization: "Bearer " + key },
    });
    if (deleted && response.status === 404) return;
    assert.equal(response.status, 200);
    const data = await response.json();
    assert.equal(e2b ? data.sandboxID : data.id, id);
    if (!deleted) return;
    await delay(500);
  }
  throw Error("Sandbox absence unconfirmed");
}

export async function open(phase) {
  const [source, target] = await keys();
  const e2b = phase === "a",
    name = e2b ? "E2B" : "Daytona";
  const key = e2b ? source : target;
  const owner = randomUUID();
  const sdk = createRequire(join(process.env.CAPSULE_PI_DIR, "package.json"));
  let box,
    id,
    stage = "create";
  let tick = performance.now();
  function advance(next) {
    const now = performance.now();
    console.log(name, stage, Math.round(now - tick), "ms");
    stage = next;
    tick = now;
  }
  try {
    if (e2b) {
      const { Sandbox } = await import(pathToFileURL(sdk.resolve("e2b")));
      box = await Sandbox.create("base", {
        apiKey: key,
        timeoutMs: 300000,
        secure: true,
        allowInternetAccess: false,
        network: { allowPublicTraffic: false },
        lifecycle: { onTimeout: "kill" },
        metadata: { owner },
      });
      id = box.sandboxId;
    } else {
      const { Daytona, Image } = await import(
        pathToFileURL(sdk.resolve("@daytona/sdk"))
      );
      const api = new Daytona({
        apiKey: key,
        apiUrl: "https://app.daytona.io/api",
        target: "eu",
        requestTimeoutMs: 30000,
        useDeprecatedPolling: true,
        otelEnabled: false,
      });
      const image = Image.base(
        "node@sha256:d3f9b422a9bdb6b3fd243ea1965f668f136163d2df6c37ae2821302825c94e41",
      ).dockerfileCommands(["USER node", "WORKDIR /tmp"]);
      box = await api.create(
        {
          name: "hand-" + owner,
          labels: { owner },
          image,
          user: "node",
          resources: { cpu: 1, memory: 1, disk: 3 },
          networkBlockAll: true,
          public: false,
          autoStopInterval: 3,
          ttlMinutes: 5,
          ephemeral: true,
        },
        { timeout: 90 },
      );
      id = box.id;
    }
  } catch {
    console.error(name, "unconfirmed owner", owner);
    throw Error(
      name +
        " create outcome unknown. Inspect owner " +
        owner +
        " before retrying.",
    );
  }
  advance("identity and isolation");
  async function destroy() {
    try {
      advance("delete through 404");
      if (e2b) await box.kill();
      else await box.delete(30, true);
      await verify(e2b, id, key, true);
      advance("removed");
      console.log(name + " deleted, GET 404");
    } catch {
      console.error(name, "cleanup unconfirmed for owner", owner);
      throw Error(name + " cleanup unconfirmed. Check owner " + owner);
    }
  }
  try {
    await verify(e2b, id, key, false);
    if (e2b) {
      const info = await box.getInfo();
      assert.ok(
        info.sandboxId === id &&
          info.metadata.owner === owner &&
          info.allowInternetAccess === false &&
          info.network?.allowPublicTraffic === false &&
          !info.volumeMounts?.length &&
          info.cpuCount <= 2 &&
          info.memoryMB <= 2048,
      );
    } else {
      assert.ok(
        box.labels.owner === owner &&
          box.networkBlockAll === true &&
          box.public === false &&
          !box.volumes?.length &&
          !box.networkAllowList &&
          !box.domainAllowList &&
          !box.linkedSandboxId &&
          box.user === "node" &&
          box.cpu === 1 &&
          box.memory === 1 &&
          box.disk === 3 &&
          box.autoDeleteInterval === 0 &&
          Date.parse(box.autoDestroyAt) - Date.parse(box.createdAt) <= 301000,
      );
    }
  } catch {
    await destroy();
    throw Error(name + " identity or isolation unconfirmed");
  }
  advance("work");
  async function safe(action, fn) {
    try {
      return await fn();
    } catch (e) {
      const status = e?.status ?? e?.response?.status ?? e?.exitCode;
      throw Error(
        name +
          " " +
          action +
          " failed" +
          (Number.isInteger(status) ? " (" + status + ")" : ""),
      );
    }
  }
  return {
    destroy,
    get: () =>
      safe("read", async () =>
        e2b
          ? box.files.read(file)
          : (await box.fs.downloadFile(file)).toString("utf8"),
      ),
    put: (text) =>
      safe("restore", async () => {
        assert.ok(!e2b);
        await box.fs.uploadFile(Buffer.from(text), file, 60);
      }),
    run: () =>
      safe("execute", async () => {
        const script = "cd /tmp || exit 1\n" + (e2b ? build : check) + "\n";
        const command =
          "printf %s " +
          Buffer.from(script).toString("base64") +
          " | base64 -d | /bin/sh";
        if (e2b) {
          const result = await box.commands.run(command, { timeoutMs: 45000 });
          assert.equal(result.exitCode, 0);
          return result.stdout.trim();
        }
        const result = await box.process.executeCommand(
          command,
          "/tmp",
          {},
          45,
        );
        assert.equal(result.exitCode, 0);
        return result.result.trim();
      }),
  };
}
