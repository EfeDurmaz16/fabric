import assert from "node:assert/strict";
import { once } from "node:events";
import { chmod, mkdtemp, rm } from "node:fs/promises";
import { request as httpRequest } from "node:http";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { createModelGateIpc } from "./model-gate-ipc.mjs";
import { createModelGateway, newAttemptCapability } from "./model-gateway.mjs";
import { modelGatewayHttp } from "./loopback-adapter.mjs";

test("IPC writes the Rust operations and fails closed on broad sockets and ambiguous replies", async t => {
  const directory = await mkdtemp(join(tmpdir(), "model-gate-wire-"));
  const path = join(directory, "gate.sock");
  const received = [];
  let reply = '{"ok":true}\n';
  const server = createServer({ allowHalfOpen: true }, socket => {
    let input = "";
    socket.setEncoding("utf8");
    socket.on("data", chunk => {
      input += chunk;
      if (!input.endsWith("\n")) return;
      received.push(JSON.parse(input));
      socket.end(reply);
    });
  }).listen(path);
  t.after(async () => {
    await new Promise(resolve => server.close(resolve));
    await rm(directory, { recursive: true, force: true });
  });
  await once(server, "listening");
  await chmod(path, 0o600);
  const model = createModelGateIpc({ socketPath: path });
  const { digest } = newAttemptCapability();
  const requestId = "b".repeat(32);
  const binding = { job: "1".repeat(26), attempt: "2".repeat(26), operation: "fixture", node: "fab1" + "b".repeat(52) };
  assert.equal(await model.register({ ...binding, digest }), true);
  assert.equal(await model.authorize({ credentialHash: digest, requestId, route: "models" }), true);
  reply = '{"ok":false}\n';
  assert.equal(await model.complete({ credentialHash: digest, requestId }), false);
  assert.equal(await model.fence(binding), false);
  assert.equal(await model.fenceDisconnected(binding), false);
  assert.deepEqual(received, [
    { op: "model_gate_register", ...binding, digest },
    { op: "model_gate_admit", digest, request_id: requestId },
    { op: "model_gate_complete", digest, request_id: requestId },
    { op: "model_gate_fence", ...binding },
    { op: "model_gate_fence", ...binding, require_disconnected: true },
  ]);
  reply = '{"ok":true}\n{"ok":true}\n';
  await assert.rejects(model.authorize({ credentialHash: digest, requestId }), /local model gate unavailable/);
  await chmod(path, 0o666);
  await assert.rejects(model.authorize({ credentialHash: digest, requestId }), /local model gate unavailable/);
  assert.equal(received.length, 6);
});

test("public ingress authenticates the fixed host and exposes only the Codex request routes", async t => {
  const publicHost = "sb-fixture-8080.vercel.run";
  const { token, digest } = newAttemptCapability();
  const ops = [];
  const gateway = createModelGateway({
    gate: {
      authorize(data) { ops.push(["admit", data]); return data.credentialHash === digest; },
      complete(data) { ops.push(["complete", data]); return true; },
    },
    upstreamAuthorization: () => "trusted-authority-token",
    fetch: async (url, init) => {
      assert.equal(url.href, "https://ai-gateway.vercel.sh/codex/v1/models?client_version=0.172.0");
      assert.equal(init.headers.get("authorization"), "Bearer trusted-authority-token");
      return new Response("{}");
    },
  });
  const ingress = modelGatewayHttp(gateway, { publicHost });
  const server = ingress.server.listen(0, "127.0.0.1");
  t.after(() => new Promise(resolve => server.close(resolve)));
  await once(server, "listening");
  const call = (path, host, auth = ["Authorization", "Bearer " + token]) => new Promise((resolve, reject) => {
    const req = httpRequest({
      host: "127.0.0.1", port: server.address().port, path, headers: ["Host", host, ...auth],
    }, response => {
      let body = "";
      response.setEncoding("utf8");
      response.on("data", chunk => { body += chunk; });
      response.once("end", () => resolve([response.statusCode, body]));
      response.once("error", reject);
    });
    req.once("error", reject);
    req.end();
  });
  const route = "/codex/v1/models?client_version=0.172.0";
  assert.deepEqual(await call(route, "localhost"), [403, ""]);
  assert.deepEqual(await call("/model_gate_register", publicHost), [404, ""]);
  assert.deepEqual(await call(route, publicHost, []), [401, ""]);
  assert.deepEqual(await call(route, publicHost, [
    "Authorization", "Bearer " + token, "Authorization", "Bearer " + token,
  ]), [401, ""]);
  assert.deepEqual(await call(route, publicHost + ":443"), [200, "{}"]);
  assert.equal(ops.length, 2);
  assert.equal(ops[0][1].requestId, ops[1][1].requestId);
});
