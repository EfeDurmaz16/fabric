#!/usr/bin/env node
// A single-purpose ACP v1 harness. Only an acknowledged checkpoint enables readback.
import assert from "node:assert/strict";
import { createHash, randomUUID } from "node:crypto";
import { existsSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { createInterface } from "node:readline";

if (process.argv[2] === "--version") {
  console.log("pi-workspace 1");
} else {
  await run().catch(error => {
    const frame = error.stack?.split("\n").find(line => line.includes("/pi-workspace:"));
    writeFileSync(join(import.meta.dirname, "fault"), JSON.stringify({ type: error.name, line: frame?.match(/pi-workspace:(\d+)/)?.[1] }));
    process.exitCode = 1;
    process.stdin.destroy();
  });
}

async function run() {
  const shared = import.meta.dirname;
  const config = JSON.parse(readFileSync(join(shared, "settings.json")));
  process.env.DOCKER_HOST = config.host;
  const { openWorkspace } = await import("@capsule-sdk/pi-durable");
  const { BACKGROUND_CONTEXT: context } = await import("@earendil-works/chord/context");
  const { createModels } = await import("@earendil-works/pi-ai/models");
  const { createRegistry, Harness } = await import("@earendil-works/pi-durable");
  const { openNodeSqliteStorage } = await import("@earendil-works/pi-durable/storage/sqlite/node");
  const sessionFile = "pi-proof.json";
  async function waitFor(marker) {
    const deadline = Date.now() + 120_000;
    while (!existsSync(join(shared, marker))) {
      assert(Date.now() < deadline && !existsSync(join(shared, "stop")));
      await delay(100);
    }
  }
  let mode;
  const send = (value) => console.log(JSON.stringify({ jsonrpc: "2.0", ...value }));
  for await (const line of createInterface({ input: process.stdin })) {
    const { method, params, id } = JSON.parse(line);
    const reply = (result) => send({ id, result });
    if (method === "initialize") {
      reply({ protocolVersion: 1, agentCapabilities: { loadSession: true } });
    } else if (method === "session/new" && !mode) {
      mode = existsSync(sessionFile) ? "verify" : "write";
      reply({ sessionId: config.scope });
    } else if (method === "session/load" && !mode && params.sessionId === config.scope) {
      mode = "verify";
      reply({});
    } else if (method === "session/prompt" && mode && params.sessionId === config.scope) {
      const storage = await openNodeSqliteStorage(join(shared, "conversation.sqlite"));
      let workspace;
      const harness = await Harness.open(storage, {
        models: createModels(), registry: createRegistry(),
        env: (request) => workspace.environment(request),
      }, context);
      try {
        const conversation = await harness.root(context);
        const options = { scope: config.scope, conversationId: String(conversation.id), stateDir: join(shared, "state"), image: config.image };
        const prior = mode === "verify" && JSON.parse(readFileSync(sessionFile));
        if (prior) assert.equal(prior.conversationId, conversation.id);
        // Never initialize a second write, even if a restart lost its ACP session.
        if (!prior) writeFileSync(join(shared, "owner.json"), JSON.stringify({ conversationId: options.conversationId }), { flag: "wx" });
        workspace = await openWorkspace(options);
        try {
          const { sandboxId } = workspace;
          const env = workspace.environment({ conversationId: conversation.id });
          const path = "ledger.txt";
          if (!prior) assert.ok((await env.appendFile(path, randomUUID() + "\n", context)).ok);
          const data = await env.readTextFile(path, context);
          assert.ok(data.ok);
          assert.match(data.value, /^[a-f0-9-]{36}\n$/);
          const digest = createHash("sha256").update(data.value).digest("hex");
          const proof = { conversationId: conversation.id, sandboxId, digest };
          if (!prior) {
            const submission = await conversation.submit({ type: "write", entry: { kind: "fabric.proof", data: digest } }, context);
            assert.equal((await submission.wait(context)).status, "done");
            writeFileSync(sessionFile, JSON.stringify({ ...proof, submissionId: submission.id }), { flag: "wx" });
            // Fabric refuses a live docker exec subprocess during capture.
            await workspace.close();
            writeFileSync(join(shared, "ready.json"), JSON.stringify(proof));
            await waitFor("reopen");
            workspace = await openWorkspace(options);
            assert.equal(workspace.sandboxId, sandboxId);
            writeFileSync(join(shared, "active"), "ready");
            await waitFor("crash");
            process.kill(process.pid, "SIGKILL");
          }
          const { submissionId, ...expected } = prior;
          assert.deepEqual(proof, expected);
          const restored = await harness.submission(submissionId, context);
          const status = await restored.status(context);
          assert.equal(status.status, "done");
          const entry = await conversation.commit(tx => tx.entry(status.entry), context);
          assert.equal(entry.kind, "fabric.proof");
          assert.equal(entry.data, digest);
          writeFileSync(join(shared, "verified.json"), JSON.stringify(proof), { flag: "wx" });
          send({ method: "session/update", params: { sessionId: config.scope,
            update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text: digest } } } });
        } finally {
          await workspace.close();
        }
      } finally {
        await harness.close(context);
      }
      reply({ stopReason: "end_turn" });
      return;
    } else if (id != null) {
      send({ id, error: { code: -32601, message: "Unsupported request" } });
    }
  }
}
