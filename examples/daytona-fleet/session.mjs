// Local session simulator. Both TCP endpoints are real. The middle hop
// models text input and fragmented stdout, without contacting Daytona.
import { once } from 'node:events';
import net from 'node:net';

const host = '127.0.0.1';
const frameBytes = 8192;
const maxLine = 4 * Math.ceil(frameBytes / 3);

async function* sessionText(source) {
  for await (const bytes of source) {
    for (let i = 0; i < bytes.length; i += frameBytes) {
      const line = bytes.subarray(i, i + frameBytes).toString('base64') + '\n';
      // Deliberately split records like a logs callback can.
      for (let j = 0; j < line.length; j += 4096) {
        yield { stream: 'stdout', data: line.slice(j, j + 4096) };
      }
    }
  }
}

export async function* sessionBytes(chunks) {
  let pending = '';
  for await (const { stream, data } of chunks) {
    if (stream === 'stderr') continue;
    if (stream !== 'stdout' || typeof data !== 'string') throw new Error('Invalid channel');
    let start = 0;
    while (start < data.length) {
      const end = data.indexOf('\n', start);
      const stop = end < 0 ? data.length : end;
      if (pending.length + stop - start > maxLine) throw new Error('Frame too large');
      pending += data.slice(start, stop);
      if (end < 0) break;
      const bytes = Buffer.from(pending, 'base64');
      if (!bytes.length || bytes.length > frameBytes || bytes.toString('base64') !== pending) {
        throw new Error('Invalid frame');
      }
      yield bytes;
      pending = '';
      start = end + 1;
    }
  }
  if (pending) throw new Error('Truncated frame');
}

export async function startSessionRelay({ listenPort, guestPort }) {
  if (!Number.isInteger(guestPort) || guestPort < 1 || guestPort > 65535 ||
      !Number.isInteger(listenPort) || listenPort < 0 || listenPort > 65535 ||
      listenPort === guestPort) throw new Error('Expected distinct local ports');
  const sockets = new Set();
  const stats = { up: 0, down: 0 };
  const server = net.createServer({ allowHalfOpen: true }, client => {
    const guest = net.connect({ host, port: guestPort, allowHalfOpen: true });
    for (const socket of [client, guest]) {
      sockets.add(socket);
      socket.once('error', () => { client.destroy(); guest.destroy(); });
      socket.once('close', () => sockets.delete(socket));
    }
    // Do not let a finished readable side destroy the reverse path on
    // Node 22. Flush each writer separately and respect backpressure.
    async function relay(from, to, direction) {
      const input = from.iterator({ destroyOnReturn: false });
      for await (const bytes of sessionBytes(sessionText(input))) {
        stats[direction] += bytes.length;
        if (!to.write(bytes)) await once(to, 'drain');
      }
      to.end();
    }
    void Promise.all([relay(client, guest, 'up'), relay(guest, client, 'down')])
      .catch(() => { client.destroy(); guest.destroy(); });
  });
  server.maxConnections = 32;
  server.listen({ host, port: listenPort, exclusive: true });
  await once(server, 'listening');
  const port = server.address().port;
  if (port === guestPort) {
    server.close();
    throw new Error('Unexpected loopback collision');
  }
  return {
    stats, port,
    async close() {
      const closed = new Promise(resolve => server.close(resolve));
      for (const socket of sockets) socket.destroy();
      await closed;
    },
  };
}
