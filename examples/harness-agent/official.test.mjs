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
