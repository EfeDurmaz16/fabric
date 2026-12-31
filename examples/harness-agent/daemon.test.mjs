import assert from 'node:assert/strict';
import test from 'node:test';
import { HarnessAgent } from '@ai-sdk/harness/agent';
import { codex } from '@ai-sdk/harness-codex';
import { pathToFileURL } from 'node:url';
import { jobs } from './workload.mjs';

test('HarnessAgent resolves one pinned Rust lease and returns its slot after two session handles', {
  skip: !(process.env.FABRIC_BIN && process.env.CAPSULE_PROVIDERS) && 'Build both SDKs and provide a Fabric binary',
  timeout: 45000,
}, async () => {
  const { local, vercel, daytona } = await import(pathToFileURL(process.env.CAPSULE_PROVIDERS).href);
  const { startDaemon } = await import('./daemon.mjs');
  const { localRun } = await import('./hosts.mjs');
  const daemon = await startDaemon();
  const job = jobs.find(j => j.requires.includes('private'));
  let opens = 0, releases = 0;
  const providers = [
    local({capacity:2, capabilities:['private'], async create({sandboxId}) {
      opens++;
      return { id:sandboxId, verify:()=>localRun(job.source), async destroy() { releases++; } };
    }}),
    ...[vercel, daytona].map(factory => factory({
      capacity:1, costMicros:0, async create() { throw Error('Private check left its runner'); },
    })),
  ];
  const resolve = daemon.resolver(providers, id => id === job.id ? job.requires : ['invalid']);
  try {
    const agent = new HarnessAgent({
      harness:codex, model:'test', getSandboxSession:resolve,
      auth:{mode:'direct',env:{OPENAI_API_KEY:'unused-test-placeholder'}},
    });
    const sessions = await Promise.all([1,2].map(() => agent.createSession({sandboxId:job.id})));
    const [a,b] = await Promise.all(sessions.map(s=>s.getSandboxSession()));
    assert.equal(a,b);
    assert.equal(opens,1);
    assert.equal((await a.verify()).trim(),job.expected);
    const grant = resolve.assignment(job.id);
    await resolve.release(job.id);
    await daemon.verify(grant);
    assert.equal(releases,1);
    assert.equal(resolve.assignment(job.id),undefined);
  } finally {
    try { await resolve.close(); } finally { await daemon.close(); }
  }
});
