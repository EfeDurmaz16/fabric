// Verify one complete, counterbalanced comparison before printing a summary.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { jobs } from './workload.mjs';

const lines = readFileSync(process.argv[2], 'utf8').trim().split('\n').map(line => JSON.parse(line));
assert.equal(lines.length, 9);
const [meta, setup, versions, ...rest] = lines;
assert.equal(meta.first, 'daemon');
assert.ok(['--offline', '--live'].includes(meta.mode));
assert.equal(meta.count, jobs.length);
assert.equal(meta.workload, createHash('sha256').update(JSON.stringify(jobs)).digest('hex'));
const [{ records }, loss] = [rest.pop(), rest.pop()];
assert.deepEqual(rest.map(x => x.arm), ['fifo', 'rust', 'rust', 'fifo']);
assert.ok(loss.obsoleteWriteRejected && loss.interruptionObserved);
assert.equal(loss.retained, 2);
assert.equal(loss.restarted, 1);
if (meta.mode === '--live') {
  for (const provider of ['vercel', 'daytona']) {
    const log = records.filter(r => r.provider === provider);
    assert.equal(log.filter(r => r.event === 'created').length, 1);
    assert.ok(log[0].timeoutMs > 0 && log[0].timeoutMs <= 600000);
    assert.equal(log.at(-1).event, 'absent');
    assert.equal(log.at(-1).status, 404);
    assert.ok(log.at(-1).atMs < 600000);
  }
  assert.ok(records.some(r => r.provider === 'vercel' && r.event === 'nonzero exit' && r.exitCode > 0));
}

const slots = { local: 2, vercel: 1, daytona: 1 };
const summaries = rest.map(({ arm, verifiedGrants, elapsedMs, rows, settledMs, p50Ms, p95Ms }) => {
  if (arm === 'rust') assert.equal(verifiedGrants, jobs.length);
  const privateTimes = [];
  let occupied = 0;
  const counts = { local: 0, vercel: 0, daytona: 0 };
  assert.equal(rows.length, jobs.length);
  for (const job of jobs) {
    const row = rows.find(r => r.id === job.id);
    assert.ok(row && Object.hasOwn(slots, row.name));
    assert.ok(row.startMs >= 0 && row.finishMs >= row.startMs);
    counts[row.name]++;
    occupied += row.finishMs - row.startMs;
    if (job.requires.includes('private')) {
      assert.equal(row.name, 'local');
      privateTimes.push(row.finishMs);
    }
    const inFlight = rows.filter(r => r.name === row.name && r.startMs <= row.startMs && r.finishMs > row.startMs);
    assert.ok(inFlight.length <= slots[row.name]);
  }
  const times = rows.map(row => row.finishMs).sort((a,b) => a-b);
  assert.equal(p50Ms, times[14]);
  assert.equal(p95Ms, times[28]);
  assert.equal(elapsedMs, times.at(-1));
  assert.ok(settledMs >= elapsedMs);
  return { arm, elapsedMs, p50Ms, p95Ms, settledMs, privateMs: Math.max(...privateTimes),
    firstMs: Math.min(...rows.map(r => r.startMs)), ...counts,
    slotOccupancyPct: Math.round(occupied / (4 * elapsedMs) * 1000) / 10 };
});
console.log(meta.mode, setup, versions);
console.table(summaries);
for (const arm of ['fifo','rust']) {
  const pair = summaries.filter(s => s.arm === arm);
  const mean = key => Number(((pair[0][key] + pair[1][key])/2).toFixed(2));
  console.log(arm, { elapsedMs: mean('elapsedMs'), privateMs: mean('privateMs'),
    firstMs: mean('firstMs'), settledMs: mean('settledMs'), slotOccupancyPct: mean('slotOccupancyPct') });
}
console.log(loss);

// On a single-slot critical path these intervals partition wall time.
// Skip this explanation for runs whose last result came from another host.
if (rest.every(arm => arm.rows.some(row => row.name === 'vercel' && row.finishMs === arm.elapsedMs))) {
  const paths = rest.map(arm => {
    const rows = arm.rows.filter(row => row.name === 'vercel');
    const commands = rows.reduce((sum, row) => sum + row.finishMs - row.startMs, 0);
    const first = rows[0].startMs;
    return { arm: arm.arm, first, commands, gaps: arm.elapsedMs - commands - first };
  });
  const mean = (arm, metric) => paths.filter(p => p.arm === arm).reduce((sum, p) => sum + p[metric], 0) / 2;
  console.table(['first','commands','gaps'].map(metric => {
    const fifo = mean('fifo', metric), rust = mean('rust', metric);
    return { metric, fifo: fifo.toFixed(2), rust: rust.toFixed(2), addedMs: (rust - fifo).toFixed(2) };
  }));
}
