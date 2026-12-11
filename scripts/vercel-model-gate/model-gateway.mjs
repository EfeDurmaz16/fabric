import { createHash, randomBytes } from "node:crypto";
import { terminalSse } from "./terminal-sse.mjs";

const upstreamOrigin = "https://ai-gateway.vercel.sh";
const requestHeaders = new Set([
  "accept", "content-type", "content-encoding", "user-agent", "openai-beta", "originator",
  "session_id", "thread_id", "x-codex-client", "x-codex-session-id", "x-codex-installation-id",
  "x-codex-parent-thread-id", "x-codex-routing-hint", "x-codex-turn-metadata", "x-codex-turn-state",
  "x-codex-window-id", "x-openai-subagent", "x-openai-internal-codex-responses-lite",
  "if-none-match",
]);
const responseHeaders = new Set([
  "content-type", "cache-control", "retry-after", "openai-model", "x-codex-turn-state", "x-models-etag", "etag",
  "x-ratelimit-limit-requests", "x-ratelimit-limit-tokens", "x-ratelimit-remaining-requests",
  "x-ratelimit-remaining-tokens", "x-ratelimit-reset-requests", "x-ratelimit-reset-tokens",
]);

export function attemptTokenDigest(token) {
  if (typeof token !== "string" || !/^[A-Za-z0-9_-]{43}$/.test(token)
    || Buffer.from(token, "base64url").toString("base64url") !== token) return null;
  return createHash("sha256").update(token, "utf8").digest("hex");
}

export function newAttemptCapability() {
  const token = randomBytes(32).toString("base64url");
  return { token, digest: attemptTokenDigest(token) };
}

function validClientVersion(version) {
  if (version.length > 64) return false;
  const matched = /^(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})\.(0|[1-9][0-9]{0,5})(?:-([A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*))?(?:\+[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)*)?$/.exec(version);
  return Boolean(matched && (!matched[4]
    || matched[4].split(".").every(label => !/^0[0-9]+$/.test(label))));
}

function classify(request, url) {
  if (url.hash) return null;
  if (request.method === "GET" && url.pathname === "/codex/v1/models") {
    if (!url.search) return "models";
    if (url.search.length > 192) return null;
    const fields = [...url.searchParams];
    if (fields.length === 1 && fields[0][0] === "client_version" && validClientVersion(fields[0][1])) {
      return "models";
    }
  }
  if (request.method === "POST" && url.pathname === "/codex/v1/responses" && !url.search) return "responses";
  return null;
}

function selectHeaders(original, selected) {
  return new Headers([...original].filter(([name]) => selected.has(name)));
}

function reject(status) {
  return new Response(null, { status, headers: { "cache-control": "no-store" } });
}

function streamAdmittedBody(upstream, route, signal, cancelled, settled) {
  const reader = upstream.body.getReader();
  const parser = route === "responses" && upstream.status === 200
    && /^text\/event-stream(?:\s*;|$)/i.test(upstream.headers.get("content-type") ?? "")
    ? terminalSse() : null;
  let downstreamCancelled = false;
  let upstreamEof = false;
  return new ReadableStream({
    async pull(stream) {
      try {
        signal.throwIfAborted();
        const part = await reader.read();
        if (downstreamCancelled) return;
        signal.throwIfAborted();
        if (!part.done) {
          parser?.push(part.value);
          stream.enqueue(part.value);
          return;
        }
        upstreamEof = true;
        reader.releaseLock();
        if (route === "models" || parser?.complete()) {
          try { await settled(); } catch { /* Do not retry an ambiguous acknowledgement. */ }
        }
        if (!downstreamCancelled) stream.close();
      } catch {
        cancelled.abort();
        await reader.cancel().catch(() => {});
        if (!downstreamCancelled) stream.error(new Error("model upstream stream interrupted"));
      }
    },
    async cancel() {
      downstreamCancelled = true;
      if (!upstreamEof) {
        cancelled.abort();
        await reader.cancel().catch(() => {});
      }
    },
  }, { highWaterMark: 0 });
}

export function createModelGateway({ gate, upstreamAuthorization, fetch: upstreamFetch = globalThis.fetch }) {
  if (typeof gate?.authorize !== "function" || typeof gate?.complete !== "function"
    || typeof upstreamAuthorization !== "function" || typeof upstreamFetch !== "function") {
    throw new TypeError("Model Gateway requires a gate, trusted upstream token source and fetch");
  }

  return async function handle(request) {
    const url = new URL(request.url);
    const route = classify(request, url);
    if (!route) return reject(404);
    const auth = /^Bearer ([A-Za-z0-9_-]{43})$/.exec(request.headers.get("authorization") ?? "");
    const credentialHash = auth ? attemptTokenDigest(auth[1]) : null;
    if (!credentialHash) return reject(401);
    if (request.signal.aborted) return reject(499);

    // Request IDs must stay stable over ambiguity and never be retried by
    // this gateway. Rust owns the durable unsettled count.
    const requestId = randomBytes(16).toString("hex");
    const admitted = { credentialHash, requestId, route };
    try {
      if (await gate.authorize(admitted) !== true) return reject(403);
    } catch {
      return reject(503);
    }

    const cancelled = new AbortController();
    const signal = AbortSignal.any([request.signal, cancelled.signal]);
    try {
      signal.throwIfAborted();
      const token = await upstreamAuthorization();
      if (typeof token !== "string" || !/^[A-Za-z0-9._~+/=-]{1,16384}$/.test(token)) return reject(503);
      signal.throwIfAborted();
      const headers = selectHeaders(request.headers, requestHeaders);
      headers.set("authorization", "Bearer " + token);
      headers.set("accept-encoding", "identity");
      const target = new URL(url.pathname, upstreamOrigin);
      if (route === "models" && url.search) target.searchParams.set("client_version", url.searchParams.get("client_version"));
      const upstream = await upstreamFetch(target, {
        method: request.method, headers, redirect: "manual", signal,
        ...(route === "responses" ? { body: request.body, duplex: "half" } : {}),
      });
      const reply = selectHeaders(upstream.headers, responseHeaders);
      reply.set("cache-control", "no-store");
      // A non-redirected HTTP 304 cannot legally carry a response body.
      if (route === "models" && upstream.status === 304 && !upstream.redirected && !upstream.body) {
        signal.throwIfAborted();
        try { await gate.complete({ credentialHash, requestId }); } catch { /* Acknowledgement can be ambiguous. */ }
        return new Response(null, { status: 304, headers: reply });
      }
      if ((upstream.status >= 300 && upstream.status < 400) || upstream.redirected || !upstream.body) {
        cancelled.abort();
        await upstream.body?.cancel().catch(() => {});
        return reject(502);
      }
      const body = streamAdmittedBody(upstream, route, signal, cancelled,
        () => gate.complete({ credentialHash, requestId }));
      return new Response(body, { status: upstream.status, headers: reply });
    } catch {
      cancelled.abort();
      return reject(request.signal.aborted ? 499 : 502);
    }
  };
}
