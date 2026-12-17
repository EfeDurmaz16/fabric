import assert from 'node:assert/strict';
import test from 'node:test';

test('cancel queued admissions if cleanup pins the only usable slot', {
  skip: !process.env.CAPSULE_PROVIDERS && 'Build the SDK before running placement tests',
  timeout: 3000,
}, async () => {
  const { adaptive } = await import('./adaptive.mjs');
  let opens = 0, releases = 0;
  const provider = {
    name: 'local', capacity: 1, capabilities: [], costMicros: 0,
    async getSandboxSession({ sandboxId }) { opens++; return { id: sandboxId }; },
    async release() { if (!releases++) throw new Error('cleanup unavailable'); },
    async close() {},
  };
  const jobs = ['one', 'two'].map(id => ({ id, requires: [] }));
  await assert.rejects(adaptive(jobs, [provider], async () => {}), /Fabric run failed/);
  assert.equal(opens, 1);
  assert.equal(releases, 2);
});
