import assert from 'node:assert/strict';
import { randomBytes } from 'node:crypto';
import { once } from 'node:events';
import net from 'node:net';
import { buffer } from 'node:stream/consumers';
import test from 'node:test';
import { sessionBytes, startSessionRelay } from './session.mjs';

const out = data => ({ stream: 'stdout', data });

test('fragmented and combined frames ignore stderr', async () => {
  const chunks = [out('/'), { stream: 'stderr', data: 'AAAA\n' }, out('w==\nAA==\n')];
  assert.deepEqual(await buffer(sessionBytes(chunks)), Buffer.from([255, 0]));
});

test('refuse bad padding, noncanonical, empty, truncated and oversized records', async () => {
  for (const data of ['AA\n', 'AB==\n', 'AA== \n', '\n', 'AA==', 'A'.repeat(11000),
    Buffer.alloc(8193).toString('base64') + '\n']) {
    await assert.rejects(buffer(sessionBytes([out(data)])), /frame/i);
  }
});

test('opaque bytes survive concurrent connections and a half close', { timeout: 10000 }, async t => {
  const guest = net.createServer({ allowHalfOpen: true }, socket => socket.pipe(socket));
  guest.listen(0, '127.0.0.1');
  await once(guest, 'listening');
  t.after(() => guest.close());
  const relay = await startSessionRelay({ listenPort: 0, guestPort: guest.address().port });
  t.after(() => relay.close());
  const inputs = [randomBytes(1), randomBytes(8192), randomBytes(1024 * 1024 + 1)];
  await Promise.all(inputs.map(async input => {
    const client = net.connect(relay.port, '127.0.0.1');
    client.end(input);
    assert.deepEqual(await buffer(client), input);
  }));
  const total = inputs.reduce((n, input) => n + input.length, 0);
  assert.deepEqual(relay.stats, { up: total, down: total });
});

test('a disconnected guest closes its client without taking down the listener', { timeout: 5000 }, async t => {
  const guest = net.createServer(socket => socket.destroy());
  guest.listen(0, '127.0.0.1');
  await once(guest, 'listening');
  t.after(() => guest.close());
  const relay = await startSessionRelay({ listenPort: 0, guestPort: guest.address().port });
  t.after(() => relay.close());
  for (let i = 0; i < 2; i++) {
    const client = net.connect(relay.port, '127.0.0.1');
    client.resume();
    await once(client, 'close');
  }
});
