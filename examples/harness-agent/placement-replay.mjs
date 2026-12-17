// A sensitivity analysis. No VMs, generation, or measured CPU work here.
// Hold each host's service time constant across all jobs and both policies.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { mock } from 'node:test';
import { setImmediate as flush } from 'node:timers/promises';
import { fifo } from './fifo.mjs';
import { adaptive } from './adaptive.mjs';
import { jobs } from './workload.mjs';

const [meta, , first, second] = readFileSync(new URL('./placement-live.jsonl', import.meta.url), 'utf8')
  .trim().split('\n').map(line => JSON.parse(line));
assert.equal(meta.workload, createHash('sha256').update(JSON.stringify(jobs)).digest('hex'));
const capacity = { local: 2, vercel: 1, daytona: 1 };
const names = Object.keys(capacity);

function serviceTimes(rows) {
  return Object.fromEntries(names.map(name => {
    const sorted = rows.filter(row => row.name === name)
      .map(r => r.finishMs - r.startMs).sort((a,b) => a-b);
    assert.ok(sorted.length);
    const i = Math.floor(sorted.length / 2);
    return [name, Math.round((sorted[i] + sorted[Math.floor((sorted.length-1)/2)]) / 2)];
  }));
}

async function replay(schedule, durations) {
  let time = 0, privateMs = 0;
  const seen = new Set();
  const providers = names.map(name => ({
    name, capacity: capacity[name], costMicros: 0,
    capabilities: name === 'local' ? ['private'] : [],
    async getSandboxSession({ sandboxId }) { return { name, id: sandboxId }; },
    async release() {}, async close() {},
  }));
  mock.timers.enable({ apis: ['setTimeout'] });
  mock.method(performance, 'now', () => time);
  try {
    let done = false;
    const result = schedule(jobs, providers, async (job, { name }) => {
      assert.ok(!job.requires.length || name === 'local');
      await new Promise(resolve => setTimeout(resolve, durations[name]));
      seen.add(job.id);
      if (job.requires.length) privateMs = time;
    }).finally(() => { done = true; });
    void result.catch(() => {});
    await flush();
    while (!done && time < 60000) {
      time++;
      mock.timers.tick(1);
      await flush();
    }
    assert.ok(done);
    await result;
    assert.equal(seen.size, jobs.length);
    return { totalMs: time, privateMs };
  } finally { mock.reset(); }
}

for (const profile of [first, second, {arm:'pooled', rows:[...first.rows, ...second.rows]}]) {
  const durations = serviceTimes(profile.rows);
  console.log(JSON.stringify({ profile: profile.arm, durations,
    fifo: await replay(fifo, durations), fabric: await replay(adaptive, durations) }));
}
