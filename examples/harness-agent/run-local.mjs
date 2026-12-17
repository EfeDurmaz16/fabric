// Trusted benchmark only: this automatically applies all edits to a disposable
// clean Git project. Do not pass your development checkout.
import { execFile, spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdir, mkdtemp, realpath, rm, symlink, writeFile } from 'node:fs/promises';
import { dirname, join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { setTimeout as delay } from 'node:timers/promises';
import { promisify } from 'node:util';

const execute = promisify(execFile);
const binary = process.env.FABRIC_BIN || 'fabric';

export async function runFabric({ project, goals, slots, signal }) {
  if (!Number.isSafeInteger(slots) || slots < 1 || slots > 65535 ||
      !Array.isArray(goals) || !goals.length || goals.some(g => typeof g !== 'string' || !g.trim())) {
    throw new Error('Expected a positive slot count and nonempty text goals');
  }
  const start = performance.now();
  const home = await realpath(await mkdtemp('/tmp/fab-ha2-'));
  const state = join(home, '.fabric');
  const env = {
    HOME: home, FABRIC_HOME: state,
    PATH: [home, dirname(process.execPath), process.env.PATH].join(':'),
    HARNESS_SOCKET: process.env.HARNESS_SOCKET,
    GIT_CONFIG_NOSYSTEM: '1',
  };
  const call = async (...args) => {
    const { stdout } = await execute(binary, [...args, '--json'], {
      cwd: project, env, signal, maxBuffer: 16 * 1024 * 1024, timeout: 600_000,
    }).catch(err => {
      signal?.throwIfAborted();
      throw new Error(`fabric ${args[0]} failed (${err.code})`);
    });
    return JSON.parse(stdout);
  };

  let daemon;
  const serve = async () => {
    signal?.throwIfAborted();
    daemon = spawn(binary, ['--json', 'serve', '--listen', '127.0.0.1:0', '--wire', 'tcp-tls'],
      { cwd: home, env, stdio: ['ignore', 'pipe', 'inherit'] });
    const lines = createInterface({ input: daemon.stdout });
    const ready = once(lines, 'line', { signal: AbortSignal.timeout(10_000) });
    await once(daemon, 'spawn');
    return JSON.parse((await ready)[0]).node.node;
  };
  const stop = async () => {
    if (daemon?.pid && daemon.exitCode === null && daemon.signalCode === null) {
      const close = once(daemon, 'close');
      daemon.kill();
      const timeout = setTimeout(() => daemon.kill('SIGKILL'), 5000);
      await close;
      clearTimeout(timeout);
    }
  };
  try {
    await mkdir(state, { mode: 0o700 });
    await symlink(fileURLToPath(new URL('./acp.mjs', import.meta.url)), join(home, 'fabric-ha2'));
    await writeFile(join(state, 'harness.toml'),
      '[acp.fabric-ha2]\nstate_dir = ".fabric-ha2"\n', { mode: 0o600 });
    const node = await serve();
    await stop();
    await writeFile(join(state, 'authority.toml'),
      `[runner_slots]\n"${node}" = ${slots}\n`, { mode: 0o600 });
    if (await serve() !== node) throw new Error('Fabric node changed');
    const ready = performance.now();
    const { batch, jobs } = await call('run', '--harness', 'acp:fabric-ha2',
      ...goals.flatMap(goal => ['--goal', goal]));
    // The human watcher backs off to 5 seconds. Bound sampling delay here.
    const deadline = performance.now() + 600_000;
    for (;;) {
      const { outcomes } = await call('ps', batch);
      if (outcomes.length !== goals.length || outcomes.some(o => ['failed', 'cancelled'].includes(o.state))) {
        throw new Error('Incomplete Fabric batch');
      }
      if (outcomes.every(o => o.state === 'succeeded')) break;
      if (performance.now() >= deadline) throw new Error('Timed out waiting for the Fabric batch');
      await delay(100, undefined, { signal });
    }
    const done = performance.now();
    const preview = await call('accept', batch, '--all');
    if (preview.verification || !preview.digest) throw new Error('Unexpected verifier or empty preview');
    const applied = await call('accept', batch, '--all', '--apply', preview.digest);
    if (!applied.applied) throw new Error('Fabric did not apply edits');
    const end = performance.now();
    return { batch, jobs, files: applied.files, elapsedMs: end - start,
      setupMs: ready - start, runMs: done - ready, acceptMs: end - done };
  } finally {
    await stop();
    await rm(home, { recursive: true, force: true });
  }
}
