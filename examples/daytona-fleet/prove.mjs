// One local provider for the entire experiment, including retries and cleanup.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { realpathSync } from 'node:fs';
import { resolve } from 'node:path';
import { pathToFileURL } from 'node:url';
import { startEmulator } from './emulator.mjs';

const fabric = resolve(import.meta.dirname, '../..');
const capsule = realpathSync(process.argv[2] ?? resolve(fabric, '../capsule'));
for (const [name, member] of [['daytona', 'localDaytonaWorkerClient'], ['bridge-worker', 'daytonaWorkerPool']]) {
  const entry = pathToFileURL(resolve(capsule, 'packages', name, 'dist/index.js'));
  assert.equal(typeof (await import(entry))[member], 'function', 'Build both Capsule packages first');
}
const provider = await startEmulator();
try {
  const child = spawn('cargo', ['test', '--locked', '-p', 'fabric', '--test', 'e2e',
    'daytona_local_recovery', '--', '--ignored', '--nocapture'], {
    cwd: fabric,
    env: { ...process.env, CARGO_PROFILE_DEV_DEBUG: '0', CARGO_INCREMENTAL: '0',
      FABRIC_TEST_NODE: process.execPath, FABRIC_TEST_CAPSULE: capsule,
      FABRIC_TEST_DAYTONA_ORIGIN: provider.origin },
    stdio: ['ignore', 'pipe', 'inherit'],
  });
  let stdout = '';
  child.stdout.setEncoding('utf8').on('data', chunk => { stdout += chunk; });
  const [code] = await once(child, 'close');
  if (code !== 0) console.error(stdout);
  assert.equal(code, 0, 'Fabric recovery experiment failed');
  const reports = prefix => stdout.split('\n').filter(line => line.startsWith(prefix))
    .map(line => JSON.parse(line.slice(prefix.length)));
  const leases = reports('DAYTONA_LEASE ');
  const [result] = reports('DUAL_LOSS ');
  assert.equal(result?.verified_outputs, 100);
  assert.equal(leases.length, 4);
  assert.equal(new Set(leases.map(row => row.id)).size, 4);
  assert.equal(provider.events.filter(e => e.status === 201).length, 4);
  const listings = provider.events.filter(e => e.method === 'GET' && e.path === '/api/sandbox');
  assert.equal(listings.length, 1, 'one lost create reply must trigger reconciliation');
  assert.equal(listings[0].status, 200);
  for (const { id, target, code, up, down } of leases) {
    assert.ok(up > 0 && down > 0);
    const log = provider.events.filter(e => e.id === id);
    assert.equal(log[0].target, target);
    assert.equal(log[0].status, 201);
    assert.equal(log.filter(e => e.method === 'DELETE' && e.status === 204).length, 1);
    if (code === 42) assert.ok(log.some(e => e.method === 'GET' && e.state === 'stopped'));
    assert.ok(log.slice(-2).every(e => e.method === 'GET' && e.status === 404));
  }
  assert.equal(provider.count(), 0);
  console.log(JSON.stringify({ ...result, mode: 'local-daytona-emulator', leases,
    simulated: [...result.simulated, 'session text transport', 'regional placement', 'one lost create reply'],
    reconciled_creates: listings.length,
    residual_sandboxes: provider.count(), events: provider.events }, null, 2));
} finally {
  await provider.close();
}
