import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, readFile, readdir, realpath, rm } from 'node:fs/promises';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { test } from 'node:test';
import { startBroker } from './lease-broker.mjs';
import { prepareResident, startResident } from './resident.mjs';

test('resident relay isolates concurrent sessions and cancels only the owning lease', {
  timeout: 30_000, skip: !process.env.FABRIC_BIN && 'Enable the local Rust harness tests',
}, async t => {
  const home = await realpath(await mkdtemp('/tmp/fab-resident-'));
  let relay, broker, close;
  const children = [];
  t.after(async () => {
    for (const child of children) child.kill();
    await close?.();
    await broker?.close();
    await relay?.close();
    await rm(home, { recursive: true, force: true });
  });
  relay = await prepareResident();
  broker = await startBroker();
  close = await startResident(home, broker.sockets.local);
  async function connect() {
    const child = spawn(relay.binary, [], { cwd: home, env: { HOME: home } });
    children.push(child);
    const closed = once(child, 'close');
    const lines = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
    const send = (method, id, params) => child.stdin.write(JSON.stringify({ method, id, params }) + '\n');
    const read = async () => JSON.parse((await lines.next()).value);
    send('initialize', 1, { protocolVersion: 1 });
    assert.equal((await read()).result.protocolVersion, 1);
    send('session/new', 2, { cwd: '/' });
    assert.equal((await read()).error.code, -32602);
    send('session/new', 3, { cwd: home });
    const { sessionId } = (await read()).result;
    const prompt = text => send('session/prompt', 4, { sessionId, prompt: [{ type:'text', text }] });
    const cancel = () => send('session/cancel', null, { sessionId });
    return { read, prompt, cancel, sessionId, closed, child };
  }
  const blocked = randomUUID(), valid = randomUUID(), disconnected = randomUUID();
  const started = Promise.withResolvers(), lost = Promise.withResolvers();
  const connected = Promise.withResolvers(), aborted = Promise.withResolvers();
  const keys = [];
  broker.bind(async (name, key, signal) => {
    keys.push([name, key]);
    if (key === disconnected) {
      connected.resolve();
      await once(signal, 'abort');
      aborted.resolve();
    }
    if (key === blocked) {
      started.resolve();
      await once(signal, 'abort');
      lost.resolve();
    }
  });
  const [a,b] = await Promise.all([connect(), connect()]);
  assert.notEqual(a.sessionId, b.sessionId);
  a.prompt(blocked);
  await started.promise;
  a.cancel();
  b.prompt(valid);
  assert.equal((await a.read()).error.code, -32603);
  await lost.promise;
  assert.equal((await b.read()).result.stopReason, 'end_turn');
  b.prompt(randomUUID());
  assert.equal((await b.read()).error.code, -32602);
  const c = await connect();
  c.prompt('invalid key');
  assert.equal((await c.read()).error.code, -32603);
  const d = await connect();
  d.prompt(disconnected);
  await connected.promise;
  d.child.kill();
  await d.closed;
  await aborted.promise;
  assert.deepEqual(keys, [['local', blocked], ['local', valid], ['local', disconnected]]);
  const path = join(home, '.fabric-lease');
  assert.deepEqual(await readdir(path), [b.sessionId + '.json']);
  assert.deepEqual(JSON.parse(await readFile(join(path, b.sessionId + '.json'), 'utf8')),
    { sessionId: b.sessionId, stopReason: 'end_turn' });
  for (const client of [a, b, c]) {
    client.child.stdin.end();
    assert.deepEqual(await client.closed, [0, null]);
  }
});
