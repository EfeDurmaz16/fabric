import { execFileSync } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { runFabric } from './run-local.mjs';
import { broker, runJob, tasks } from './job.mjs';

export async function compare({ arms, execute, signal, selected = tasks }) {
  const records = [];
  for (const arm of arms) {
    signal.throwIfAborted();
    const project = await mkdtemp('/tmp/fabric-example-');
    const directory = await mkdtemp('/tmp/ha2-');
    const goals = selected.map(t => t.prompt);
    const server = broker(execute, goals);
    const git = (...args) => execFileSync('git', args, {
      cwd: project, env: { PATH: process.env.PATH, HOME: directory, GIT_CONFIG_NOSYSTEM: '1' },
    });
    const oldSocket = process.env.HARNESS_SOCKET;
    try {
      git('init', '-q');
      for (const task of selected) await writeFile(join(project, task.file), task.input);
      git('add', '.');
      git('-c', 'user.name=Demo', '-c', 'user.email=test@example.invalid', 'commit', '-qm', 'base');
      process.env.HARNESS_SOCKET = join(directory, 'broker.sock');
      server.listen(process.env.HARNESS_SOCKET);
      await once(server, 'listening');
      const start = performance.now();
      let fabric;
      if (arm === 'fabric') {
        fabric = await runFabric({ project, goals, slots: goals.length, signal });
      } else if (arm === 'direct') {
        const results = await Promise.allSettled(goals.map(prompt =>
          runJob({ cwd: project, prompt, signal }, execute)));
        for (const r of results) if (r.status === 'rejected') throw r.reason;
      } else throw new Error('Unknown arm');
      for (const task of selected) {
        if (await readFile(join(project, task.file), 'utf8') !== task.expected)
          throw new Error('Combined patch failed verification');
      }
      const record = { arm, startMs: start, verified: goals.length, elapsedMs: performance.now() - start, fabric };
      records.push(record);
      console.log(JSON.stringify(record));
    } finally {
      if (oldSocket === undefined) delete process.env.HARNESS_SOCKET;
      else process.env.HARNESS_SOCKET = oldSocket;
      server.close();
      server.closeAllConnections();
      await rm(project, { recursive: true, force: true });
      await rm(directory, { recursive: true, force: true });
    }
  }
  return records;
}
