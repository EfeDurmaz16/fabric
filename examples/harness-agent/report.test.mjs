import { test } from 'node:test';
import assert from 'node:assert/strict';
import { summarize } from './report.mjs';

test('separate the overlapping Codex window and exclude the cold batch', () => {
  const events = ['fabric', 'direct', 'fabric', 'fabric', 'direct'].flatMap((arm, i) => [
    { file: 'a', startedMs: 10, codexMs: 30 }, { file: 'b', startedMs: 20, codexMs: 40 },
    { arm, verified: 2, startMs: 0, elapsedMs: i === 0 ? 999 : arm === 'fabric' ? 75 : 70 },
  ]);
  const summary = summarize(events);
  assert.equal(summary.batches[0].codexWindow, 50);
  assert.equal(summary.deltaMs, 5);
  assert.equal(summary.outsideDeltaMs, 5);
  assert.throws(() => summarize(events.slice(0, -1)));
});

test('remote turns use the generate window and cannot mix with CLI samples', () => {
  const events = ['fabric', 'direct', 'fabric', 'fabric', 'direct'].flatMap(arm => [
    { file: 'a', startedMs: 10, turnMs: 42 }, { file: 'b', startedMs: 5, turnMs: 40 },
    { arm, verified: 2, startMs: 0, elapsedMs: arm === 'fabric' ? 75 : 70 },
  ]);
  const summary = summarize(events);
  assert.equal(summary.timing, 'turnMs');
  assert.equal(summary.batches[0].codexWindow, 47);
  assert.equal(summary.outsideDeltaMs, 5);
  assert.throws(() => summarize([...events, { codexMs: 1 }]), /Mixed/);
  assert.throws(() => summarize(events.slice(0, -2)));
});

test('the aborted Vercel pilot does not produce a speed comparison', async () => {
  const { readFile } = await import('node:fs/promises');
  const log = await readFile(new URL('./vercel-partial.jsonl', import.meta.url), 'utf8');
  const events = log.trim().split('\n').map(line => JSON.parse(line));
  assert.deepEqual(events.filter(e => e.absent).map(e => e.absent).sort(), [1, 2]);
  assert.throws(() => summarize(events), /complete crossover/);
});
