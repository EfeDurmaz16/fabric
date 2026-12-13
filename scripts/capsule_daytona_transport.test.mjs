import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import net from 'node:net';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { openDaytonaBridge } from './capsule_daytona_transport.mjs';

const guestScript = fileURLToPath(new URL('./capsule_vercel_guest.mjs', import.meta.url));
const host = '127.0.0.1';
const connect = bridge => net.connect({ host, port: bridge.port });

test('fresh PTYs carry fragmented binary records through the real guest on parallel and subsequent connections',
  { timeout: 10000 }, async t => {
    const echo = net.createServer(socket => socket.pipe(socket));
    echo.listen(0, host);
    await once(echo, 'listening');
    t.after(() => echo.close());
    const guestPort = echo.address().port;
    const sessions = new Set();
    const killed = new Set();
    const detached = new Set();
    const sandbox = { process: {
      async createPty({ id, onData }) {
        assert.ok(!sessions.has(id));
        sessions.add(id);
        const exit = Promise.withResolvers();
        let guest;
        return {
          async waitForConnection() {},
          wait: () => exit.promise,
          async sendInput(text) {
            if (!guest) {
              assert.equal(text, "stty raw -echo && printf '\\n' && exec node " + guestScript + ' ' + guestPort + '\n');
              onData(Buffer.from('$ ' + text + '\r\n'));
              guest = spawn(process.execPath, [guestScript, String(guestPort)], { stdio: ['pipe', 'pipe', 'inherit'] });
              guest.once('exit', exit.resolve);
              guest.stdout.on('data', data => {
                onData(data.subarray(0, 1));
                onData(data.subarray(1));
              });
              return;
            }
            assert.ok(text.length <= 10926);
            if (!guest.stdin.write(text)) await once(guest.stdin, 'drain');
          },
          async kill() { killed.add(id); guest.kill(); await exit.promise; },
          async disconnect() { detached.add(id); },
        };
      },
    } };
    const bridge = await openDaytonaBridge({ sandbox, guestPort, guestScript });
    t.after(() => bridge.close());
    const payload = randomBytes(163845);
    async function roundtrip() {
      const socket = connect(bridge);
      const read = [];
      let size = 0;
      socket.write(payload);
      for await (const chunk of socket) {
        read.push(chunk);
        size += chunk.length;
        if (size >= payload.length) break;
      }
      assert.deepEqual(Buffer.concat(read), payload);
    }
    await Promise.all([roundtrip(), roundtrip()]);
    await roundtrip();
    await Promise.all([bridge.close(), bridge.close()]);
    const closedLocally = await Promise.race([bridge.disconnected, Promise.resolve(null)]);
    assert.equal(closedLocally,null);
    assert.equal(sessions.size, 3);
    assert.deepEqual(detached, sessions);
    assert.deepEqual(killed, sessions);
    assert.deepEqual(bridge.stats, {
      up: 3 * payload.length, down: 3 * payload.length, failures: 0, connections: 3,
    });
  });

test('reject invalid provider, shell syntax and invalid ports before binding', async () => {
  const valid = { sandbox: { process: { createPty() {} } }, guestScript, guestPort: 7777 };
  for (const change of [
    { sandbox: {} }, { guestScript: '/tmp/relay.mjs\nid' }, { guestScript: '/x;id' },
    { guestScript: '/tmp/../relay' }, { guestPort: 22 }, { listenPort: 65536 },
  ]) {
    await assert.rejects(openDaytonaBridge({ ...valid, ...change }), /Invalid Daytona/);
  }
});

for (const [label, frame] of [
  ['invalid base64', 'D/a==\n'], ['oversize', 'D' + 'A'.repeat(10925)],
  ['duplicate hello', 'R\n'], ['bad frame', 'X\n'], ['remote disconnect', null], ['guest EOF', 'E\n'],
]) {
  test('close on ' + label, { timeout: 3000 }, async t => {
    let cleaned = 0;
    const sandbox = { process: {
      async createPty({ onData }) {
        const exit = Promise.withResolvers();
        return {
          async waitForConnection() {},
          wait: () => exit.promise,
          async sendInput() {
            onData(Buffer.from('R\n'));
            if (frame) onData(Buffer.from(frame));
            else exit.resolve();
          },
          async disconnect() { cleaned++; },
          async kill() { cleaned++; exit.resolve(); },
        };
      },
    } };
    const bridge = await openDaytonaBridge({ sandbox, guestScript, guestPort: 7777 });
    t.after(() => bridge.close());
    const socket = connect(bridge);
    socket.resume();
    await once(socket, 'close');
    await bridge.close();
    assert.equal((await bridge.disconnected).kind,frame === 'E\n' ? 'guest_eof' : 'pty_closed');
    assert.equal(bridge.stats.failures, frame === 'E\n' ? 0 : 1);
    assert.equal(bridge.stats.down, 0);
    assert.equal(cleaned, 2);
  });
}

test('a PTY created after shutdown is terminated without launching a command', { timeout: 3000 }, async () => {
  const requested = Promise.withResolvers();
  const response = Promise.withResolvers();
  const sandbox = { process: { createPty() { requested.resolve(); return response.promise; } } };
  const bridge = await openDaytonaBridge({ sandbox, guestScript, guestPort: 7777 });
  const socket = connect(bridge);
  await requested.promise;
  const closed = bridge.close();
  let cleaned = 0;
  response.resolve({ async kill() { cleaned++; }, async disconnect() { cleaned++; } });
  await closed;
  socket.destroy();
  assert.equal(cleaned, 2);
  assert.equal(bridge.stats.connections, 0);
});

test('shutdown releases a PTY stalled before the guest hello', { timeout: 1500 }, async () => {
  const sent = Promise.withResolvers();
  const stalled = new Promise(() => {});
  let cleaned = 0;
  const sandbox = { process: {
    async createPty() {
      return {
        async waitForConnection() {},
        wait: () => stalled,
        sendInput() { sent.resolve(); return stalled; },
        async kill() { cleaned++; },
        async disconnect() { cleaned++; },
      };
    },
  } };
  const bridge = await openDaytonaBridge({ sandbox, guestScript, guestPort: 7777 });
  const socket = connect(bridge);
  await sent.promise;
  await bridge.close();
  socket.destroy();
  assert.equal(cleaned, 2);
});
