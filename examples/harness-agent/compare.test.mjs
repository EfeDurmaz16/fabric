import assert from 'node:assert/strict';
import { test } from 'node:test';
import { tasks } from './job.mjs';
import { compare } from './compare.mjs';

test('wrong output fails even when the worker returned success', async () => {
  await assert.rejects(compare({ arms: ['direct'], execute: async () => 'OK',
    signal: AbortSignal.timeout(5000) }), /Unexpected Codex patch/);
});

test('both paths verify identical combined outputs with a fixture, real Fabric daemon', {
  skip: !process.env.FABRIC_BIN,
}, async () => {
  const calls = [];
  const records = await compare({ arms: ['direct', 'fabric'], signal: AbortSignal.timeout(30000),
    execute: async prompt => {
      calls.push(prompt);
      return tasks.find(t => t.prompt === prompt).expected;
    } });
  assert.deepEqual(records.map(r => r.verified), [2, 2]);
  assert.equal(calls.length, 4);
});
