import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const worker = fileURLToPath(new URL('./capsule_vercel_worker.mjs', import.meta.url));
const node = 'fab1' + 'a'.repeat(52);
const authority = 'fab1' + 'b'.repeat(52);
const job = '0'.repeat(26);
const operation = 'fixture.strict';
const account = 'team_fixture';
const project = 'prj_fixture';
const providerName = 'capsule-worker-' + '1'.repeat(40);
const ttl = 120_000;
const sha = value => createHash('sha256').update(value).digest('hex');

async function runFake(t, variant) {
  const root = mkdtempSync(join(tmpdir(), 'fabric-strict-cadence-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const file = (name, contents) => {
    const path = join(root, name);
    writeFileSync(path, contents, { mode: 0o600 });
    return path;
  };
  const reserved = net.createServer();
  reserved.listen(0, '127.0.0.1');
  await once(reserved, 'listening');
  const { port } = reserved.address();
  await new Promise(resolve => reserved.close(resolve));

  const expired = variant.startsWith('expired-');
  const requestedAt = Date.now() - 100 - (expired ? ttl : 0);
  const expiresAtMs = requestedAt + ttl;
  const binary = file('fabric-fixture', 'fixture');
  const key = file('fixture.key', 'fixture');
  const provider = file('provider.mjs', `
    import { setTimeout as sleep } from 'node:timers/promises';
    const providerName = ${JSON.stringify(providerName)};
    const expiresAtMs = ${expiresAtMs};
    const variant = ${JSON.stringify(variant)};
    let reads = 0;
    let released = false;
    const log = (phase, extra = {}) => console.log(JSON.stringify({ fixture: phase, ...extra }));
    const slow = variant.startsWith('slow-');
    const repeatedTimeout = variant === 'two-deadlines';
    if (slow || repeatedTimeout) {
      globalThis.fetch = async (_input, { signal } = {}) => {
        log('scoped_fetch', { read: reads, bounded: Boolean(signal) });
        await sleep(repeatedTimeout && reads <= 2 ? 2500 : 350, undefined, { signal });
        return new Response();
      };
    }
    export function vercelWorkerPool({ fetch }) {
      return {
        async reconcile() { log('reconcile'); return { status: 'observed', id: providerName, expiresAtMs }; },
        async observe() {
          log('capsule_observe', { read: ++reads });
          if (variant.endsWith('unowned')) throw new Error('No durable Vercel worker ownership claim.');
          if (slow || repeatedTimeout) await fetch('https://fixture.invalid/stop');
          return { status: 'pending', id: providerName, expiresAtMs };
        },
        async release() {
          log('capsule_release', { reads });
          released = true;
          return { status: 'absent' };
        },
      };
    }
    export class Sandbox {
      static async get({ name, teamId, projectId, resume, signal }) {
        if (name !== providerName || teamId !== ${JSON.stringify(account)}
          || projectId !== ${JSON.stringify(project)} || resume !== false) throw new Error('bad provider scope');
        signal?.throwIfAborted();
        if (released) {
          const shouldExist = variant.endsWith('no-404');
          log('independent_check', { status: shouldExist ? 200 : 404 });
          if (!shouldExist) throw Object.assign(new Error('gone'), { response: { status: 404 } });
        }
        if (!released && reads && (slow || repeatedTimeout)) await sleep(350, undefined, { signal });
        const stopAt = slow || repeatedTimeout ? 1 : 4;
        const status = reads >= stopAt ? 'stopped' : reads ? 'stopping' : 'running';
        return {
          name, status, persistent: false,
          currentSession: () => ({ sessionId: variant === 'wrong-session' && reads >= 4 ? 'other' : 'expected' }),
          async readFileToBuffer() { return null; },
          async updateNetworkPolicy() {},
          async writeFiles() {},
          async runCommand({ cmd, args }) {
            if (cmd === 'node') return {
              async *logs({ signal }) {
                yield { stream: 'stdout', data: 'R\\n' };
                await sleep(5, undefined, { signal });
                yield { stream: 'stdout', data: 'E\\n' };
              },
              async kill() {},
              async closeStdin() {},
              async writeStdin() {},
            };
            const output = args.includes('fabric-worker-verify') ? ${JSON.stringify(sha('fixture'))}
              : args.includes('--json') ? ${JSON.stringify(JSON.stringify({ node: { node } }))}
              : ['CapInh','CapPrm','CapEff','CapBnd','CapAmb','NoNewPrivs'].map(
                key => key + ':' + (key === 'NoNewPrivs' ? ' 1' : ' 0') + '\\n').join('');
            return { exitCode: 0, async stdout() { return output; } };
          },
        };
      }
    }
  `);
  const config = file('config.json', JSON.stringify({
    authority, account, project, stateDirectory: root, capsuleBridgeEntry: provider,
    sandboxSdkEntry: provider, linuxBinary: binary, sha256: sha('fixture'),
    workers: { [node]: { keyFile: key, localPort: port } },
  }));
  const claims = Buffer.from(JSON.stringify({ owner_id: account, project_id: project,
    environment: 'development', exp: Math.floor(Date.now() / 1000) + 3600 })).toString('base64url');
  const child = spawn(process.execPath, [worker, config, node, job, operation, String(requestedAt), String(ttl)], {
    env: { ...process.env, VERCEL_OIDC_TOKEN: 'fixture.' + claims + '.fixture',
      FABRIC_CAPSULE_VERIFIED_STOP: '1', FABRIC_CAPSULE_STOP_CADENCE: '1',
      FABRIC_CAPSULE_DRAIN: expired ? '1' : '0',
      FABRIC_CAPSULE_REQUIRE_STOP_PROOF: expired && !variant.includes('legacy') ? '1' : '0' },
    stdio: ['pipe', 'pipe', 'pipe'],
  });
  t.after(() => child.kill());
  const logs = [];
  let stderr = '';
  let socket;
  child.stderr.on('data', data => { stderr += data; });
  const stdout = createInterface({ input: child.stdout });
  stdout.on('line', line => {
    const current = JSON.parse(line);
    logs.push(current);
    if (current.event === 'ready') socket = net.connect(port, '127.0.0.1');
    if (variant === 'wrong-session' && current.event === 'stop_cadence_read' && current.ordinal === 4) child.stdin.end();
  });
  t.after(() => socket?.destroy());
  const [status] = await once(child, 'close');
  const filePath = join(root, sha(operation) + '.json');
  const receipt = existsSync(filePath) ? JSON.parse(readFileSync(filePath, 'utf8')) : null;
  return { logs, status, stderr, receipt };
}

test('expired grant drain needs exact ownership and independent absence, with no reconcile', async t => {
  for (const [variant, expected] of [
    ['expired-owned', 42], ['expired-unowned', 1], ['expired-no-404', 1], ['expired-legacy-unowned', 0],
  ]) {
    const { status, logs, receipt, stderr } = await runFake(t, variant);
    assert.equal(status, expected, stderr);
    assert.equal(logs.some(value => value.fixture === 'reconcile'), false);
    assert.equal(receipt?.verifiedProviderStop === true, expected === 42);
    if (expected === 42) assert.equal(receipt.providerHttpStatus, 404);
    if (expected === 0) assert.equal(receipt.reason, 'no_prior_lease');
  }
});

test('established relay loss starts a bounded watch until Capsule and independent 404 confirm stop', { timeout: 4000 }, async t => {
  const { status, logs, stderr, receipt } = await runFake(t, 'verified');
  assert.equal(status, 42, stderr);
  assert.equal(receipt.verifiedProviderStop, true);
  assert.equal(receipt.providerHttpStatus, 404);
  assert.equal(logs.find(value => value.event === 'stop_cadence_begin').reason, 'relay');
  const cadence = logs.filter(value => value.event === 'stop_cadence_read');
  assert.deepEqual(cadence.map(value => value.providerStatus), ['stopping', 'stopping', 'stopping', 'stopped']);
  assert.deepEqual(cadence.map(value => value.ordinal), [1, 2, 3, 4]);
  const released = logs.findIndex(value => value.fixture === 'capsule_release');
  const independentlyMissing = logs.findIndex(value => value.fixture === 'independent_check' && value.status === 404);
  const receiptReady = logs.findIndex(value => value.event === 'verified_stop_receipt_ready');
  assert.equal(logs[released].reads, 4);
  assert.ok(released < independentlyMissing && independentlyMissing < receiptReady);
});

test('terminal metadata without independent 404 cannot emit an exit 42 receipt', { timeout: 4000 }, async t => {
  const { status, logs, stderr, receipt } = await runFake(t, 'no-404');
  assert.equal(status, 1);
  assert.match(stderr, /did not independently confirm worker deletion/);
  assert.equal(receipt.event, 'ready');
  assert.equal(logs.some(value => value.event === 'verified_stop_receipt_ready'), false);
});

test('a terminal response for a different session cannot certify the worker stop', { timeout: 4000 }, async t => {
  const { status, logs, stderr, receipt } = await runFake(t, 'wrong-session');
  assert.equal(status, 0, stderr);
  assert.equal(receipt.verifiedProviderStop, undefined);
  assert.equal(logs.some(value => value.event === 'verified_stop_receipt_ready'), false);
  assert.equal(logs.find(value => value.event === 'stop_cadence_read' && value.ordinal === 4).providerStatus, undefined);
});

test('one logical observation admits two 350 ms GETs but still requires independent 404', { timeout: 5000 }, async t => {
  for (const [variant, expected] of [['slow-verified', 42], ['slow-no-404', 1]]) {
    const { status, logs, stderr } = await runFake(t, variant);
    assert.equal(status, expected, stderr);
    const observations = logs.filter(value => value.event === 'stop_cadence_read');
    assert.equal(observations.length, 1);
    assert.equal(observations[0].providerStatus, 'stopped');
    assert.ok(observations[0].elapsedMs > 600);
    assert.equal(logs.some(value => value.event === 'verified_stop_receipt_ready'), expected === 42);
  }
});

test('two slow observation deadlines abort both requests then immediately try ordinary verification',
  { timeout: 6500 }, async t => {
    const { status, logs, stderr } = await runFake(t, 'two-deadlines');
    assert.equal(status, 42, stderr);
    const observations = logs.filter(value => value.event === 'stop_cadence_read');
    assert.deepEqual(observations.map(value => value.outcome), ['deadline', 'deadline']);
    assert.deepEqual(logs.filter(value => value.fixture === 'scoped_fetch').map(value => value.bounded),
      [true, true, false]);
    const fallback = logs.findIndex(value => value.reason === 'consecutive_read_deadlines');
    assert.equal(logs[fallback + 1].fixture, 'capsule_observe');
    assert.equal(logs[fallback + 1].read, 3);
    assert.equal(logs.find(value => value.fixture === 'independent_check').status, 404);
  });
