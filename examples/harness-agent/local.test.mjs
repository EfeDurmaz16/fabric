import assert from 'node:assert/strict';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { tasks } from './job.mjs';
import { localRuntime } from './local.mjs';

test('local custom adapter drives two real SDK sessions with a mock Codex executable', async t => {
  const { createHarnessSandboxPool } = await import(process.env.CAPSULE_AI ?? '@capsule-sdk/ai');
  const root = await mkdtemp(join(tmpdir(), 'ha2-mock-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const path = process.env.PATH;
  t.after(() => { process.env.PATH = path; });
  process.env.PATH = root;
  await writeFile(join(root, 'codex'), `#!${process.execPath}
const fs = require('node:fs');
if (process.argv[2] !== 'exec' || !process.argv.includes('--ignore-user-config')) process.exit(1);
if (fs.existsSync('azure.ts')) {
  fs.writeFileSync('azure.ts', fs.readFileSync('azure.ts','utf8').replace('    case "Stopped":', '    case "Cancelled":\\n    case "Stopped":'));
} else {
  fs.writeFileSync('daytona.ts', fs.readFileSync('daytona.ts','utf8').replace('Math.floor', 'Math.ceil'));
}
`, { mode: 0o700 });
  const signal = AbortSignal.timeout(10000);
  const runtime = await localRuntime({ createHarnessSandboxPool, directory: join(root, 'world'),
    model: 'test', signal });
  try {
    await assert.rejects(runtime.execute('outside the allowlist'), /Unknown task/);
    const outputs = await Promise.all(tasks.map(task => runtime.execute(task.prompt)));
    assert.deepEqual(outputs, tasks.map(t => t.expected));
    await assert.rejects(runtime.execute(tasks[0].prompt, AbortSignal.abort()), {name: 'AbortError'});
    await writeFile(join(root, 'codex'), `#!${process.execPath}\nprocess.exit(0)\n`);
    await assert.rejects(runtime.execute(tasks[0].prompt));
  } finally { await runtime.close(); }
});
