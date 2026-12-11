import { createServer } from "node:http";
import { Readable } from "node:stream";
import { pipeline } from "node:stream/promises";

// Vercel can terminate HTTPS at one explicitly scoped sandbox hostname.
// The default stays loopback-only and works behind a private WSS bridge.
export function modelGatewayHttp(handle, { publicHost } = {}) {
  if (publicHost !== undefined && !/^sb-[a-z0-9-]+\.vercel\.run$/.test(publicHost)) {
    throw new TypeError("unexpected model ingress hostname");
  }
  const server = createServer({ requestTimeout: 30_000, headersTimeout: 10_000 }, async (incoming, outgoing) => {
    const host = incoming.headers.host?.toLowerCase();
    if (publicHost ? ![publicHost, publicHost + ":443"].includes(host)
      : incoming.socket.remoteAddress !== "127.0.0.1") return outgoing.writeHead(403).end();
    if (!["/codex/v1/models", "/codex/v1/responses"].includes(incoming.url)
      && !(incoming.method === "GET" && incoming.url?.startsWith("/codex/v1/models?") && incoming.url.length <= 200)) {
      return outgoing.writeHead(404).end();
    }
    const authCount = incoming.rawHeaders.filter((value, index) => index % 2 === 0
      && value.toLowerCase() === "authorization").length;
    if (authCount !== 1) return outgoing.writeHead(401).end();
    const disconnect = new AbortController();
    const stop = () => disconnect.abort();
    incoming.once("aborted", stop);
    const stoppedWriting = () => { if (!outgoing.writableFinished) stop(); };
    outgoing.once("close", stoppedWriting);
    try {
      const request = new Request("http://127.0.0.1" + incoming.url, {
        method: incoming.method, headers: incoming.headers, signal: disconnect.signal,
        ...(!["GET", "HEAD"].includes(incoming.method) ? { body: Readable.toWeb(incoming), duplex: "half" } : {}),
      });
      const response = await handle(request);
      if (disconnect.signal.aborted) {
        await response.body?.cancel().catch(() => {});
        return;
      }
      outgoing.writeHead(response.status, Object.fromEntries(response.headers));
      if (!response.body) outgoing.end();
      else await pipeline(Readable.fromWeb(response.body), outgoing, { signal: disconnect.signal });
    } catch {
      if (!outgoing.headersSent) outgoing.writeHead(502).end();
      else if (!outgoing.writableEnded) outgoing.destroy();
    } finally {
      outgoing.removeListener("close", stoppedWriting);
      incoming.removeListener("aborted", stop);
    }
  });
  return {
    server,
    listen(port = 0) { return server.listen(port, publicHost ? "0.0.0.0" : "127.0.0.1"); },
  };
}

export function modelGatewayLoopback(handle) { return modelGatewayHttp(handle); }
