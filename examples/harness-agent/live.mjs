import { createVercelNetworkSandboxSession } from '@ai-sdk/sandbox-vercel';
import { HarnessAgent } from '@ai-sdk/harness/agent';
import { codex } from '@ai-sdk/harness-codex';
import { Sandbox } from '@vercel/sandbox';
import { benchmarkWorld } from './world.mjs';
import { randomUUID } from 'node:crypto';
import { mkdtemp, rm } from 'node:fs/promises';
import { pathToFileURL } from 'node:url';
import { compare } from './compare.mjs';
import { tasks } from './job.mjs';

// Use only with these public fixtures. Reusing two VMs is intentional.
// Each file has one VM and each turn gets a fresh directory and session.
export async function remoteRuntime({ createHarnessSandboxPool, directory, model, signal }) {
  const world = benchmarkWorld(directory);
  await world.start();
  const ids = tasks.map(() => 'fabric-' + randomUUID());
  const started = new Set();
  const busy = new Set();
  const pool = createHarnessSandboxPool({
    maxSessions: ids.length,
    create: async ({ sandboxId, abortSignal }) => {
      if (!ids.includes(sandboxId) || started.has(sandboxId)) throw new Error('Unowned or repeated create');
      started.add(sandboxId);
      const start = performance.now();
      console.log(JSON.stringify({ creating: sandboxId }));
      const box = await createVercelNetworkSandboxSession({
        sandboxId, abortSignal, timeout: 600000, region: 'iad1', runtime: 'node24',
      });
      console.log(JSON.stringify({ created: sandboxId, createMs: performance.now() - start }));
      return box;
    },
  });
  async function execute(prompt, abort) {
    const slot = tasks.findIndex(t => t.prompt === prompt);
    if (slot < 0 || busy.has(slot)) throw new Error('Invalid request');
    busy.add(slot);
    try {
      const abortSignal = AbortSignal.any([signal, abort]);
      abortSignal.throwIfAborted();
      const sandboxId = ids[slot];
      const box = await pool.getSandboxSession({ sandboxId, abortSignal });
      const task = tasks[slot];
      const workDir = 'task-' + randomUUID();
      const path = workDir + '/' + task.file;
      const start = performance.now();
      await box.writeTextFile({ path, content: task.input, abortSignal });
      const agent = new HarnessAgent({
        id: workDir, harness: codex, world, model, reasoning: 'low',
        auth: 'ai-gateway', getSandboxSession: pool.getSandboxSession,
        sandboxConfig: { workDir },
      });
      const session = await agent.createSession({ sandboxId });
      const ready = performance.now();
      const result = await agent.generate({ session, prompt, abortSignal });
      const done = performance.now();
      const output = await box.readTextFile({ path, abortSignal });
      if (output !== task.expected) throw new Error('Codex patch mismatch');
      console.log(JSON.stringify({ file: task.file, writeAndSessionMs: ready - start,
        turnMs: done - ready, readMs: performance.now() - done,
        inputTokens: result.totalUsage?.inputTokens, outputTokens: result.totalUsage?.outputTokens }));
      return output;
    } finally { busy.delete(slot); }
  }

  async function close() {
    try { await world.close?.(); }
    finally {
      try { await pool.close(); }
      finally {
        const checks = await Promise.allSettled([...started].map(async name => {
          try { await Sandbox.get({ name, resume: false }); }
          catch (e) {
            if ((e.status ?? e.statusCode ?? e.response?.status) !== 404) throw e;
            console.log(JSON.stringify({ absent: name }));
            return;
          }
          throw new Error('Sandbox still present');
        }));
        if (checks.some(c => c.status === 'rejected')) throw new Error('Sandbox cleanup unconfirmed, check project');
      }
    }
  }
  return { execute, close };
}

async function main() {
  const mode = process.argv[2];
  const smoke = process.argv[3] === '--smoke';
  if (process.argv.length !== 4 || (!smoke && process.argv[3] !== '--compare'))
    throw new Error('Choose --smoke or --compare');
  if (mode !== '--vercel' && mode !== '--local') throw new Error('Pass --local or --vercel');
  const model = process.env.CODEX_MODEL;
  if (!model || !process.env.CAPSULE_AI || !process.env.FABRIC_BIN) throw new Error('Missing model, Capsule or Fabric');
  if (mode === '--vercel' && !process.env.VERCEL_OIDC_TOKEN) throw new Error('Missing OIDC');
  const { createHarnessSandboxPool } = await import(pathToFileURL(process.env.CAPSULE_AI).href);
  const start = performance.now();
  const cancel = new AbortController();
  for (const event of ['SIGINT', 'SIGTERM']) process.once(event, () => cancel.abort());
  const signal = AbortSignal.any([cancel.signal, AbortSignal.timeout(520000)]);
  const directory = await mkdtemp('/tmp/ha2-world-');
  const init = mode === '--local' ? (await import('./local.mjs')).localRuntime : remoteRuntime;
  let runtime;
  try {
    runtime = await init({ createHarnessSandboxPool, directory, model, signal });
    console.log(JSON.stringify({ mode, model, effort: 'low' }));
    // Cold integration run followed by two balanced pairs.
    const arms = smoke ? ['fabric'] : ['fabric', 'direct', 'fabric', 'fabric', 'direct'];
    await compare({ arms, execute: runtime.execute, signal });
  } finally {
    try { await runtime?.close(); }
    finally { await rm(directory, { recursive: true, force: true }); }
    console.log(JSON.stringify({ totalMs: performance.now() - start }));
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main().catch(err => {
    // Provider errors may contain headers. Never print raw SDK errors.
    console.error(JSON.stringify({ failure: err.name, status: err.status ?? err.statusCode,
      rateLimited: /429|rate.limit/i.test(String(err.message)) }));
    process.exitCode = 1;
  });
}
