// Trusted local experiment only. A custom one-turn HarnessV2 adapter around
// the installed Codex CLI, not @ai-sdk/harness-codex or a VM security boundary.
import { createInterface } from 'node:readline';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { constants } from 'node:fs';
import { mkdtemp, open, readdir, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createEmptyHarnessV2Usage } from '@ai-sdk/harness';
import { HarnessAgent } from '@ai-sdk/harness/agent';
import { benchmarkWorld } from './world.mjs';
import { tasks } from './job.mjs';

async function edit(task, cwd, model, signal) {
  signal.throwIfAborted();
  const file = join(cwd, task.file);
  await writeFile(file, task.input, { flag: 'wx', mode: 0o600 });
  signal.throwIfAborted();
  const env = { PATH: process.env.PATH, HOME: process.env.HOME };
  if (process.env.CODEX_HOME) env.CODEX_HOME = process.env.CODEX_HOME;
  const started = performance.now();
  let usage;
  await new Promise((resolve, reject) => {
    const child = spawn('codex', ['exec', '--json', '--ephemeral', '--ignore-user-config',
      '--skip-git-repo-check', '--sandbox', 'workspace-write', '--model', model,
      '-c', 'model_reasoning_effort="low"', task.prompt],
    { cwd, env, stdio: ['ignore', 'pipe', 'ignore'] });
    createInterface({ input: child.stdout }).on('line', line => {
      try {
        const event = JSON.parse(line);
        if (event.type === 'turn.completed') usage = event.usage;
      } catch { /* Never record CLI text. */ }
    });
    const stop = () => child.kill('SIGKILL');
    signal.addEventListener('abort', stop, { once: true });
    if (signal.aborted) stop();
    child.on('error', () => reject(new Error('Cannot start local Codex CLI')));
    child.once('close', code => {
      signal.removeEventListener('abort', stop);
      if (code === 0 && !signal.aborted) resolve();
      else reject(new Error('Local Codex exited unsuccessfully'));
    });
  });
  console.log(JSON.stringify({ file: task.file, startedMs: started,
    codexMs: performance.now() - started, inputTokens: usage?.input_tokens,
    cachedTokens: usage?.cached_input_tokens, outputTokens: usage?.output_tokens }));
  if ((await readdir(cwd)).length !== 1) throw new Error('Unexpected files');
  const handle = await open(file, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const stat = await handle.stat();
    if (!stat.isFile() || stat.nlink !== 1 || stat.size !== Buffer.byteLength(task.expected))
      throw new Error('Unexpected patch');
    const bytes = Buffer.alloc(stat.size + 1);
    const { bytesRead } = await handle.read(bytes);
    const actual = bytes.subarray(0, bytesRead);
    if (!actual.equals(Buffer.from(task.expected))) throw new Error('Unexpected patch');
    return actual.toString('utf8');
  } finally {
    await handle.close();
  }
}

// Implement only the operations the custom harness requires. Never delegate a
// shell command, arbitrary prompt or caller-provided filename to this runner.
async function scratch({ sandboxId, abortSignal }) {
  abortSignal.throwIfAborted();
  const cwd = await mkdtemp(join(tmpdir(), 'ha2-codex-'));
  let editing;
  return {
    id: sandboxId, defaultWorkingDirectory: cwd,
    async destroy() {
      await editing?.catch(() => {});
      await rm(cwd, { recursive: true, force: true });
    },
    async run({ command, env, workingDirectory, abortSignal: driveSignal }) {
      const signal = AbortSignal.any([abortSignal, driveSignal]);
      signal.throwIfAborted();
      if (command === 'mkdir -p "$WORK_DIR"' && env.WORK_DIR === cwd)
        return { exitCode: 0, stdout: '', stderr: '' };
      const task = tasks.find(t => t.prompt === env?.PROMPT);
      if (command !== 'edit' || !task || workingDirectory !== cwd)
        throw new Error('Unexpected local operation');
      if (editing) throw new Error('Already started');
      editing = edit(task, cwd, env.MODEL, signal);
      const stdout = await editing;
      return { exitCode: 0, stdout, stderr: '' };
    },
  };
}

export async function localRuntime({ createHarnessSandboxPool, directory, model, signal }) {
  signal.throwIfAborted();
  const requests = new Map();
  const pool = createHarnessSandboxPool({
    maxSessions: 2,
    async create({ sandboxId, abortSignal }) {
      const request = requests.get(sandboxId);
      if (!request) throw new Error('Inactive request');
      return scratch({ sandboxId, abortSignal: AbortSignal.any([abortSignal, request]) });
    },
  });
  const world = benchmarkWorld(directory);
  const harness = {
    specificationVersion: 'harness-v2', harnessId: 'local-codex-cli', builtinTools: {},
    capabilities: { vision: false, steering: false, structuredOutput: false,
      manualCompaction: false, browserRuntime: false, builtinToolFiltering: false },
    async drive({ context }) {
      const incoming = context.log.getCurrentTurn()?.submissions ?? context.log.getUndeliveredSubmissions();
      if (!incoming.length) return;
      const [{ id, data }] = incoming;
      if (incoming.length !== 1 || data.type !== 'prompt') throw new Error('Expected one prompt');
      const body = data.message.content;
      const prompt = typeof body === 'string' ? body : body.length === 1 && body[0].text;
      if (!tasks.some(t => t.prompt === prompt)) throw new Error('Unknown task');
      const out = await context.effect({
        key: id, name: 'codex.exec', input: { prompt, model }, replay: 'never',
        deliveredSubmissionIds: [id],
        async fn({ abortSignal, emit }) {
          const { session } = await context.sandbox();
          emit({ type: 'stream-start', modelId: model });
          const { stdout } = await session.run({ command: 'edit', env: { PROMPT: prompt, MODEL: model },
            abortSignal: AbortSignal.any([signal, abortSignal, context.stopAbortSignal]) });
          emit({ type: 'text-start', id });
          emit({ type: 'text-delta', id, delta: stdout });
          emit({ type: 'text-end', id });
          return true;
        },
      });
      if (out.type !== 'result') throw new Error('Codex effect failed');
      const finishReason = { unified: 'stop', raw: 'success' };
      const usage = createEmptyHarnessV2Usage();
      await context.finishStep({ stepNumber: 0, finishReason, usage });
      await context.finishTurn({ finishReason, totalUsage: usage });
    },
  };
  const agent = new HarnessAgent({ id: 'fabric-local-codex', harness, world, model,
    getSandboxSession: pool.getSandboxSession, sandboxConfig: { workDir: '.' } });
  await world.start();
  return {
    async execute(prompt, callerSignal = signal) {
      if (!tasks.some(t => t.prompt === prompt)) throw new Error('Unknown task');
      const abortSignal = AbortSignal.any([signal, callerSignal]);
      abortSignal.throwIfAborted();
      const sandboxId = randomUUID();
      requests.set(sandboxId, abortSignal);
      try {
        const session = await agent.createSession({ sandboxId });
        const result = await agent.generate({ session, prompt, abortSignal });
        abortSignal.throwIfAborted();
        return result.text;
      } finally {
        requests.delete(sandboxId);
        await pool.release(sandboxId);
      }
    },
    async close() {
      try { await pool.close(); } finally { await world.close(); }
    },
  };
}
