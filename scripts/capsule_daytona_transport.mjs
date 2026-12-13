import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import net from 'node:net';

const FRAME = 8192;
const MAX_LINE = Math.ceil(FRAME / 3) * 4 + 1;
const MAX_PENDING = 1024 * 1024;
const MAX_SESSIONS = 16;

// Each TCP connection gets an isolated raw PTY. Only framed, opaque Fabric
// traffic crosses it. The paired peers still authenticate each other over TLS.
export async function openDaytonaBridge({ sandbox, guestScript, guestPort, listenPort = 0 }) {
  if (typeof sandbox?.process?.createPty !== 'function' ||
      typeof guestScript !== 'string' || !/^\/[a-zA-Z0-9_./-]{1,1023}$/.test(guestScript) ||
      guestScript.split('/').includes('..') ||
      !Number.isInteger(guestPort) || guestPort < 1024 || guestPort > 65535 ||
      !Number.isInteger(listenPort) || listenPort < 0 || listenPort > 65535) {
    throw new Error('Invalid Daytona bridge configuration');
  }
  const command = "stty raw -echo && printf '\\n' && exec node " + guestScript + ' ' + guestPort + '\n';
  const stats = { up: 0, down: 0, connections: 0, failures: 0 };
  // One authenticated Fabric peer per bridge in the recovery experiment.
  // This is a wakeup only. The authority must confirm session loss itself.
  const loss = Promise.withResolvers();
  function notify(kind) {
    if (!closing) loss.resolve({kind, at:Date.now()});
  }
  const active = new Map();
  const server = net.createServer({ pauseOnConnect: true }, socket => {
    if (active.size >= MAX_SESSIONS) return socket.destroy();
    socket.setNoDelay(true);
    const task = forward(socket, sandbox.process, command, stats, notify)
      .finally(() => active.delete(socket));
    active.set(socket, task);
  });
  server.listen({ host: '127.0.0.1', port: listenPort, exclusive: true });
  await once(server, 'listening');
  let closing;
  async function close() {
    const stopped = new Promise(resolve => server.close(resolve));
    for (const socket of active.keys()) socket.destroy();
    // Closing the listener must not depend on an unreachable provider. Late
    // createPty resolutions still see the destroyed socket and clean up.
    let timer;
    try {
      await stopped;
      await Promise.race([
        Promise.allSettled(active.values()),
        new Promise(resolve => { timer = setTimeout(resolve, 2000); }),
      ]);
    } finally {
      clearTimeout(timer);
    }
  }
  return { port: server.address().port, stats, disconnected:loss.promise, close: () => closing ??= close() };
}

async function forward(socket, provider, command, stats, notify) {
  const fail = () => {
    if (!socket.destroyed) {
      stats.failures++;
      if (ready && !ended) notify('pty_closed');
    }
    socket.destroy();
  };
  socket.on('error', fail);
  const closed = new Promise(resolve => socket.once('close', resolve));
  const timer = setTimeout(fail, 10000);
  let tty;
  let pending = '';
  let ready = false;
  let ended = false;

  function onData(bytes) {
    if (socket.destroyed) return;
    if (bytes.byteLength > MAX_PENDING) return fail();
    const text = Buffer.from(bytes).toString('utf8');
    let offset = 0;
    while (offset < text.length) {
      const end = text.indexOf('\n', offset);
      const stop = end < 0 ? text.length : end;
      if (pending.length + stop - offset > MAX_LINE) return fail();
      pending += text.slice(offset, stop);
      if (end < 0) return;
      offset = end + 1;
      const line = pending;
      pending = '';
      if (!ready) {
        // Ignore shell prompts and echoed setup commands until the guest
        // confirms its own loopback connection.
        if (line !== 'R' || !tty) continue;
        clearTimeout(timer);
        ready = true;
        stats.connections++;
        socket.resume();
      } else if (line === 'E') {
        ended = true;
        socket.end();
        notify('guest_eof');
        return;
      } else {
        if (ended || line[0] !== 'D') return fail();
        const data = Buffer.from(line.slice(1), 'base64');
        // Daytona callback delivery cannot be paused. Drop a stalled peer
        // rather than queue unlimited data or silently truncate a TLS record.
        if (!data.length || data.length > FRAME || data.toString('base64') !== line.slice(1) ||
            socket.writableLength + data.length > MAX_PENDING) return fail();
        socket.write(data);
        stats.down += data.length;
      }
    }
  }

  try {
    tty = await provider.createPty({
      id: 'fabric' + randomBytes(12).toString('hex'), cols: 160, rows: 24, onData,
    });
    if (socket.destroyed) return;
    await Promise.race([tty.waitForConnection(), closed]);
    if (socket.destroyed) return;
    void tty.wait().then(() => { if (!ended) fail(); }, fail);
    socket.on('data', async chunk => {
      socket.pause();
      try {
        for (let i = 0; i < chunk.length && !socket.destroyed; i += FRAME) {
          const raw = chunk.subarray(i, i + FRAME);
          await tty.sendInput('D' + raw.toString('base64') + '\n');
          stats.up += raw.length;
        }
        socket.resume();
      } catch {
        fail();
      }
    });
    await Promise.race([tty.sendInput(command), closed]);
    await closed;
  } catch {
    fail();
  } finally {
    clearTimeout(timer);
    if (tty) {
      await Promise.allSettled([tty.kill(), tty.disconnect()]);
    }
  }
}
