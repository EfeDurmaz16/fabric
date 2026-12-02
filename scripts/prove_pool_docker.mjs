// Opt-in, single-host proof. Pass a built Capsule Docker entry and local image ID.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdtempSync, readFileSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';

const [entry, image, mode, directory] = process.argv.slice(2);
assert.ok(entry && /^[a-z0-9][\w./:-]*@sha256:[a-f0-9]{64}$/.test(image), 'pass the SDK entry and an immutable local image ID');
const script = fileURLToPath(import.meta.url);
const call = (command, args) => execFileSync(command, args, {encoding: 'utf8', timeout: 60000}).trim();
const docker = (...args) => call('docker', args);

if (mode) {
  const request = JSON.parse(readFileSync(join(directory, 'request.json')));
  const {dockerWorkerPool} = await import(pathToFileURL(resolve(entry)));
  const pool = dockerWorkerPool({
    sandboxStatePath: join(directory, 'capsule.sqlite'), engineId: request.engine,
    policy: {network: {mode: 'none'}}
  }, {pull: 'never'});
  const result = mode === 'release'
    ? await pool.release(request.spec.sandbox.idempotencyKey)
    : await pool.provision(request.spec);
  // Exit without delivering the first accepted create reply to the controller.
  if (mode !== 'lose-reply') console.log(JSON.stringify(result));
} else {
  assert.ok(JSON.parse(docker('image', 'inspect', '--format', '{{json .RepoDigests}}', image)).includes(image));
  const dir = mkdtempSync(join(tmpdir(), 'fabric-pool-'));
  const name = 'fabric-pool-' + randomUUID();
  console.error('Fixture evidence directory:', dir);
  const state = {pool: name, revision: 0, maximum: 1, min_warm: 0,
    budget_units: 1, worker_cost_units: 1, idle_grace_seconds: 0,
    labels: {network: 'none'}, workers: {}, verified_absent: [], queued: {job: {network: 'none'}}};
  const reconcile = () => {
    state.revision++;
    const snapshot = join(dir, 'snapshot.json');
    writeFileSync(snapshot, JSON.stringify(state));
    const controller = fileURLToPath(new URL('reconcile_pool.py', import.meta.url));
    return JSON.parse(call('python3', [controller, join(dir, 'fabric.sqlite'), snapshot]));
  };
  const dispatch = action => call(process.execPath, [script, entry, image, action, dir]);
  const [intent] = reconcile();
  assert.equal(intent.action, 'sandbox.create');
  const spec = {sandbox: {idempotencyKey: intent.key, name, image}, requestedAtMs: Date.now(), ttlMs: 120000};
  writeFileSync(join(dir, 'request.json'), JSON.stringify({engine: docker('info', '--format', '{{.ID}}'), spec}), {flag: 'wx'});
  let released = false;
  try {
    assert.equal(dispatch('lose-reply'), '');
    const original = docker('inspect', '--format', '{{.Id}}', name);
    assert.deepEqual(reconcile(), [intent]);
    const observed = JSON.parse(dispatch('recover'));
    assert.equal(observed.status, 'observed');
    assert.equal(observed.id, original);
    assert.equal(docker('inspect', '--format', '{{.HostConfig.NetworkMode}}', original), 'none');
    const challenge = randomUUID();
    assert.equal(docker('exec', original, 'printf', '%s', challenge), challenge);
    state.workers[intent.key] = {state: 'idle', idle_seconds: 0};
    assert.deepEqual(reconcile(), []);
    // Execute one fixture job against the independently probed slot.
    assert.equal(docker('exec', original, 'sh', '-c', 'echo $((17 + 25))'), '42');
    state.queued = {};
    const [drain] = reconcile();
    assert.deepEqual([drain.action, drain.worker], ['drain', intent.key]);
    assert.equal(JSON.parse(dispatch('release')).status, 'absent');
    released = true;
    assert.equal(docker('ps', '-aq', '--no-trunc', '--filter', 'id=' + original), '');
    state.verified_absent = [intent.key];
    state.workers = {};
    assert.deepEqual(reconcile(), []);
    console.log(JSON.stringify({container: original, replayed: true, probe: 'passed', job: '42', final: 'absent'}));
  } finally {
    if (!released) {
      try { dispatch('release'); } catch (error) { console.error('Cleanup requires inspection:', dir, error.message); }
    }
  }
}
