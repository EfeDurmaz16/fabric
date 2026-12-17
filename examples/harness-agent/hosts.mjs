// Trusted, fixed validation programs only. Never pass arbitrary agent output.
// The host owns one pair of VMs across both scheduling arms, not one per task.
import { execFile } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';
import { promisify } from 'node:util';
import { Sandbox } from '@vercel/sandbox';

const exec = promisify(execFile);
const clock = () => performance.now();
const deadline = () => AbortSignal.timeout(12_000);
const status = error => error?.status ?? error?.statusCode ?? error?.response?.status;
function check(source) {
  if (typeof source !== 'string' || !source || source.includes('\0') || Buffer.byteLength(source) > 51200)
    throw new Error('Invalid validation program');
}

export async function localRun(source, signal) {
  check(source);
  signal?.throwIfAborted();
  const { stdout } = await exec(process.execPath, ['--input-type=module', '-e', source], {
    env: {}, cwd: '/tmp', timeout: 30_000, signal, killSignal: 'SIGKILL',
  });
  return stdout;
}

// Pass a records array to keep cleanup evidence even on failed creation.
export async function createHosts({ records = [] } = {}) {
  const { VERCEL_OIDC_TOKEN, DAYTONA_API_KEY, CAPSULE_DAYTONA, DAYTONA_SNAPSHOT = 'daytona-small' } = process.env;
  if (!VERCEL_OIDC_TOKEN || !DAYTONA_API_KEY || !CAPSULE_DAYTONA)
    throw new Error('Missing scoped Vercel OIDC, Daytona credentials or Capsule build');
  const { daytonaWorkerClient } = await import(pathToFileURL(CAPSULE_DAYTONA).href);
  const day = daytonaWorkerClient({ apiKey: DAYTONA_API_KEY, target: 'eu',
    ttlMinutes: 10, autoStopInterval: 9, networkBlockAll: true });
  const nonce = randomUUID();
  const name = 'fabric-' + nonce;
  const labels = { pilot: nonce };
  const start = clock();
  function record(provider, event, from, fields = {}) {
    const now = clock();
    records.push({ provider, event, atMs: now - start, elapsedMs: now - from, ...fields });
  }

  let vercel, worker, daytona;
  const removal = new Map();
  let closed = false;
  async function lookupVercel() {
    try {
      return await Sandbox.get({ name, resume: false, signal: deadline() });
    } catch (error) {
      if (status(error) !== 404) throw error;
      return null;
    }
  }

  async function remove(provider) {
    const before = clock();
    record(provider, 'removing', before);
    if (provider === 'vercel') {
      // Reconcile a possibly lost create response without starting a new session.
      const box = vercel ?? await lookupVercel();
      if (box) {
        if (box.name !== name || (!vercel && box.tags?.pilot !== nonce))
          throw new Error('Vercel ownership mismatch');
        await box.stop({ signal: deadline() }).catch(() => {});
        await box.delete({ signal: deadline(), deleteOrphanSnapshots: true }).catch(() => {});
      }
      for (let poll = 0; await lookupVercel(); poll++) {
        if (poll >= 10) throw new Error('Vercel sandbox still present');
        await delay(300);
      }
      record(provider, 'absent', before, { status: 404, proof: 'name' });
    } else {
      const matches = worker ? [worker] : await day.list(labels);
      for (const candidate of matches) {
        if (candidate.name !== name || candidate.labels.pilot !== nonce)
          throw new Error('Daytona ownership mismatch');
        await day.delete(candidate.id).catch(() => {});
        if (await day.get(candidate.id) !== null) throw new Error('Daytona sandbox still present');
      }
      record(provider, 'absent', before, matches.length ? { status: 404, proof: 'id' } : { proof: 'empty label lookup' });
    }
  }

  async function lose(provider) {
    if (provider !== 'vercel' && provider !== 'daytona') throw new Error('Unknown remote host');
    if (!removal.has(provider)) {
      const pending = remove(provider).catch(() => {
        removal.delete(provider);
        throw new Error(provider + ' cleanup unconfirmed');
      });
      removal.set(provider, pending);
    }
    await removal.get(provider);
  }

  const cutoff = setTimeout(() => { void close().catch(() => {}); }, 500_000);
  async function close() {
    closed = true;
    clearTimeout(cutoff);
    const results = await Promise.allSettled(['vercel', 'daytona'].map(lose));
    for (const result of results) if (result.status === 'rejected') throw result.reason;
  }

  async function provision(provider) {
    const before = clock();
    if (provider === 'vercel') {
      vercel = await Sandbox.create({ name, tags: labels, runtime: 'node24', region: 'iad1',
        persistent: false, timeout: 600_000, signal: AbortSignal.timeout(65_000), networkPolicy: 'deny-all' });
      const session = vercel.currentSession();
      if (vercel.name !== name || session.status !== 'running' || !(session.timeout > 0 && session.timeout <= 600_000))
        throw new Error('Invalid Vercel session');
      record(provider, 'created', before, { region: session.region, timeoutMs: session.timeout });
    } else {
      worker = await day.create({ name, snapshot: DAYTONA_SNAPSHOT, target: 'eu', labels: { ...labels } });
      if (worker.name !== name || worker.labels.pilot !== nonce || worker.autoDeleteInterval !== 0 ||
          !(Date.parse(worker.autoDestroyAt) <= Date.now() + 600_000))
        throw new Error('Invalid Daytona session');
      daytona = await day.sandbox(worker.id, DAYTONA_SNAPSHOT);
      record(provider, 'created', before, { region: 'eu', timeoutMs: 600_000 });
    }
  }

  async function run(provider, source, signal, onStarted) {
    check(source);
    signal?.throwIfAborted();
    if (closed || removal.has(provider) || clock() - start >= 500_000) throw new Error('Host unavailable');
    if (provider === 'local') return localRun(source, signal);
    if (provider !== 'vercel' && provider !== 'daytona') throw new Error('Unknown remote host');
    const before = clock();
    try {
      let stdout;
      if (provider === 'vercel') {
        // A session cannot silently auto-resume into a replacement VM.
        const result = await vercel.currentSession().runCommand({
          cmd: 'node', args: ['--input-type=module', '-e', source], signal, timeoutMs: 30_000,
          onStart: onStarted && (() => { record(provider, 'started', before); onStarted(); }),
        });
        if (result.exitCode !== 0) {
          record(provider, 'nonzero exit', before, { exitCode: result.exitCode });
          throw new Error();
        }
        stdout = await result.stdout({ signal });
      } else {
        // Daytona executes a shell command. Interpolate base64 only.
        const data = Buffer.from(source).toString('base64');
        const result = await daytona.process.executeCommand(
          'node --input-type=module -e "$(echo ' + data + ' | base64 -d)"', undefined, {}, 30);
        if (result.exitCode !== 0) {
          record(provider, 'nonzero exit', before, { exitCode: result.exitCode });
          throw new Error();
        }
        stdout = result.result;
      }
      signal?.throwIfAborted();
      if (removal.has(provider)) {
        record(provider, 'late return', before);
        throw new Error('Obsolete command');
      }
      if (typeof stdout !== 'string') throw new Error();
      record(provider, 'completed', before);
      return stdout;
    } catch (error) {
      record(provider, 'interrupted', before, { status: status(error) });
      signal?.throwIfAborted();
      throw new Error(provider + ' validation interrupted');
    }
  }

  const providers = ['vercel', 'daytona'];
  const creations = await Promise.allSettled(providers.map(provision));
  for (const [index, result] of creations.entries()) {
    if (result.status === 'rejected') {
      record(providers[index], 'creation failed', start, { status: status(result.reason) });
      await close();
      throw new Error(providers[index] + ' creation failed');
    }
  }
  return { run, close, lose, records };
}
