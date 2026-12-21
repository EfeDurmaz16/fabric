// Opt in separately. Only this host module can read sandbox credentials.
import assert from "node:assert/strict";
import { randomUUID } from "node:crypto";
import { constants, existsSync } from "node:fs";
import { open as openFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";

import { createHash } from "node:crypto";

const file = "/tmp/calc.py";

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

export async function open(phase, minutes = 5) {
  assert.ok(["e2b", "daytona"].includes(phase) && [5,10].includes(minutes));
  const [source, target] = await keys();
  const e2b = phase === "e2b",
    name = e2b ? "E2B" : "Daytona";
  const key = e2b ? source : target;
  const owner = randomUUID();
  const sdk = createRequire(join(process.env.CAPSULE_PI_DIR, "package.json"));
  let box, id;
  try {
    if (e2b) {
      const { Sandbox } = await import(pathToFileURL(sdk.resolve("e2b")));
      box = await Sandbox.create("base", {
        apiKey: key,
        timeoutMs: minutes * 60000,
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
          ttlMinutes: minutes,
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
  async function destroy() {
    try {
      if (e2b) await box.kill();
      else await box.delete(30, true);
      await verify(e2b, id, key, true);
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
          Date.parse(box.autoDestroyAt) - Date.parse(box.createdAt) <= minutes * 60000 + 1000,
      );
    }
  } catch {
    await destroy();
    throw Error(name + " identity or isolation unconfirmed");
  }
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
    upload: (name, data) => safe("upload", async () => {
      assert.match(name, /^hf-[a-z0-9.]+$/);
      if (e2b) return box.files.write("/tmp/" + name, data);
      await box.fs.uploadFile(data, "/tmp/" + name, 90);
    }),
    download: name => safe("download", async () => {
      assert.match(name, /^hf-[a-z0-9.]+$/);
      return Buffer.from(e2b ? await box.files.read("/tmp/" + name, {format:"bytes"})
        : await box.fs.downloadFile("/tmp/" + name));
    }),
    get: () =>
      safe("read", async () =>
        e2b
          ? box.files.read(file)
          : (await box.fs.downloadFile(file)).toString("utf8"),
      ),
    put: (text) =>
      safe("restore", async () => {
        if (e2b) return box.files.write(file, text);
        await box.fs.uploadFile(Buffer.from(text), file, 60);
      }),
    run: (task) =>
      safe("execute", async () => {
        const script = "cd /tmp || exit 1\n" + task + "\n";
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

const hash = text => createHash("sha256").update(text).digest("hex");
const now = () => performance.now();
const delta = t => Math.round(now() - t);

export async function trial({source="e2b", warm=false, code, onCheckpoint, beforeRestore}) {
  assert.ok(["e2b","daytona"].includes(source));
  assert.equal(code, "def add(a,b):\n    return a+b\n");
  const core = process.env.CAPSULE_CORE ?? join(process.env.CAPSULE_PI_DIR,
      "../../packages/core/dist/index.js");
  const {createArtifactManifest,verifyArtifactManifest} = await import(pathToFileURL(core));
  const target = source === "e2b" ? "daytona" : "e2b";
  const m = {source,target,warm,cleanup: {},sandboxes:2};
  const start = now();
  let a,b;
  async function provision(name) {
    const t = now();
    const sandbox = await open(name);
    m[name+"ProvisionMs"] = delta(t);
    return sandbox;
  }
  async function remove(name,sandbox) {
    await sandbox.destroy();
    m.cleanup[name] = 404;
  }
  try {
    a = await provision(source);
    if (warm) b = await provision(target);
    const edit = now();
    await a.run("printf %s "+Buffer.from(code).toString("base64")+" | base64 -d > calc.py");
    const contents = await a.get();
    assert.equal(contents,code);
    const manifest = createArtifactManifest([{name:"calc.py",path:"calc.py",
      contentType:"text/plain",sizeBytes:Buffer.byteLength(contents),sha256:hash(contents)}]);
    assert.ok(verifyArtifactManifest(manifest).valid);
    m.digest = manifest.digest.value;
    m.sha256 = manifest.entries[0].sha256;
    assert.equal(m.sha256,hash(code));
    m.checkpointMs = delta(edit);
    await onCheckpoint();
    const loss = now();
    await remove(source,a);
    a = null;
    m.deleteMs = delta(loss);
    if (!b) b = await provision(target);
    await beforeRestore();
    await b.put(contents);
    assert.equal(hash(await b.get()),m.sha256);
    m.restoreMs = delta(loss);
    const result = await b.run(`if command -v python3 >/dev/null; then
  python3 -c 'from calc import add; assert add(2,3)==5 and add(-7,4)==-3; print("green")'
else
  node -e 'const fs=require("fs"); if (fs.readFileSync("calc.py").toString("base64")!=="${Buffer.from(code).toString("base64")}") process.exit(1); console.log("bytes-only")'
fi`);
    assert.ok(["green","bytes-only"].includes(result));
    m.remoteTest = result === "green" ? "python3" : "bytes-only";
    m.greenMs = result === "green" ? delta(loss) : null;
    m.totalMs = delta(start);
    return m;
  } finally {
    try {
      if (a) await remove(source,a);
    } finally {
      if (b) await remove(target,b);
      m.withCleanupMs = delta(start);
    }
  }
}
