import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { openPoolDispatcher } from './run_pool_docker.mjs';

const snapshot = pool => ({
  pool, revision: 1, maximum: 1, min_warm: 0, budget_units: 1, worker_cost_units: 1,
  idle_grace_seconds: 0, labels: { network: 'none' }, queued: { private: { network: 'private' } },
  workers: {}, verified_absent: [],
});
const job = { public: { network: 'none' } };
const dormant = { private: { network: 'private' } };

test('a lost observation retains the same request and release needs a terminal cordon', async () => {
  const directory = mkdtempSync(join(tmpdir(), 'fabric-pool-controller-'));
  const settings = { pool: 'fixture', engine: 'local', image: 'test-image', ttlMs: 5 * 60_000 };
  const creates = [];
  let released = 0;
  let reachable = false;
  const provider = {
    async provision(request) {
      creates.push(request);
      if (creates.length === 1) throw new Error('Lost observation');
      return { status: 'observed', id: 'a'.repeat(64), expiresAtMs: request.requestedAtMs + request.ttlMs };
    },
    async release() {
      released++;
      return { status: released === 1 ? 'unknown' : 'absent' };
    },
  };
  const start = (options = settings) => openPoolDispatcher(directory, options, provider, () => reachable);
  let proc = start();
  const demand = snapshot(settings.pool);
  try {
    assert.throws(start, /locked/);
    assert.deepEqual((await proc.step(demand)).outcomes, []);
    await assert.rejects(proc.step({ ...demand, revision: Number.MAX_SAFE_INTEGER + 1 }), /safe integer/);
    const first = await proc.step({ ...demand, revision: 2, queued: job });
    assert.equal(first.outcomes[0].kind, 'unresolved');
    const { key } = first.outcomes[0];
    proc.close();
    proc = undefined;
    assert.throws(() => start({ ...settings, image: 'changed' }), /settings changed/);
    proc = start();
    await assert.rejects(proc.step({ ...demand, revision: 3, verified_absent: [key] }), /provider confirmation/);
    const next = { ...demand, revision: 3, queued: job };
    assert.match((await proc.step(next)).outcomes[0].message, /readiness probe failed/);
    reachable = true;
    const { outcomes: [ready] } = await proc.step(next);
    assert.deepEqual(creates[1], creates[0]);
    assert.deepEqual(creates[2], creates[0]);
    assert.equal(ready.key, key);
    assert.equal(ready.kind, 'ready_for_enrollment');
    const draining = (revision, state, active_claims) => proc.step({
      ...demand, revision, queued: dormant, workers: { [key]: { state, idle_seconds: 30, active_claims } },
    });
    assert.equal((await draining(4, 'idle', 0)).outcomes[0].kind, 'awaiting_cordon');
    assert.deepEqual((await draining(5, 'busy', 1)).outcomes, []);
    assert.equal((await draining(6, 'draining', 1)).outcomes[0].kind, 'awaiting_cordon');
    assert.equal(released, 0);
    assert.equal((await draining(7, 'draining', 0)).outcomes[0].kind, 'unresolved');
    await assert.rejects(proc.step({ ...demand, revision: 8, verified_absent: [key] }), /provider confirmation/);
    assert.equal((await draining(7, 'draining', 0)).outcomes[0].kind, 'verified_absent');
    assert.equal((await draining(7, 'draining', 0)).outcomes[0].kind, 'verified_absent');
    assert.equal(released, 2);
    assert.deepEqual((await proc.step({ ...demand, revision: 8, verified_absent: [key] })).outcomes, []);
  } finally {
    proc?.close();
    rmSync(directory, { recursive: true, force: true });
  }
});

const image = process.env.CAPSULE_DOCKER_IMAGE;
const sdk = process.env.CAPSULE_DOCKER_ENTRY;
test('the process restarts around one Docker worker, then scales to verified zero', { skip: !image || !sdk }, () => {
  const dir = mkdtempSync(join(tmpdir(), 'fabric-pool-live-'));
  const configPath = join(dir, 'config.json');
  const snapshotPath = join(dir, 'snapshot.json');
  const stateDirectory = join(dir, 'state');
  const sdkPath = join(dir, 'sdk.mjs');
  const native = pathToFileURL(resolve(sdk)).href;
  const pool = 'fabric-pool-' + randomUUID();
  const config = { pool, image, pollMs: 100, ttlMs: 120_000, stateDirectory, snapshot: snapshotPath, sdk: sdkPath };
  const script = fileURLToPath(new URL('run_pool_docker.mjs', import.meta.url));
  const step = () => spawnSync(process.execPath, [script, configPath, '--once'], {
    encoding: 'utf8', timeout: 45_000,
  });
  const receive = () => {
    const result = step();
    assert.equal(result.status, 0, result.stderr);
    return JSON.parse(result.stdout).outcomes;
  };
  const put = value => writeFileSync(snapshotPath, JSON.stringify(value));
  const docker = (...args) => execFileSync('docker', args, { encoding: 'utf8', timeout: 10_000 }).trim();
  const owned = () => docker('ps', '-aq', '--no-trunc', '--filter', 'label=capsule_job=' + pool);
  const demand = snapshot(pool);
  mkdirSync(stateDirectory);
  writeFileSync(configPath, JSON.stringify(config));
  writeFileSync(sdkPath, `export { dockerWorkerPool } from ${JSON.stringify(native)};`);
  let id;
  try {
    put(demand);
    assert.deepEqual(receive(), []);
    assert.equal(owned(), '');
    put({ ...demand, revision: 2, queued: job });
    writeFileSync(sdkPath, `import { dockerWorkerPool as real } from ${JSON.stringify(native)};
      export const dockerWorkerPool = (...args) => {
        const pool = real(...args);
        return { ...pool, async provision(request) {
          await pool.provision(request);
          process.exit(75);
        } };
      };`);
    const lost = step();
    assert.equal(lost.status, 75, lost.stderr || lost.stdout);
    id = owned();
    assert.match(id, /^[a-f0-9]{64}$/);
    writeFileSync(sdkPath, `export { dockerWorkerPool } from ${JSON.stringify(native)};`);
    const [ready] = receive();
    assert.equal(ready.id, id);
    assert.equal(ready.kind, 'ready_for_enrollment');
    assert.equal(owned(), id);
    assert.equal(docker('inspect', '--format', '{{.HostConfig.NetworkMode}}', id), 'none');
    assert.equal(docker('exec', id, 'sh', '-c', 'echo $((17 + 25))'), '42');
    const worker = (revision, state, active_claims) => put({
      ...demand, revision, workers: { [ready.key]: { state, idle_seconds: 30, active_claims } },
    });
    worker(3, 'idle', 0);
    assert.equal(receive()[0].kind, 'awaiting_cordon');
    worker(4, 'busy', 1);
    assert.deepEqual(receive(), []);
    assert.equal(owned(), id);
    worker(5, 'draining', 0);
    assert.equal(receive()[0].kind, 'verified_absent');
    assert.equal(owned(), '');
    put({ ...demand, revision: 6, verified_absent: [ready.key] });
    assert.deepEqual(receive(), []);
  } finally {
    const leftover = owned();
    if (leftover) {
      // The unique owner namespace belongs to this test.
      docker('rm', '-f', ...leftover.split('\n'));
    }
    rmSync(dir, { recursive: true, force: true });
  }
});
