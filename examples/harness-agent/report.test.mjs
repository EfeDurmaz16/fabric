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
