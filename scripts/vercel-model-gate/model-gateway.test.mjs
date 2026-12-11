import assert from "node:assert/strict";
import test from "node:test";
import { attemptTokenDigest, createModelGateway, newAttemptCapability } from "./model-gateway.mjs";

const capability = newAttemptCapability();
const event = type => 'data: {"type":"' + type + '"}\n\n';
const sse = text => new Response(text, { headers: { "content-type": "text/event-stream" } });
function request(path = "/codex/v1/responses", options = {}) {
  const method = options.method ?? (path.includes("/models") ? "GET" : "POST");
  return new Request("http://127.0.0.1:8674" + path, {
    ...(!["GET", "HEAD"].includes(method) ? { body: '{"stream":true}' } : {}),
    ...options, method,
    headers: { authorization: "Bearer " + capability.token,
      cookie: "sensitive", host: "not-the-upstream.invalid", "x-codex-turn-state": "safe-state", ...options.headers },
  });
}
function fixture(response, opts = {}) {
  const calls = [];
  const gate = {
    async authorize(data) { calls.push(["admit", data]); return opts.authorize ? opts.authorize(data) : true; },
    async complete(data) { calls.push(["complete", data]); return opts.complete ? opts.complete(data) : true; },
  };
  const handle = createModelGateway({
    gate, upstreamAuthorization: async () => "trusted-upstream",
    fetch: async (url, init) => { calls.push(["fetch", { url, init }]); return response(url, init); },
  });
  return { calls, handle };
}

test("opaque token matches the Rust digest format and malformed variants are rejected", () => {
  assert.match(capability.token, /^[A-Za-z0-9_-]{43}$/);
  assert.match(capability.digest, /^[0-9a-f]{64}$/);
  assert.equal(attemptTokenDigest(capability.token), capability.digest);
  assert.equal(attemptTokenDigest(capability.token + "="), null);
  assert.equal(attemptTokenDigest(capability.token.slice(0, -1) + "B"), null);
  assert.notEqual(newAttemptCapability().token, capability.token);
});

test("admission is acknowledged before contacting fixed origin and wire credentials are replaced", async () => {
  const { calls, handle } = fixture(async (url, init) => {
    assert.equal(url.href, "https://ai-gateway.vercel.sh/codex/v1/responses");
    assert.equal(init.redirect, "manual");
    assert.equal(init.headers.get("authorization"), "Bearer trusted-upstream");
    assert.equal(init.headers.get("cookie"), null);
    assert.equal(init.headers.get("host"), null);
    assert.equal(init.headers.get("x-codex-turn-state"), "safe-state");
    assert.equal(await new Response(init.body).text(), '{"stream":true}');
    return sse(event("response.created") + event("response.completed"));
  });
  const reply = await handle(request());
  assert.deepEqual(calls.map(([kind]) => kind), ["admit", "fetch"]);
  assert.equal(calls[0][1].credentialHash, capability.digest);
  assert.equal(calls[0][1].route, "responses");
  assert.match(calls[0][1].requestId, /^[a-f0-9]{32}$/);
  assert.equal(reply.headers.get("cache-control"), "no-store");
  assert.equal(await reply.text(), event("response.created") + event("response.completed"));
  assert.deepEqual(calls[2], ["complete", {
    credentialHash: capability.digest, requestId: calls[0][1].requestId,
  }]);
});

test("non-exact routes and absent or forged bearer never reach the gate", async () => {
  const { calls, handle } = fixture(assert.fail);
  assert.equal((await handle(request("/codex/v1/responses?other=1"))).status, 404);
  assert.equal((await handle(request("/codex/v1/models", { method: "POST" }))).status, 404);
  assert.equal((await handle(request("/codex/v1/respond"))).status, 404);
  assert.equal((await handle(request("/codex/v1/responses", { headers: { authorization: "Bearer fake" } }))).status, 401);
  assert.deepEqual(calls, []);
});

test("declined or ambiguous admission fails closed without upstream", async () => {
  for (const opts of [{ authorize: () => false }, { authorize() { throw new Error("private"); } }]) {
    const { calls, handle } = fixture(assert.fail, opts);
    const reply = await handle(request());
    assert.ok([403, 503].includes(reply.status));
    assert.deepEqual(calls.map(([kind]) => kind), ["admit"]);
    assert.equal(await reply.text(), "");
  }
});

test("GET body is not drained proactively and only its clean EOF completes", async () => {
  let pulls = 0;
  const body = new ReadableStream({
    pull(c) { if (++pulls === 1) c.enqueue(Uint8Array.of(1)); else c.close(); },
  }, { highWaterMark: 0 });
  const { calls, handle } = fixture(() => new Response(body));
  const reply = await handle(request("/codex/v1/models"));
  assert.equal(pulls, 0);
  const reader = reply.body.getReader();
  assert.equal((await reader.read()).value[0], 1);
  assert.equal(pulls, 1);
  assert.equal(calls.at(-1)[0], "fetch");
  assert.equal((await reader.read()).done, true);
  assert.equal(calls.at(-1)[0], "complete");
});

test("catalog client_version and ETag are preserved, and trusted bodyless GET 304 completes", async () => {
  const { calls, handle } = fixture((url, init) => {
    assert.equal(url.href, "https://ai-gateway.vercel.sh/codex/v1/models?client_version=0.172.0");
    assert.equal(init.headers.get("if-none-match"), '"fixture"');
    return new Response(null, { status: 304, headers: { etag: '"fixture"' } });
  });
  for (const query of ["client_version=0.172.0&client_version=1.0.0", "client_version=00.172.0",
    "client_version=1.0.0-01", "client_version=0.172.0&redirect=elsewhere", "other=0.172.0"]) {
    assert.equal((await handle(request("/codex/v1/models?" + query))).status, 404);
  }
  const answer = await handle(request("/codex/v1/models?client_version=0.172.0",
    { headers: { "if-none-match": '"fixture"' } }));
  assert.equal(answer.status, 304);
  assert.equal(answer.headers.get("etag"), '"fixture"');
  assert.equal(answer.body, null);
  assert.deepEqual(calls.map(([kind]) => kind), ["admit", "fetch", "complete"]);
});

test("POST requires allowed terminal SSE plus clean EOF", async () => {
  for (const type of ["response.completed", "response.incomplete", "response.failed"]) {
    const rows = [
      Buffer.from(":keepalive\r\n\r\n"),
      Buffer.from("data: {\"type\":"),
      Buffer.from('\"' + type + '\"}\r\n'),
      Buffer.from("\r\n"),
    ];
    const body = new ReadableStream({
      pull(c) { if (rows.length) c.enqueue(rows.shift()); else c.close(); },
    }, { highWaterMark: 0 });
    const { calls, handle } = fixture(() => new Response(body, { headers: { "content-type": "text/event-stream" } }));
    const reply = await handle(request());
    await reply.text();
    assert.equal(calls.at(-1)[0], "complete");
  }
  for (const response of [
    sse(event("response.created") + "data: [DONE]\n\n"),
    sse('data: {"type":"response.completed"}\n'),
    sse(event("response.completed") + "data: {\"type\":"),
    sse('data: ' + 'x'.repeat(263_000) + "\n\n" + event("response.completed")),
    new Response(event("response.completed"), { status: 429, headers: { "content-type": "text/event-stream" } }),
    new Response(event("response.completed"), { headers: { "content-type": "text/plain" } }),
  ]) {
    const { calls, handle } = fixture(() => response);
    const reply = await handle(request());
    await reply.text();
    assert.deepEqual(calls.map(([kind]) => kind), ["admit", "fetch"]);
  }
});

test("cancellation, upstream stream errors and redirects remain unresolved", async () => {
  const chunks = new TextEncoder().encode(event("response.completed"));
  for (const action of ["cancel", "error", "redirect"]) {
    let pulled = false;
    let signal;
    const body = new ReadableStream({
      pull(controller) {
        if (!pulled) { pulled = true; controller.enqueue(chunks); }
        else controller.error(new Error("do not expose body errors"));
      },
    }, { highWaterMark: 0 });
    const { calls, handle } = fixture((_, init) => {
      signal = init.signal;
      return new Response(body, {
        status: action === "redirect" ? 307 : 200,
        headers: { "content-type": "text/event-stream", location: "https://untrusted.invalid" },
      });
    });
    const reply = await handle(request());
    if (action === "redirect") {
      assert.equal(reply.status, 502);
      assert.equal(reply.headers.get("location"), null);
    } else if (action === "cancel") {
      const reader = reply.body.getReader();
      assert.equal((await reader.read()).value.length, chunks.length);
      await reader.cancel();
    } else {
      await assert.rejects(reply.text(), /stream interrupted/);
    }
    assert.equal(signal.aborted, true);
    assert.deepEqual(calls.map(([kind]) => kind), ["admit", "fetch"]);
  }
});

test("abort after admitted close and a failed completion never retry", async () => {
  const controller = new AbortController();
  const cancelled = fixture(assert.fail, { authorize() { controller.abort(); return true; } });
  assert.equal((await cancelled.handle(request(undefined, { signal: controller.signal }))).status, 499);
  assert.deepEqual(cancelled.calls.map(([kind]) => kind), ["admit"]);
  const checkout = fixture(() => sse(event("response.completed")), { complete() { throw new Error("unavailable"); } });
  assert.equal(await (await checkout.handle(request())).text(), event("response.completed"));
  assert.deepEqual(checkout.calls.map(([kind]) => kind), ["admit", "fetch", "complete"]);
});
