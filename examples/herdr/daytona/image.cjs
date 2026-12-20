const fs = require("node:fs");
const path = require("node:path");
const assert = require("node:assert/strict");
const { randomBytes } = require("node:crypto");
const wait = require("node:timers/promises").setTimeout;
const base =
  "python@sha256:bbd44eaa651f18cc0807e7bc5f758bbfc87470bf3e27dd6e471022a9b325dd9d";
const files = {
  hc: process.env.HERDR_HC_LINUX,
  "fabric-sync": process.env.HERDR_SYNC_LINUX,
  codex: process.env.HERDR_CODEX_LINUX,
};
const format = /^herdr-[0-9a-f]{24}$/;
module.exports = { base, files, format };

async function main(action, name) {
  const { Daytona, Image, DaytonaNotFoundError } = require(
    path.join(
      process.env.HERDR_CAPSULE_ROOT,
      "packages/daytona/node_modules/@daytona/sdk",
    ),
  );
  assert(process.env.DAYTONA_API_KEY);
  const api = new Daytona({
    apiKey: process.env.DAYTONA_API_KEY,
    apiUrl: "https://app.daytona.io/api",
    target: "eu",
    otelEnabled: false,
    requestTimeoutMs: 120000,
  });
  if (action === "delete") {
    assert.match(name, format);
    const snap = await api.snapshot.get(name);
    assert.equal(snap.name, name);
    await api.snapshot.delete(snap);
    for (let i = 0; i < 60; i++) {
      try {
        await api.snapshot.get(snap.id);
      } catch (e) {
        if (e instanceof DaytonaNotFoundError)
          return console.log("Snapshot removal confirmed");
        throw e;
      }
      await wait(1000);
    }
    throw Error("Snapshot removal unconfirmed");
  }
  assert(action === "build" && !name);
  name = "herdr-" + randomBytes(12).toString("hex");
  console.error("Building", name);
  const tmp = fs.mkdtempSync(
    path.join(require("node:os").tmpdir(), "herdr-build-"),
  );
  const cwd = process.cwd();
  const start = performance.now();
  try {
    process.chdir(tmp);
    let image = Image.base(base);
    for (const [tool, file] of Object.entries(files)) {
      assert(path.isAbsolute(file));
      fs.copyFileSync(file, tool);
      image = image.addLocalFile(tool, "/opt/herdr/" + tool);
    }
    image = image.dockerfileCommands([
      "RUN chmod 755 /opt/herdr/* && useradd -m -s /bin/bash lab",
      "USER lab",
      "WORKDIR /tmp",
    ]);
    const snap = await api.snapshot.create(
      {
        name,
        regionId: "eu",
        resources: { cpu: 1, memory: 1, disk: 3 },
        image,
      },
      { timeout: 480 },
    );
    const check = await api.snapshot.get(snap.id);
    assert.equal(check.name, name);
    assert.equal(check.state, "active");
    console.error("Active after", Math.round(performance.now() - start), "ms");
    console.log(name);
  } finally {
    process.chdir(cwd);
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}
if (require.main === module)
  main(...process.argv.slice(2)).catch((e) => {
    console.error(
      e.name,
      e.statusCode,
      String(e.message)
        .replaceAll(process.env.DAYTONA_API_KEY || "N/A", "[secret]")
        .replace(/https?:\S+/g, "[url]")
        .slice(0, 160),
    );
    process.exitCode = 1;
  });
