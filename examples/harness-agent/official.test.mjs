import { test } from 'node:test';
import assert from 'node:assert/strict';
import { HarnessAgent } from '@ai-sdk/harness/agent';
import { codex } from '@ai-sdk/harness-codex';

test('official adapter uses the Capsule resolver and fails closed before creation', async () => {
  const { createHarnessSandboxPool } = await import(process.env.CAPSULE_AI ?? '@capsule-sdk/ai');
  const seen = [];
  let creates = 0;
  const pool = createHarnessSandboxPool({
    maxSessions: 1,
    resume: async ({ sandboxId }) => { seen.push(sandboxId); throw new Error('provider refused'); },
    create: async () => { creates++; throw new Error('unexpected create'); },
  });
  try {
    const agent = new HarnessAgent({
      harness: codex, model: 'test', getSandboxSession: pool.getSandboxSession,
      auth: { mode: 'direct', env: { OPENAI_API_KEY: 'unused-test-placeholder' } },
    });
    const session = await agent.createSession({ sandboxId: 'restricted' });
    await assert.rejects(agent.generate({ session, prompt: 'Never runs', abortSignal: AbortSignal.timeout(5000) }));
    assert.ok(seen.length > 0);
    assert.ok(seen.every(s => s === 'restricted'));
    assert.equal(creates, 0);
  } finally { await pool.close(); }
});

test('a hidden provider retry cannot wait out the full sandbox budget', async () => {
  const { boundedTurn } = await import('./live.mjs');
  const { setTimeout: delay } = await import('node:timers/promises');
  const session = {};
  let cancels = 0;
  const agent = {
    async generate({ abortSignal }) {
      await delay(2000, undefined, { signal: abortSignal });
    },
    async cancel(options) {
      assert.equal(options.session, session);
      cancels++;
    },
  };
  await assert.rejects(boundedTurn(agent, session, 'fixed', new AbortController().signal, 20),
    { name: 'AbortError' });
  assert.equal(cancels, 1);
});

test('official Codex adapter resolves one local Fabric session for two SDK handles without inference', {
  skip: !process.env.CAPSULE_PROVIDERS && 'Set CAPSULE_PROVIDERS after building both SDKs',
}, async () => {
  const { fleetPoolFactory } = await import('./live.mjs');
  const { localRun } = await import('./hosts.mjs');
  const { jobs } = await import('./workload.mjs');
  const createPool = await fleetPoolFactory('--local');
  let opened = 0;
  let destroyed = 0;
  const pool = createPool({
    maxSessions: 1,
    async create({ sandboxId, abortSignal }) {
      opened++;
      return {
        id: sandboxId,
        verify: () => localRun(jobs[0].source, abortSignal),
        async destroy() { destroyed++; },
      };
    },
  });
  try {
    const agent = new HarnessAgent({
      harness: codex, model: 'test', getSandboxSession: pool.getSandboxSession,
      auth: { mode: 'direct', env: { OPENAI_API_KEY: 'unused-test-placeholder' } },
    });
    const sandboxId = 'local-check';
    const handles = await Promise.all([agent.createSession({ sandboxId }), agent.createSession({ sandboxId })]);
    const [box, duplicate] = await Promise.all(handles.map(handle => handle.getSandboxSession()));
    assert.equal(box, duplicate);
    assert.equal(box.id, sandboxId);
    assert.equal(opened, 1);
    assert.equal((await box.verify()).trim(), jobs[0].expected);
    await pool.release(sandboxId);
  } finally { await pool.close(); }
  assert.equal(destroyed, 1);
});
