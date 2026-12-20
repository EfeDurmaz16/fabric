const fs = require("node:fs"),
  path = require("node:path"),
  { pathToFileURL } = require("node:url");
const { randomBytes } = require("node:crypto"),
  assert = require("node:assert/strict"),
  wait = require("node:timers/promises").setTimeout;
const key = process.env.DAYTONA_API_KEY;
delete process.env.DAYTONA_API_KEY;
const base = process.env.HERDR_CAPSULE_ROOT;
const model = Number(process.env.HERDR_MODEL_PORT || 0);
const valid = (p) => Number.isInteger(p) && p > 1024 && p < 65536;
const { files, base: pythonBase, format } = require("./image.cjs");
const snapshot = process.env.HERDR_DAYTONA_SNAPSHOT;
async function main() {
  assert(key && path.isAbsolute(base) && (model === 0 || valid(model)));
  for (const file of Object.values(files))
    assert(path.isAbsolute(file) && fs.statSync(file).isFile());
  const input = require("node:readline").createInterface({
    input: process.stdin,
  });
  const [port, invite] = JSON.parse(
    (await require("node:events").once(input, "line"))[0],
  );
  assert(
    valid(port) &&
      port !== model &&
      typeof invite === "string" &&
      invite.trim(),
  );
  const abort = new AbortController();
  for (const s of ["SIGINT", "SIGTERM"]) process.once(s, () => abort.abort());
  const close = new Promise((done) => {
    input.on("close", done);
    abort.signal.addEventListener("abort", done, { once: true });
  });
  const { Daytona, Image } = require(
    path.join(base, "packages/daytona/node_modules/@daytona/sdk"),
  );
  const owner = randomBytes(9).toString("hex");
  const api = new Daytona({
    apiKey: key,
    apiUrl: "https://app.daytona.io/api",
    target: "eu",
    requestTimeoutMs: 30000,
    useDeprecatedPolling: true,
    otelEnabled: false,
  });
  if (snapshot !== undefined) assert.match(snapshot, format);
  const image = Image.base(pythonBase).dockerfileCommands([
    "RUN useradd -m -s /bin/bash lab",
    "USER lab",
    "WORKDIR /tmp",
  ]);
  let box;
  const start = Date.now();
  function log(...msg) {
    console.error((Date.now() - start) / 1000, ...msg);
  }
  async function check(deleted) {
    assert(/^[a-z0-9-]{1,128}$/.test(box.id));
    for (let k = 0; k < 12; k++) {
      const res = await fetch("https://app.daytona.io/api/sandbox/" + box.id, {
        redirect: "error",
        headers: { Authorization: "Bearer " + key },
        signal: AbortSignal.timeout(8000),
      });
      if (deleted && res.status === 404) return;
      assert(res.status === 200 && (await res.json()).id === box.id);
      if (!deleted) return;
      await wait(500);
    }
    throw Error("absence");
  }
  log("Creating one private sandbox", owner);
  const { Capsule } = await import(
    pathToFileURL(path.join(base, "packages/core/dist/index.js"))
  );
  const { daytona } = await import(
    pathToFileURL(path.join(base, "packages/daytona/dist/index.js"))
  );
  const client = {
    create: async (params, opts) => {
      assert(
        params.networkBlockAll &&
          params.ephemeral &&
          params.autoStopInterval === 5 &&
          params.labels.owner === owner &&
          !box,
      );
      if (abort.signal.aborted || process.stdin.readableEnded)
        throw Error("cancelled");
      const {
        language,
        image: unusedImage,
        snapshot: unusedSnapshot,
        resources: unusedResources,
        ...spec
      } = params;
      box = await api.create(
        {
          ...spec,
          ...(snapshot
            ? { snapshot }
            : { image, resources: { cpu: 1, memory: 1, disk: 3 } }),
          user: "lab",
          public: false,
          ttlMinutes: 10,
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
  try {
    await capsule.sandbox.create({
      name: "herdr-" + owner,
      labels: { owner },
      image: "python:3.12-bookworm",
      timeoutMs: 90000,
    });
    await check(false);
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
    log("Daytona GET 200, identity and isolation verified");
    const end = start + 480000;
    await Promise.race([
      require("./connect.cjs")({
        box,
        log,
        files,
        snapshot,
        port,
        model,
        invite,
        close,
      }),
      wait(end - Date.now(), null, { ref: false }).then(() => {
        throw Error("deadline");
      }),
    ]);
    return true;
  } finally {
    if (!box) throw Error("create unconfirmed");
    try {
      await box.delete(30, true);
    } catch {
      log("checking removal");
    }
    await check(true);
    log("Deleted, independent GET 404");
  }
}
main()
  .then((v) => process.exit(v ? 0 : 1))
  .catch((e) => {
    console.error(
      "Daytona provider failed",
      e.name,
      e.response?.status,
      e.stack?.match(/(?:connect|provider)\.cjs:\d+/)?.[0],
    );
    process.exit(1);
  });
