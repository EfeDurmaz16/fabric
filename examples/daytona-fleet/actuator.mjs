// Test actuator only. No remote execution or real provider configuration.
import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import { once } from 'node:events';
import { appendFileSync, existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { basename, join } from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';
import { startSessionRelay } from './session.mjs';

const [capsule, origin, binary, root, node, job, operation, start, ttl] = process.argv.slice(2);
assert.match(origin, /^http:\/\/127\.0\.0\.1:[0-9]+$/);
assert.equal(process.env.FABRIC_CAPSULE_VERIFIED_STOP, '1');
const read = path => readFileSync(path, 'utf8').trim();
const home = read(join(root, node + '.path'));
const lane = basename(home);
assert.match(lane, /^[ps][01]$/);
const target = lane.endsWith('0') ? 'us' : 'eu';
const request = {
  lease: [node, job, operation].join('/'), target, snapshot: 'fabric-local-fixture',
  requestedAtMs: Number(start), ttlMs: Number(ttl),
};
const file = name => join(home, name);
appendFileSync(file('requests'), [node, job, operation, start, ttl].join(' ') + '\n');
// Keep the original fault test's single refusal before any side effect.
if (lane === 's0' && !existsSync(file('throttled'))) {
  mkdirSync(file('throttled'));
  process.exit(75);
}
if (lane.startsWith('s')) {
  const old = read(file('predecessor'));
  assert.ok(existsSync(join(root, 'authority/capsule-pool.leases', old + '.' + job + '.released')));
}
const load = pkg => import(pathToFileURL(join(capsule, 'packages', pkg, 'dist/index.js')));
const { daytonaWorkerPool } = await load('bridge-worker');
const { localDaytonaWorkerClient } = await load('daytona');
const client = localDaytonaWorkerClient({ origin, target });
// Lose a successful reply between the SDK and the pool on one primary.
// The pool must adopt the unique owned resource through a label lookup.
if (lane === 'p0') {
  const create = client.create;
  client.create = async spec => {
    await create(spec);
    throw new Error('Injected lost create reply');
  };
}
const pool = daytonaWorkerPool({
  owner: 'fabric-local-demo', client, statePath: join(root, 'leases-' + lane + '.sqlite'),
});

async function guestPort(env, child) {
  for (let i = 0; i < 150 && child.exitCode === null && !child.signalCode; i++) {
    if (existsSync(file('fabric.sock'))) {
      let raw;
      try {
        raw = execFileSync(binary, ['--json', 'node', 'id'], {
          env, timeout: 2000, encoding: 'utf8', stdio: ['ignore', 'pipe', 'ignore'],
        });
      } catch { await delay(40); continue; }
      const info = JSON.parse(raw).node;
      assert.equal(info.node, node);
      assert.match(info.listen, /^127\.0\.0\.1:\d+$/);
      return Number(info.listen.split(':')[1]);
    }
    await delay(40);
  }
  throw new Error('Local guest did not bind');
}

async function exercise() {
  assert.equal(process.env.FABRIC_CAPSULE_DRAIN, '0');
  const { id } = await pool.ensure(request);
  const env = { ...process.env, HOME: home + '.home', FABRIC_HOME: home, FAKE_CODEX_BURST_DELAY: '0' };
  const child = spawn(binary, ['serve', '--listen', '127.0.0.1:0', '--wire', 'tcp-tls'], {
    env, stdio: ['ignore', 'inherit', 'inherit'],
  });
  const exit = once(child, 'exit');
  const drained = once(process.stdin, 'end');
  process.stdin.resume();
  let relay;
  try {
    writeFileSync(file('pid'), String(child.pid) + '\n');
    relay = await startSessionRelay({
      listenPort: Number(read(join(root, node + '.addr')).split(':')[1]),
      guestPort: await guestPort(env, child),
    });
    const lost = await Promise.race([exit.then(() => true), drained.then(() => false)]);
    if (lost) {
      assert.equal((await exit)[1], 'SIGKILL');
      // Losing a process and a stopped resource both fall short of deletion.
      assert.equal((await pool.observe(request)).status, 'present');
      const url = origin + '/api/sandbox/' + encodeURIComponent(id);
      const headers = { authorization: 'Bearer local-emulator-key' };
      const stop = await fetch(url + '/stop', { method: 'POST', headers, redirect: 'error', signal: AbortSignal.timeout(5000) });
      assert.equal(stop.status, 200);
      assert.deepEqual(await pool.observe(request), { status: 'present', state: 'stopped', id });
      // Test fault injection. Only this emulator can answer these requests.
      const removal = await fetch(url, { method: 'DELETE', headers, redirect: 'error', signal: AbortSignal.timeout(5000) });
      assert.equal(removal.status, 204);
    } else {
      child.kill('SIGTERM');
      assert.equal((await exit)[0], 0);
    }
    assert.deepEqual(await pool.release(request), { id, status: 'absent' });
    assert.equal(await client.get(id), null);
    assert.ok(relay.stats.up > 0 && relay.stats.down > 0);
    const code = lost ? 42 : 0;
    writeFileSync(file('stopped'), JSON.stringify({ id, target, code, ...relay.stats }));
    return code;
  } finally {
    if (child.exitCode === null && !child.signalCode) child.kill('SIGKILL');
    await relay?.close();
  }
}

try {
  process.exitCode = await exercise();
} catch (error) {
  await pool.release(request).catch(() => {});
  console.error('Local Daytona actuator failed:', error.message);
  process.exitCode = 1;
} finally {
  process.stdin.destroy();
  pool.close();
}
