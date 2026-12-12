#!/usr/bin/env node
// ACP agent executed by the managed Fabric runner. The job carries only receipt.json.
import assert from "node:assert/strict";
import { createHash, createHmac } from "node:crypto";
import { existsSync, readFileSync, writeFileSync, renameSync } from "node:fs";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
const shared = join(import.meta.dirname, "..");
function publish(name, bytes) {
  const dest = join(shared, name),
    tmp = dest + "." + process.pid;
  writeFileSync(tmp, bytes, { flag: "wx", mode: 0o600 });
  renameSync(tmp, dest);
}
async function wait(name) {
  const deadline = Date.now() + 240000;
  while (!existsSync(join(shared, name))) {
    assert(Date.now() < deadline && !existsSync(join(shared, "stop")));
    await delay(10);
  }
  return readFileSync(join(shared, name));
}
if (process.argv[2] === "--version") console.log("pi-workspace 1");
else
  await run().catch((error) => {
    const line = error.stack?.match(/pi-workspace:(\d+)/)?.[1];
    if (existsSync(shared)) publish("fault", JSON.stringify({ line }));
    process.exit(1);
  });

async function run() {
  const scope = readFileSync(join(shared, "scope"), "utf8");
  const sessionFile = "receipt.json";
  const emit = (value) =>
    console.log(JSON.stringify({ jsonrpc: "2.0", ...value }));
  let mode;
  for await (const line of createInterface({ input: process.stdin })) {
    const { method, params, id } = JSON.parse(line);
    const reply = (result) => emit({ id, result });
    if (method === "initialize")
      reply({ protocolVersion: 1, agentCapabilities: { loadSession: true } });
    else if (method === "session/new" && !mode) {
      mode = existsSync(sessionFile) ? "resume" : "start";
      reply({ sessionId: scope });
    } else if (
      method === "session/load" &&
      !mode &&
      params.sessionId === scope
    ) {
      mode = "resume";
      reply({});
    } else if (
      method === "session/prompt" &&
      mode &&
      params.sessionId === scope
    ) {
      assert.equal(readFileSync("fixture.txt", "utf8"), scope);
      if (import.meta.dirname.endsWith("/control")) {
        reply({ stopReason: "end_turn" });
        return;
      }
      const key = readFileSync(join(import.meta.dirname, "key"), "utf8");
      const pid = process.pid;
      const receipt =
        mode === "resume" ? readFileSync(sessionFile, "utf8") : "";
      const mac = createHmac("sha256", key)
        .update(JSON.stringify([scope, mode, receipt, pid]))
        .digest("hex");
      publish(mode + ".request", JSON.stringify({ receipt, mac, pid }));
      const bytes = await wait(mode + ".response");
      if (mode === "start") {
        writeFileSync(sessionFile, bytes, {
          flag: "wx",
          mode: 0o600,
          flush: true,
        });
        publish("ready", createHash("sha256").update(bytes).digest("hex"));
        await wait("crash");
        process.kill(process.pid, "SIGKILL");
      } else {
        assert.equal(bytes.toString(), "completed");
        emit({
          method: "session/update",
          params: {
            sessionId: scope,
            update: {
              sessionUpdate: "agent_message_chunk",
              content: { type: "text", text: "Restored and verified" },
            },
          },
        });
        reply({ stopReason: "end_turn" });
        return;
      }
    } else if (id != null)
      emit({ id, error: { code: -32601, message: "Unsupported request" } });
  }
}
