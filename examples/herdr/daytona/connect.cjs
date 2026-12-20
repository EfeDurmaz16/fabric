const fs = require("node:fs"),
  { spawn } = require("node:child_process"),
  { createHash, randomBytes } = require("node:crypto"),
  { gzipSync } = require("node:zlib"),
  assert = require("node:assert/strict"),
  wait = require("node:timers/promises").setTimeout;
const deadline = (p, t) =>
  Promise.race([
    p,
    wait(t, null, { ref: false }).then(() => {
      throw Error("timeout");
    }),
  ]);
module.exports = async function ({
  box,
  log,
  files,
  snapshot,
  port,
  model,
  invite,
  close,
}) {
  const root = "/tmp/h" + randomBytes(5).toString("hex");
  async function cmd(name, command) {
    const r = await box.process.executeCommand(command, "/tmp", {}, 25);
    if (r.exitCode !== 0) {
      log(name, "exit", r.exitCode);
      throw Error(name);
    }
    return r.result.trim();
  }
  const info = await cmd(
    "env",
    "set -e; umask 077; mkdir " +
      root +
      " " +
      root +
      "/run " +
      root +
      "/config " +
      root +
      "/state; uname -sm; python3 -V; git --version; id -u",
  );
  log(info);
  assert(info.includes("Linux x86_64") && !info.endsWith("\n0"));
  await Promise.all(
    Object.entries(files).map(async ([name, file]) => {
      const bytes = fs.readFileSync(file),
        hash = createHash("sha256").update(bytes).digest("hex");
      if (snapshot) {
        await cmd(
          name,
          `cd ${root} && ln -s /opt/herdr/${name} ${name} && test -x ${name} && echo "${hash}  ${name}" | sha256sum -c -`,
        );
        log(name, "snapshot hash verified");
        return;
      }
      const chunk = 16 * 1024 * 1024;
      for (let offset = 0; offset < bytes.length; offset += chunk) {
        const part = String(offset / chunk).padStart(6, "0");
        await box.fs.uploadFile(
          gzipSync(bytes.subarray(offset, offset + chunk), { level: 1 }),
          root + "/" + name + ".gz." + part,
        );
      }
      await cmd(
        name,
        `cd ${root} && gzip -dc ${name}.gz.* > ${name} && chmod 700 ${name} && echo "${hash}  ${name}" | sha256sum -c -`,
      );
      log(name, "hash verified");
    }),
  );

  const script = require("node:path").join(__dirname, "tunnel.py");
  await box.fs.uploadFile(fs.readFileSync(script), root + "/tunnel.py");
  const cleanup = [];
  async function forward(p) {
    const helper = spawn(
      "/usr/bin/python3",
      ["-I", script, String(p), "connect"],
      { env: { PATH: "/usr/bin:/bin" }, stdio: ["pipe", "pipe", "inherit"] },
    );
    cleanup.push(async () => helper.kill());
    let pending = "",
      ready,
      fail;
    const connected = new Promise((resolve, reject) => {
      ready = resolve;
      fail = reject;
    });
    helper.stdin.on("error", fail);
    helper.on("error", fail);
    function onData(bytes) {
      pending += Buffer.from(bytes).toString("ascii");
      let i;
      while ((i = pending.indexOf("\n")) >= 0) {
        const line = pending.slice(0, i);
        pending = pending.slice(i + 1);
        if (line === "READY") ready();
        else if (line.startsWith("HD:")) helper.stdin.write(line + "\n");
      }
      if (pending.length > 65536) helper.kill();
    }
    const tty = await box.process.createPty({
      id: "hc" + randomBytes(7).toString("hex"),
      cols: 160,
      rows: 40,
      onData,
    });
    cleanup.push(async () =>
      Promise.allSettled([tty.kill(), tty.disconnect()]),
    );
    await tty.waitForConnection();
    void tty.wait().then(() => fail(Error("closed")), fail);
    await tty.sendInput(
      "stty raw -echo && printf '\\n' && exec python3 -I " +
        root +
        "/tunnel.py " +
        p +
        " listen 2>" +
        root +
        "/err" +
        p +
        "\n",
    );
    await deadline(connected, 12000);
    void (async () => {
      for await (const chunk of helper.stdout) {
        for (let j = 0; j < chunk.length; j += 2048)
          await tty.sendInput(chunk.subarray(j, j + 2048).toString("ascii"));
      }
    })().catch(() => helper.kill());
  }
  let hc;
  try {
    await forward(port);
    if (model) await forward(model);
    log("private relay ready");
    hc =
      "env -i PATH=/usr/local/bin:/usr/bin:/bin HOME=" +
      root +
      " SHELL=/bin/sh HC_SESSION=test HC_TEST_ISOLATED=1 XDG_RUNTIME_DIR=" +
      root +
      "/run XDG_STATE_HOME=" +
      root +
      "/state XDG_CONFIG_HOME=" +
      root +
      "/config " +
      root +
      "/hc";
    await box.fs.uploadFile(Buffer.from(invite), root + "/invite");
    await cmd(
      "join",
      hc +
        " join --name box-b < " +
        root +
        "/invite && unlink " +
        root +
        "/invite",
    );
    await cmd("server", hc + " server status");
    log("joined");
    process.stdout.write(root + "/fabric-sync\n");
    await close;
  } finally {
    if (hc) await cmd("stop", hc + " server stop").catch(() => {});
    await Promise.allSettled(cleanup.map((stop) => stop()));
  }
};
