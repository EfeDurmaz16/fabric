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

// The SDK may absorb a 429 and retry it inside Codex. Bound these tiny
// benchmark jobs even when the public response never reports a status.
export async function boundedTurn(agent, session, prompt, signal, limitMs = 60_000) {
  const abortSignal = AbortSignal.any([signal, AbortSignal.timeout(limitMs)]);
  abortSignal.throwIfAborted();
  try {
    return await agent.generate({ session, prompt, abortSignal });
  } catch (error) {
    // Aborting the response alone leaves the durable turn running.
    if (abortSignal.aborted) await agent.cancel({ session }).catch(() => {});
    throw error;
  }
}

// Use only with these public fixtures. Reusing two VMs is intentional.
// Each file has one VM and each turn gets a fresh directory and session.
export async function remoteRuntime({ createHarnessSandboxPool, directory, model, signal }) {
  const world = benchmarkWorld(directory);
  const ids = tasks.map(() => 'fabric-' + randomUUID());
  const started = new Set();
  const busy = new Set();
  const halt = new AbortController();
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
  await world.start();
  async function execute(prompt, abort) {
    const slot = tasks.findIndex(t => t.prompt === prompt);
    if (slot < 0 || busy.has(slot)) throw new Error('Invalid request');
    busy.add(slot);
    let stage = 'acquire';
    try {
      const abortSignal = AbortSignal.any([signal, abort, halt.signal]);
      abortSignal.throwIfAborted();
      const sandboxId = ids[slot];
      const box = await pool.getSandboxSession({ sandboxId, abortSignal });
      const task = tasks[slot];
      const workDir = 'task-' + randomUUID();
      const path = workDir + '/' + task.file;
      const start = performance.now();
      stage = 'write';
      await box.writeTextFile({ path, content: task.input, abortSignal });
      stage = 'session';
      const agent = new HarnessAgent({
        id: workDir, harness: codex, world, model, reasoning: 'low',
        auth: 'ai-gateway', getSandboxSession: pool.getSandboxSession,
        sandboxConfig: { workDir },
      });
      const session = await agent.createSession({ sandboxId });
      stage = 'generate';
      const ready = performance.now();
      const result = await boundedTurn(agent, session, prompt, abortSignal);
      const done = performance.now();
      stage = 'read';
      const output = await box.readTextFile({ path, abortSignal });
      stage = 'verify';
      if (output !== task.expected) throw new Error('Codex patch mismatch');
      console.log(JSON.stringify({ file: task.file, writeAndSessionMs: ready - start,
        startedMs: ready, turnMs: done - ready, readMs: performance.now() - done,
        inputTokens: result.totalUsage?.inputTokens, outputTokens: result.totalUsage?.outputTokens }));
      return output;
    } catch (error) {
      // ACP intentionally hides host errors. Expose only safe diagnostics.
      const status = error?.status ?? error?.statusCode ?? error?.response?.status;
      const rateLimited = status === 429 || /\b429\b|rate.limit|too many requests/i.test(String(error?.message));
      halt.abort();
      console.error(JSON.stringify({ slot, stage, rateLimited, timedOut: error?.name === 'TimeoutError',
        status: Number.isInteger(status) ? status : undefined }));
      throw error;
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

// Opt in to the fleet resolver without changing either runtime's session
// lifecycle. Capacity spans the full suite, including all reused VM turns.
export async function fleetPoolFactory(mode, path = process.env.CAPSULE_PROVIDERS) {
  if (mode !== '--local' && mode !== '--vercel') throw new Error('Invalid fleet mode');
  const { fabric } = await import('../../sdk/typescript/dist/harness.js');
  const { local, vercel } = await import(pathToFileURL(path).href);
  const remote = mode === '--vercel';
  const cost = remote ? Number(process.env.VERCEL_SESSION_COST_MICROS) : 0;
  const usd = remote ? Number(process.env.FABRIC_BUDGET_USD) : 0;
  if (remote && (!Number.isSafeInteger(cost) || cost <= 0 || !Number.isFinite(usd) || usd <= 0))
    throw new Error('Set VERCEL_SESSION_COST_MICROS and FABRIC_BUDGET_USD for fleet mode');
  return ({ maxSessions, create }) => {
    const provider = (remote ? vercel : local)({ capacity: maxSessions, create, costMicros: cost });
    const resolver = fabric({ providers: [provider], maxConcurrency: maxSessions, budget: { usd } });
    return { getSandboxSession: resolver, close: resolver.close, release: resolver.release };
  };
}

async function main() {
  const mode = process.argv[2];
  const smoke = process.argv[3] === '--smoke';
  if (process.argv.length !== 4 || (!smoke && process.argv[3] !== '--compare'))
    throw new Error('Choose --smoke or --compare');
  if (mode !== '--vercel' && mode !== '--local') throw new Error('Pass --local or --vercel');
  const model = process.env.CODEX_MODEL;
  if (!model || !(process.env.CAPSULE_AI || process.env.CAPSULE_PROVIDERS) || !process.env.FABRIC_BIN)
    throw new Error('Missing model, Capsule or Fabric');
  if (mode === '--vercel' && !process.env.VERCEL_OIDC_TOKEN) throw new Error('Missing OIDC');
  const createHarnessSandboxPool = process.env.CAPSULE_PROVIDERS
    ? await fleetPoolFactory(mode)
    : (await import(pathToFileURL(process.env.CAPSULE_AI).href)).createHarnessSandboxPool;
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
