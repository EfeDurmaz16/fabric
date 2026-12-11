import assert from 'node:assert/strict';
import { once } from 'node:events';
import net from 'node:net';

const MAX_FRAME = 8192;
const MAX_LINE = Math.ceil(MAX_FRAME / 3) * 4 + 1;
const MAX_SOCKETS = 16;
// Below the SDK's 512 KiB stdin POST limit after base64 framing.
const MAX_STDIN_FRAMES = 32;

export async function openBridge({ localPort, guestPort, guestScript, onRelayLoss }) {
  let sandbox;
  const sockets = new Set();
  const server = net.createServer({ allowHalfOpen: true, pauseOnConnect: true }, socket => {
    if (!sandbox || sockets.size >= MAX_SOCKETS) {
      socket.destroy();
      return;
    }
    socket.setNoDelay(true);
    sockets.add(socket);
    const controller = new AbortController();
    socket.on('error', () => socket.destroy());
    socket.once('close', () => {
      sockets.delete(socket);
      controller.abort();
    });
    void forward(sandbox, guestPort, guestScript, socket, controller.signal, onRelayLoss)
      .catch(() => socket.destroy());
  });
  server.listen({ host: '127.0.0.1', port: localPort, exclusive: true });
  await once(server, 'listening');
  return {
    attach(value) { sandbox = value; },
    async close() {
      for (const socket of sockets) socket.destroy();
      await new Promise((resolve, reject) => server.close(error => error ? reject(error) : resolve()));
    },
  };
}

// The Sandbox API streams text logs. Base64 records preserve Fabric's opaque
// TLS frames. The provider already authenticates calls to the owned sandbox.
// This relay binds to loopback and targets only the Fabric daemon's guest port.
async function forward(sandbox, guestPort, guestScript, socket, signal, onRelayLoss) {
  const command = await sandbox.runCommand({
    cmd: 'node', args: [guestScript, String(guestPort)], stdin: true, detached: true, signal,
  });
  const terminate = () => { void command.kill().catch(() => {}); };
  signal.addEventListener('abort', terminate, { once: true });
  if (signal.aborted) {
    terminate();
    return;
  }
  let input = Promise.resolve();
  let ready = false;
  let lossReported = false;
  const reportLoss = () => {
    if (ready && !signal.aborted && !lossReported) {
      lossReported = true;
      onRelayLoss?.();
    }
  };
  try {
    socket.on('data', chunk => {
      socket.pause();
      input = input.then(async () => {
        let offset = 0;
        while (offset < chunk.length) {
          const frames = [];
          const end = Math.min(offset + MAX_STDIN_FRAMES * MAX_FRAME, chunk.length);
          for (; offset < end; offset += MAX_FRAME) {
            const data = chunk.subarray(offset, offset + MAX_FRAME).toString('base64');
            frames.push('D' + data + '\n');
          }
          await command.writeStdin(frames.join(''), { abortSignal: signal });
        }
        socket.resume();
      });
      void input.catch(() => {
        reportLoss();
        socket.destroy();
      });
    });
    socket.on('end', () => {
      void input.then(() => command.closeStdin({ abortSignal: signal })).catch(() => socket.destroy());
    });
    let pending = '';
    for await (const log of command.logs({ signal })) {
      if (log.stream !== 'stdout') continue;
      pending += log.data;
      for (;;) {
        const end = pending.indexOf('\n');
        if (end < 0) break;
        const line = pending.slice(0, end).trimEnd();
        pending = pending.slice(end + 1);
        if (line === 'R' && !ready) {
          ready = true;
          socket.resume();
        } else if (line === 'E' && ready) {
          reportLoss();
          socket.end();
        } else {
          assert.ok(ready && line.length <= MAX_LINE && /^D[A-Za-z0-9+/]+={0,2}$/.test(line),
            'Malformed Fabric relay frame');
          if (!socket.write(Buffer.from(line.slice(1), 'base64'))) {
            await once(socket, 'drain', { signal });
          }
        }
      }
      assert.ok(pending.length <= MAX_LINE, 'Oversized Fabric relay frame');
    }
  } finally {
    reportLoss();
    socket.destroy();
    signal.removeEventListener('abort', terminate);
    terminate();
  }
}
