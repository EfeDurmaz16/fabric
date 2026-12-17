// This local benchmark ships only one public implementation and one scenario
// per process. Synthetic tenant metadata models a local-only export policy.
import { readFileSync } from 'node:fs';

const report = readFileSync(new URL('./workload/report.mjs', import.meta.url), 'utf8')
  .replace(/^export /gm, '');

// Each scenario varies an observable property of the same reporting API.
// Columns: name, jobs, latest states, duration boundaries, clock or price rule.
const all = ['succeeded', 'failed', 'cancelled', 'running', 'queued'];
const done = all.slice(0, 3);
const ms = [0, 1, 999, 1000, 1001, 59002];
const scenarios = [
  ['mixed', 5000, all, ms],
  ['subsecond', 1200, done, [1, 499, 999]],
  ['out-of-order', 9000, all, [21, 1700], 'reverse'],
  ['success-only', 2400, ['succeeded'], ms],
  ['no-start', 3300, done, ms, 'missing'],
  ['in-flight', 7600, ['running', 'queued'], ms],
  ['failed', 4100, ['failed'], [201, 9999]],
  ['free-tier', 6000, done, ms, 'free'],
  ['same-timestamp', 1400, done, [0]],
  ['poll-burst', 4200, all, ms, 'duplicates'],
  ['tenant-tiers', 3100, done, ms, 'partial'],
  ['tenant-cancel', 1000, ['cancelled'], ms],
  ['hour-boundary', 7500, done, [3599999, 3600000, 3600001]],
  ['tenant-poll-burst', 1300, done, [10, 1001], 'duplicates'],
  ['tenant-unknown', 2900, all, ms, 'missing'],
  ['exact-seconds', 6000, done, [1000, 2000, 5000]],
  ['tenant-running', 4500, ['running'], ms],
  ['tenant-reordered', 3600, done, [19, 65001], 'reverse'],
  ['late-price', 2300, all, ms, 'partial'],
  ['tenant-zero-cost', 5100, all, ms, 'free'],
  ['tenant-reused-id', 3300, ['succeeded', 'failed'], [0, 1000]],
  ['missing-prices', 8700, done, ms, 'unpriced'],
  ['tenant-queued', 1500, ['queued'], ms],
  ['tenant-clock-limit', 2800, done, ms, 'clock'],
  ['provider-collisions', 4200, all, ms, 'reserved'],
  ['tenant-unpriced', 4900, ['failed', 'cancelled'], ms, 'unpriced'],
  ['partial-second', 9100, done, [1001, 2001, 3001]],
  ['tenant-collisions', 1000, done, [0, 1234], 'reserved'],
  ['safe-clock', 2200, all, ms, 'clock'],
  ['mixed-retries', 5200, ['failed', 'running', 'cancelled'], ms, 'duplicates'],
];

// Derive totals from known input parameters before turning them into poll
// events. The oracle does not group, sort, normalize, or read back those events.
async function verify([name, size, states, lengths, rule], tag) {
  const { default: assert } = await import('node:assert/strict');
  const providers = rule === 'reserved' ? ['__proto__', 'constructor', 'toString'] : ['ecs', 'daytona', 'vercel'];
  const prices = rule === 'unpriced' ? [] : rule === 'partial' ? [13] : rule === 'free' ? [0, 0, 0] : [7, 41, 0];
  const rates = Object.fromEntries(prices.map((price, i) => [providers[i], price]));
  const counts = { total: size, active: 0, succeeded: 0, failed: 0, cancelled: 0 };
  const rows = [];
  let runtimeMs = 0, measured = 0, micros = 0, unknown = 0;
  for (let i = 0; i < size; i++) {
    const p = i % providers.length;
    const id = tag + ':' + Math.floor(i / providers.length);
    const status = states[i % states.length];
    const length = lengths[i % lengths.length];
    const active = status === 'running' || status === 'queued';
    counts[active ? 'active' : status]++;
    const known = !active && rule !== 'missing';
    if (known) {
      measured++;
      runtimeMs += length;
    }
    if (known && p < prices.length) micros += Math.trunc((length + 999) / 1000) * prices[p];
    else unknown++;

    const start = rule === 'clock' ? Number.MAX_SAFE_INTEGER - 60000 : i + 1;
    const poll = (state, atMs) => rows.push(Object.freeze({
      provider: providers[p], id, status: state, atMs, metadata: tag,
    }));
    poll('queued', start - 1);
    if (status !== 'queued' && rule !== 'missing') poll('running', start);
    if (!active) {
      poll(status, start + length);
      if (rule === 'duplicates') for (let n = 1; n <= 6; n++) poll(status, start + length + n);
    }
  }
  if (rule === 'reverse') rows.reverse();
  Object.freeze(rows);
  const expected = { version: 1, usage: { counts, runtimeMs, measured }, estimate: { micros, unknown } };
  assert.deepEqual(JSON.parse(json(rows, rates)), expected);
  const price = Math.trunc(micros / 1e6) + '.' + String(micros % 1e6).padStart(6, '0');
  assert.equal(text(rows, rates), 'Jobs ' + size + ' | Active ' + counts.active + ' | Failed ' + counts.failed +
    ' | Runtime ' + runtimeMs + ' ms | Estimate $' + price + ' | Unknown ' + unknown);
  console.log('ok ' + name + ' ' + size);
}

export const jobs = scenarios.map(scenario => {
  const [id, size] = scenario;
  const localOnly = id.startsWith('tenant-');
  const tag = localOnly ? 'local-fixture' : 'public';
  const source = "'use strict';\n" + report + '\n(' + verify.toString() + ')(' +
    JSON.stringify(scenario) + ',' + JSON.stringify(tag) + ');';
  return { id, requires: localOnly ? ['private'] : [], source, expected: 'ok ' + id + ' ' + size };
});
