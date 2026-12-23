// Each local daemon gets its own socket. Never accept a runner name from
// the client. The host checks the opaque key against the authority's grant.
import { once } from 'node:events';
import { mkdtemp, rmdir } from 'node:fs/promises';
import { createServer } from 'node:net';
import { join } from 'node:path';

const keyLine = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\n$/;

export async function startBroker() {
  const root = await mkdtemp('/tmp/fab-lease-');
  const sockets = {};
  const servers = [];
  const peers = new Set();
  let handler, closing;

  function accept(name, socket) {
    const run = handler;
    const abort = new AbortController();
    let data = '', started = false, settled = false;
    peers.add(socket);
    socket.on('error', () => socket.destroy());
    socket.on('close', () => {
      peers.delete(socket);
      if (!settled) abort.abort();
    });
    if (!run || closing) return socket.destroy();
    socket.setTimeout(5000, () => socket.destroy());
    function finish(reply) {
      if (socket.destroyed || settled) return;
      settled = true;
      socket.setTimeout(1000);
      socket.end(reply);
    }
    socket.on('data', async chunk => {
      if (started || data.length + chunk.length > 37) return socket.destroy();
      data += chunk.toString('latin1');
      if (data.length < 37 && !data.includes('\n')) return;
      started = true;
      if (!keyLine.test(data)) return finish('fail\n');
      socket.setTimeout(60_000);
      try {
        await run(name, data.slice(0, -1), abort.signal);
        finish('ok\n');
      } catch {
        finish('fail\n');
      }
    });
  }

  function bind(next) {
    if (closing || typeof next !== 'function') throw new Error('Invalid broker binding');
    handler = next;
  }

  function close() {
    return closing ??= (async () => {
      const stopped = servers.map(server => new Promise(resolve => server.close(resolve)));
      for (const socket of peers) socket.destroy();
      await Promise.all(stopped);
      await rmdir(root);
    })();
  }

  try {
    for (const name of ['local', 'vercel', 'daytona']) {
      sockets[name] = join(root, name + '.sock');
      const server = createServer(socket => accept(name, socket));
      servers.push(server);
      server.maxConnections = 32;
      server.listen(sockets[name]);
      await once(server, 'listening');
    }
    return { sockets, bind, close };
  } catch (error) {
    await close();
    throw error;
  }
}
