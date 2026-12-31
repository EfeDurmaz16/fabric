import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';
import { fabric, runRecoverable } from '../../sdk/typescript/dist/harness.js';
import { adaptive } from './adaptive.mjs';
import { fifo } from './fifo.mjs';
import { createHosts, localRun } from './hosts.mjs';
import { jobs } from './workload.mjs';

const { local, vercel, daytona } = await import(process.env.CAPSULE_PROVIDERS
  ? pathToFileURL(process.env.CAPSULE_PROVIDERS).href : '@capsule-sdk/ai/fleet');

const hash = bytes => createHash('sha256').update(bytes).digest('hex');
const output = row => console.log(JSON.stringify(row));
const now = () => performance.now();
const ms = start => Math.round((now() - start) * 100) / 100;
const capacities = { local: 2, vercel: 1, daytona: 1 };
const names = Object.keys(capacities);

// Scope: a logical lease on a preallocated host. Physical cost is outside
// both arms. Run only trusted checks since leases reuse a VM.
function pool(name, capabilities) {
  const provider = { local, vercel, daytona }[name];
  return provider({
    capacity: capacities[name], capabilities, costMicros: 0,
    create: async ({ sandboxId }) => ({ id: sandboxId, name, async destroy() {} }),
  });
}

async function measure(schedule, hosts, meta = {}) {
  const providers = names.map(name => pool(name, name === 'local' ? ['private'] : []));
  const active = { local: 0, vercel: 0, daytona: 0 };
  const peak = { ...active };
  const rows = [];
  const start = now();
  try {
    const proof = await schedule(jobs, providers, async (job, { name, id: sessionId }, signal) => {
      const id = job.id;
      if (!['batch', 'adaptive'].includes(meta.arm)) assert.equal(sessionId, id);
      assert.ok(!job.requires.length || name === 'local');
      assert.ok(++active[name] <= capacities[name]);
      peak[name] = Math.max(peak[name], active[name]);
      const row = { id, name, startMs: ms(start) };
      rows.push(row);
      try {
        const stdout = await hosts.run(name, job.source, signal);
        assert.equal(stdout.trim(), job.expected);
        row.finishMs = ms(start);
      } finally { active[name]--; }
    });
    assert.deepEqual(rows.map(r => r.id).sort(), jobs.map(j => j.id).sort());
    const times = rows.map(r => r.finishMs).sort((a,b) => a-b);
    output({ arm: schedule === fifo ? 'fifo' : schedule === adaptive ? 'fabric' : 'rust', ...meta, ...proof, settledMs: ms(start), elapsedMs: times.at(-1),
      p50Ms: times[14], p95Ms: times[28], peak, rows });
  } finally {
    await Promise.all(providers.map(p => p.close()));
  }
}

// A distinct replay-safe unit with three checks. The third includes a
// deterministic checksum so the host can be removed while it is busy.
async function loss(hosts, daemon) {
  const checks = jobs.slice(0, 3);
  assert.ok(checks.every(job => !job.requires.length));
  const prefix = checks.slice(0, 2).map(j => j.expected);
  const suffix = checks[2];
  const source = "let acc=0;for(let i=0;i<400000000;i++)acc=(Math.imul(acc,31)+i)|0;" +
    "if(acc!==-429407744)throw Error('checksum');\n" + suffix.source;
  let removed = false, started, confirmed, rejected = false, interrupted;
  const providers = [pool('vercel', ['primary']), pool('daytona', ['backup'])];
  const requirements = () => [removed ? 'backup' : 'primary'];
  const resolve = daemon ? daemon.resolver(providers, requirements)
    : fabric({ providers, maxConcurrency: 1, requirements });
  const receipts = [];
  const recovery = daemon ? Object.assign(request => resolve(request), {
    async release(id) {
      const grant = resolve.assignment(id);
      if (!grant) return resolve.fail(id);
      receipts.push(grant);
      if (receipts.length === 1) return resolve.fail(id);
      return resolve.release(id);
    },
  }) : resolve;
  try {
    const result = await runRecoverable({
      resolver: recovery, jobId: 'loss', replaySafe: true,
      async run({ session, attempt, save, confirmLoss, checkpoint, signal }) {
        const name = session.name;
        if (attempt === 1) {
          assert.equal(name, 'vercel');
          const completed = [];
          for (const job of checks.slice(0, 2)) {
            const value = (await hosts.run(name, job.source, signal)).trim();
            assert.equal(value, job.expected);
            completed.push(value);
          }
          const bytes = Buffer.from(JSON.stringify(completed));
          save(bytes, hash(bytes));
          const gate = Promise.withResolvers();
          interrupted = hosts.run(name, source, signal, gate.resolve).then(() => false, () => true);
          await Promise.race([gate.promise, interrupted.then(() => { throw Error('No start event'); })]);
          started = now();
          await hosts.lose(name);
          confirmed = now();
          removed = true;
          confirmLoss();
          assert.throws(() => save(bytes, hash(bytes)));
          rejected = true;
          return ['obsolete'];
        }
        assert.equal(name, 'daytona');
        const saved = JSON.parse(Buffer.from(checkpoint).toString());
        assert.deepEqual(saved, prefix);
        const restartMs = ms(confirmed);
        const value = (await hosts.run(name, source, signal)).trim();
        return { values: [...saved, value], restartMs, finishMs: ms(started) };
      },
    });
    assert.deepEqual(result.values, [...prefix, suffix.expected]);
    assert.ok(rejected && await interrupted);
    if (daemon) {
      assert.equal(receipts.length, 2);
      await daemon.verify(receipts[0], 'failed');
      await daemon.verify(receipts[1], 'succeeded');
    }
    if (hosts.records) {
      const exit = hosts.records.find(r => r.provider === 'vercel' && r.event === 'nonzero exit');
      assert.ok(exit && Number.isInteger(exit.exitCode) && exit.exitCode !== 0, 'Missing interrupted process exit');
    }
    output({ loss: 'vercel', replacement: 'daytona', retained: 2, restarted: 1,
      obsoleteWriteRejected: rejected, interruptionObserved: true,
      removalMs: confirmed - started, replacementCallbackMs: result.restartMs,
      throughVerificationMs: result.finishMs });
  } finally { await resolve.close(); }
}

function offline() {
  const controller = new AbortController();
  return {
    async run(name, source, signal, onStarted) {
      const task = localRun(source, name === 'vercel' ? controller.signal : signal);
      onStarted?.();
      return task;
    },
    async lose() { controller.abort(); },
    async close() {},
  };
}

const [mode, first = 'fifo', ...extra] = process.argv.slice(2);
assert.ok(['--offline', '--live'].includes(mode) && ['fifo', 'fabric', 'daemon', 'ablation'].includes(first) && !extra.length);
const lines = file => readFileSync(new URL(file, import.meta.url), 'utf8')
  .split('\n').filter(s => s.trim() && !s.trimStart().startsWith('//')).length;
output({ mode, first, workload: hash(JSON.stringify(jobs)), count: jobs.length,
  integrationLines: { fifo: lines('fifo.mjs'), fabric: lines('adaptive.mjs'), daemonIncludingVerification: lines('daemon.mjs') } });
const records = [];
let hosts, daemon, prepared;
try {
  if (first === 'ablation') {
    const { prepareResident } = await import('./resident.mjs');
    const start = now();
    prepared = await prepareResident();
    output({ compileMs: ms(start) });
  }
  if (first === 'daemon') {
    const { startDaemon } = await import('./daemon.mjs');
    const start = now();
    daemon = await startDaemon();
    output({ clusterReadyMs: ms(start) });
  }
  hosts = mode === '--live' ? await createHosts({ records }) : offline();
  const versions = {};
  for (const name of names) {
    versions[name] = (await hosts.run(name, 'console.log(process.version)')).trim();
    assert.match(versions[name], /^v[0-9]+\./);
  }
  output({ versions });
  if (prepared) {
    const { startDaemon } = await import('./daemon.mjs');
    const { orders } = await import('./orders.mjs');
    for (const [round, order] of orders.entries()) {
      for (const arm of order) {
        if (arm === 'fifo') {
          await measure(fifo, hosts, { round });
          continue;
        }
        const start = now();
        const fresh = await startDaemon({ resident: arm === 'rust' ? false : prepared });
        try {
          const schedule = ['rust', 'resident'].includes(arm) ? fresh.rust : fresh.batched(arm === 'adaptive');
          await measure(schedule, hosts, { round, arm, clusterReadyMs: ms(start) });
        } finally { await fresh.close(); }
      }
    }
    daemon = await startDaemon({ resident: prepared });
  }
  const order = prepared ? [] : daemon ? [fifo, daemon.rust, daemon.rust, fifo] :
    first === 'fifo' ? [fifo, adaptive] : [adaptive, fifo];
  for (const schedule of order) {
    await measure(schedule, hosts);
  }
  await loss(hosts, daemon);
} finally {
  try { await hosts?.close(); }
  finally {
    output({ records });
    try { await daemon?.close(); } finally { await prepared?.close(); }
  }
}
