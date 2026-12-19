// Verify one complete, counterbalanced comparison before printing a summary.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { orders } from './orders.mjs';
import { jobs } from './workload.mjs';

const lines = readFileSync(process.argv[2], 'utf8').trim().split('\n').map(line => JSON.parse(line));

const [meta, setup, versions, ...rest] = lines;
const ablation = meta.first === 'ablation';
assert.ok(ablation || meta.first === 'daemon');
assert.equal(lines.length, ablation ? orders.flat().length + 5 : 9);
assert.ok(['--offline', '--live'].includes(meta.mode));
assert.equal(meta.count, jobs.length);
assert.equal(meta.workload, createHash('sha256').update(JSON.stringify(jobs)).digest('hex'));
const [{ records }, loss] = [rest.pop(), rest.pop()];
if (ablation) {
  assert.deepEqual(rest.map(r => [r.round, r.arm]),
    orders.flatMap((order, round) => order.map(arm => [round, arm])));
} else assert.deepEqual(rest.map(x => x.arm), ['fifo', 'rust', 'rust', 'fifo']);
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
const summaries = rest.map(({ arm, verifiedGrants, elapsedMs, rows, settledMs, p50Ms, p95Ms, lanes, round, clusterReadyMs }) => {
  if (arm === 'rust' || arm === 'resident') assert.equal(verifiedGrants, jobs.length);
  if (arm === 'batch' || arm === 'adaptive') {
    assert.equal(verifiedGrants, 4);
    assert.equal(lanes.length, verifiedGrants);
    assert.deepEqual(lanes.flatMap(l => l.checks).sort(), jobs.map(j => j.id).sort());
    for (const lane of lanes) {
      assert.ok(Object.hasOwn(slots, lane.provider));
      assert.ok(!lane.declined || (arm === 'adaptive' && lane.provider !== 'local'));
      let last = 0;
      for (const id of lane.checks) {
        const row = rows.find(r => r.id === id);
        assert.equal(row.name, lane.provider);
        assert.ok(row.startMs >= last);
        last = row.finishMs;
      }
    }
  }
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
  return { arm, round, elapsedMs, clusterReadyMs: clusterReadyMs ?? 0,
    declined: lanes?.filter(l => l.declined).length ?? 0, p50Ms, p95Ms, settledMs, privateMs: Math.max(...privateTimes),
    firstMs: Math.min(...rows.map(r => r.startMs)), ...counts,
    slotOccupancyPct: Math.round(occupied / (4 * elapsedMs) * 1000) / 10 };
});
console.log(meta.mode, setup, versions);
console.table(summaries);
if (ablation) {
  const mean = values => values.reduce((total, v) => total + v, 0) / values.length;
  const round = n => Math.round(n * 100) / 100;
  const summary = orders[0].map(arm => {
    const runs = summaries.filter(s => s.arm === arm);
    const avg = key => round(mean(runs.map(r => r[key])));
    return { arm, elapsedMs: avg('elapsedMs'), settledMs: avg('settledMs'), setupMs: avg('clusterReadyMs'),
      firstMs: avg('firstMs'), p50Ms: avg('p50Ms'), p95Ms: avg('p95Ms'), privateMs: avg('privateMs'),
      occupancy: avg('slotOccupancyPct'), local: avg('local'), vercel: avg('vercel'), daytona: avg('daytona'),
      declined: avg('declined') };
  });
  console.table(summary);
  const compare = (base, next) => {
    const times = arm => summaries.filter(s => s.arm === arm).map(s => s.elapsedMs);
    const before = times(base);
    const after = times(next);
    const delta = before.map((time, i) => time - after[i]);
    return { base, next, savedMs: round(mean(delta)), savedPct: round(100 * mean(delta) / mean(before)),
      wins: delta.filter(n => n > 0).length, pairedMs: delta.map(round).join(', ') };
  };
  console.table([compare('rust', 'resident'), compare('resident', 'batch'), compare('batch', 'adaptive'),
    compare('rust', 'adaptive'), compare('fifo', 'adaptive')]);
  console.log(loss);
} else {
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
}
