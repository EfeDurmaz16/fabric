// One private Capsule sandbox. The parent owns stdin and receives JSON lines.
const assert = require("node:assert/strict");
const { spawn } = require("node:child_process");
const { createHash, randomBytes } = require("node:crypto");
const fs = require("node:fs");
const path = require("node:path");
const { createInterface } = require("node:readline");
const { setTimeout: wait } = require("node:timers/promises");
const { pathToFileURL } = require("node:url");
const { gzipSync } = require("node:zlib");
const transport = fs.existsSync(path.join(__dirname, "transport"))
  ? path.join(__dirname, "transport")
  : path.join(__dirname, "../herdr/daytona");
const { base } = require(path.join(transport, "image.cjs"));
const tunnel = path.join(transport, "tunnel.py");
const apiUrl = "https://app.daytona.io/api";
const key = process.env.DAYTONA_API_KEY;
delete process.env.DAYTONA_API_KEY;
const dir = "/tmp/rex-" + randomBytes(12).toString("hex");
const nodeId = /^fab1[a-z2-7]{52}$/;
const send = (data) => process.stdout.write(JSON.stringify(data) + "\n");
const stop = new AbortController();
const closed = new Promise((resolve) =>
  stop.signal.addEventListener("abort", resolve),
);

let stage = "configuration";
let failure;
function fail(message) {
  if (!stop.signal.aborted) {
    failure = message;
    stop.abort();
  }
}

function configuration(file) {
  const stat = fs.lstatSync(file);
  assert(
    key &&
      stat.isFile() &&
      stat.uid === process.getuid() &&
      (stat.mode & 0o777) === 0o600,
  );
  const cfg = JSON.parse(fs.readFileSync(file, "utf8"));
  assert.match(cfg.name, /^rex-[a-f0-9]{24}$/);
  assert(
    Number.isInteger(cfg.localPort) && cfg.localPort > 1024 && cfg.localPort < 65536,
  );
  assert(cfg.modelSocket === path.join(path.dirname(file), "sol.sock"));
  assert(fs.statSync(cfg.modelSocket).isSocket());
  assert.match(cfg.mac, nodeId);
  for (const file of [cfg.fabric, cfg.codex, cfg.host, cfg.bwrap, cfg.guest, tunnel])
    assert(fs.statSync(file).isFile());
  return cfg;
}

async function command(box, cmd) {
  stop.signal.throwIfAborted();
  const r = await box.process.executeCommand(cmd, "/tmp", {}, 30);
  assert.equal(r.exitCode, 0);
  return r.result.trim();
}

async function upload(box, file, dest) {
  const bytes = fs.readFileSync(file);
  const hash = createHash("sha256").update(bytes).digest("hex");
  const size = 16 * 1024 * 1024;
  const stem = dir + "/" + path.basename(dest) + ".gz.";
  for (let pos = 0; pos < bytes.length; pos += size) {
    stop.signal.throwIfAborted();
    const part = String(pos / size).padStart(6, "0");
    const compressed = gzipSync(bytes.subarray(pos, pos + size), { level: 1 });
    await box.fs.uploadFile(compressed, stem + part);
  }
  await command(
    box,
    `umask 077 && gzip -dc ${stem}* > ${dest} && chmod 700 ${dest} && echo "${hash}  ${dest}" | sha256sum -c - && rm ${stem}*`,
  );
}

// Only the listener prints READY. Never pass the local READY line to the PTY.
async function forward(box, localPort, remotePort, listenHere) {
  stop.signal.throwIfAborted();
  const lost = () =>
    fail(listenHere ? "fabric tunnel closed" : "model tunnel closed");
  const helper = spawn(
    "/usr/bin/python3",
    ["-I", tunnel, String(localPort), listenHere ? "listen" : "unix"],
    { env: { PATH: "/usr/bin:/bin" }, stdio: ["pipe", "pipe", "ignore"] },
  );
  helper.on("error", lost);
  helper.on("exit", lost);
  helper.stdin.on("error", lost);
  stop.signal.addEventListener("abort", () => helper.kill(), { once: true });
  let ready, raw;
  const listening = new Promise((resolve) => {
    ready = resolve;
  });
  const rawMode = new Promise((resolve) => {
    raw = resolve;
  });
  let pending = "";
  const tty = await box.process.createPty({
    id: "rex" + randomBytes(7).toString("hex"),
    cols: 160,
    rows: 40,
    onData(bytes) {
      pending += Buffer.from(bytes).toString("ascii");
      let i;
      while ((i = pending.indexOf("\n")) >= 0) {
        const line = pending.slice(0, i);
        pending = pending.slice(i + 1);
        if (line === "RAW") raw();
        else if (line === "READY" && !listenHere) ready();
        else if (line.startsWith("HD:")) helper.stdin.write(line + "\n");
      }
      if (pending.length > 65536) lost();
    },
  });
  const disconnect = () => void tty.disconnect().catch(() => {});
  if (stop.signal.aborted) return disconnect();
  stop.signal.addEventListener("abort", disconnect, { once: true });
  await tty.waitForConnection();
  void tty.wait().then(lost, lost);
  const mode = listenHere ? "connect" : "listen";
  await tty.sendInput(
    `stty raw -echo && printf '\\nRAW\\n' && exec python3 -I ${dir}/tunnel.py ${remotePort} ${mode}\n`,
  );
  const deadline = wait(12000, null, { ref: false }).then(() => {
    throw Error();
  });
  await Promise.race([rawMode, closed, deadline]);
  stop.signal.throwIfAborted();
  const lines = createInterface({ input: helper.stdout });
  void (async () => {
    for await (const line of lines) {
      if (listenHere && line === "READY") {
        ready();
        continue;
      }
      assert(line.startsWith("HD:") && line.length < 32768);
      const frame = line + "\n";
      for (let j = 0; j < frame.length; j += 2048)
        await tty.sendInput(frame.slice(j, j + 2048));
    }
  })().catch(lost);
  await Promise.race([listening, closed, deadline]);
}

async function serve(box, cfg) {
  stage = "Linux environment";
  await command(
    box,
    `set -e; umask 077; mkdir ${dir}; test "$(uname -sm)" = "Linux x86_64"; test "$(id -u)" != 0; python3 -V; git --version`,
  );
  stage = "verified upload";
  await Promise.all([
    upload(box, cfg.fabric, "/tmp/fabric"),
    upload(box, cfg.codex, "/tmp/codex"),
    upload(box, cfg.host, "/tmp/codex-code-mode-host"),
    upload(box, cfg.bwrap, "/tmp/bwrap"),
    upload(box, cfg.guest, "/tmp/guest.py"),
    upload(box, path.join(__dirname, "edits.py"), "/tmp/edits.py"),
    upload(box, tunnel, dir + "/tunnel.py"),
  ]);
  stage = "model tunnel";
  await forward(box, cfg.modelSocket, 19445, false);
  stop.signal.throwIfAborted();
  stage = "guest startup";
  const result = await command(box, `exec python3 -I /tmp/guest.py ${cfg.mac}`);
  const parsed = result.startsWith("{") ? JSON.parse(result).node : result;
  const node = parsed?.node ?? parsed;
  assert.match(node, nodeId);
  assert.notEqual(node, cfg.mac);
  stage = "fabric tunnel";
  await forward(box, cfg.localPort, 19446, true);
  stop.signal.throwIfAborted();
  send({ event: "ready", node });
  await closed;
}

async function check(box, deleted) {
  assert.match(box.id, /^[a-z0-9-]{1,128}$/);
  for (let i = 0; i < 12; i++) {
    const res = await fetch(apiUrl + "/sandbox/" + box.id, {
      headers: { Authorization: "Bearer " + key },
      redirect: "error",
      signal: AbortSignal.timeout(8000),
    });
    if (deleted && res.status === 404) return;
    assert(res.status === 200 && (await res.json()).id === box.id);
    if (!deleted) return;
    await wait(500);
  }
  throw Error();
}

// A timed-out create can appear late. Never retry the create itself.
async function cleanup(api, name, owner, box) {
  const deadline = Date.now() + 10000;
  while (!box) {
    try {
      box = await api.get(name);
      assert(box);
    } catch (err) {
      if (Date.now() >= deadline) throw err;
      await wait(500);
    }
  }
  assert(box.labels.owner === owner);
  await box.delete(30, true).catch(() => {});
  await check(box, true);
}

async function main() {
  const input = createInterface({ input: process.stdin });
  input.on("line", (line) => {
    if (line.trim() === "stop") stop.abort();
  });
  input.on("close", () => stop.abort());
  process.stdout.on("error", () => stop.abort());
  for (const s of ["SIGINT", "SIGTERM", "SIGHUP"])
    process.on(s, () => stop.abort());
  const cfg = configuration(process.argv[2]);
  const name = cfg.name;
  const owner = name.slice(4);
  const packages = path.resolve(cfg.capsule, "packages");
  const { Daytona, Image } = require(
    path.join(packages, "daytona/node_modules/@daytona/sdk"),
  );
  const { Capsule } = await import(
    pathToFileURL(path.join(packages, "core/dist/index.js"))
  );
  const { daytona } = await import(
    pathToFileURL(path.join(packages, "daytona/dist/index.js"))
  );
  const api = new Daytona({
    apiKey: key,
    apiUrl,
    target: "eu",
    requestTimeoutMs: 30000,
    useDeprecatedPolling: true,
    otelEnabled: false,
  });
  const image = Image.base(base).dockerfileCommands([
    "RUN useradd -m -s /bin/bash lab",
    "USER lab",
    "WORKDIR /tmp",
  ]);
  let box,
    attempted = false;
  const client = {
    async create(params, opts) {
      assert(
        params.networkBlockAll &&
          params.ephemeral &&
          params.autoStopInterval === 5,
      );
      assert(params.labels.owner === owner && !attempted);
      stop.signal.throwIfAborted();
      attempted = true;
      box = await api.create(
        {
          name,
          image,
          labels: params.labels,
          user: "lab",
          public: false,
          ephemeral: true,
          networkBlockAll: true,
          autoStopInterval: 5,
          ttlMinutes: 10,
          resources: { cpu: 1, memory: 1, disk: 3 },
        },
        opts,
      );
      return box;
    },
  };
  const capsule = new Capsule({
    adapter: daytona({ client, ephemeral: true, autoStopIntervalMinutes: 5 }),
    policy: { network: { mode: "none" }, limits: { timeoutMs: 90000 } },
  });
  const timer = setTimeout(() => fail("worker deadline"), 480000);
  try {
    stage = "creation";
    await capsule.sandbox.create({
      name,
      labels: { owner },
      image: base,
      timeoutMs: 90000,
    });
    stage = "sandbox isolation";
    await check(box, false);
    assert(
      box.labels.owner === owner &&
        box.networkBlockAll === true &&
        box.public === false &&
        !box.volumes?.length &&
        !box.networkAllowList &&
        !box.domainAllowList &&
        !box.linkedSandboxId &&
        box.user === "lab" &&
        box.cpu === 1 &&
        box.memory === 1 &&
        box.disk === 3,
    );
    if (!stop.signal.aborted) await Promise.race([serve(box, cfg), closed]);
  } catch {
    fail(stage + " failed");
  } finally {
    clearTimeout(timer);
    stop.abort();
    if (attempted) {
      stage = "sandbox deletion confirmation";
      await cleanup(api, name, owner, box);
      send({ event: "deleted", confirmed: true });
    }
  }
}

module.exports = { cleanup };
if (require.main === module) {
  main()
    .catch(() => {
      failure = stage + " failed";
    })
    .finally(() => {
      if (failure) send({ event: "error", message: failure });
      process.stdout.write("", () => process.exit(failure ? 1 : 0));
    });
}
