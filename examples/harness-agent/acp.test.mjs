import assert from 'node:assert/strict';
import { spawn, execFile } from 'node:child_process';
import { once } from 'node:events';
import { copyFile, mkdtemp, mkdir, readFile, realpath, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { test } from 'node:test';
import { pathToFileURL } from 'node:url';
import { promisify } from 'node:util';

// Copy only the adapter and runner. Even with credentials configured, the
// adapter in this test can import only this deterministic test job.
async function setup(t) {
  const root = await realpath(await mkdtemp('/tmp/ha2-test-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  for (const file of ['acp.mjs', 'run-local.mjs']) {
    await copyFile(new URL(file, import.meta.url), join(root, file));
  }
  await writeFile(join(root, 'job.mjs'), `
    import { readFile, writeFile } from 'node:fs/promises';
    export async function runJob({cwd, prompt, signal}) {
      if (prompt === 'fail') throw new Error('private error details');
      if (prompt === 'block') {
        signal.throwIfAborted();
        await new Promise((_, reject) => signal.addEventListener('abort', () => reject(signal.reason)));
      }
      const source = await readFile(cwd + '/base.txt', 'utf8');
      await writeFile(cwd + '/' + prompt + '.txt', source + prompt);
      return { text: 'done' };
    }
  `);
  const project = join(root, 'project');
  await mkdir(project);
  await writeFile(join(project, 'base.txt'), 'common:');
  return { root, project };
}

async function adapter(t) {
  const { root, project } = await setup(t);
  const child = spawn(process.execPath, [join(root, 'acp.mjs')], {
    env: { HOME: root }, cwd: project, stdio: ['pipe', 'pipe', 'inherit'],
  });
  const closed = once(child, 'close');
  t.after(async () => {
    child.stdin.end();
    await closed;
  });
  const input = createInterface({ input: child.stdout })[Symbol.asyncIterator]();
  const send = (method, id, params) =>
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method, id, params }) + '\n');
  const read = async () => JSON.parse((await input.next()).value);
  send('initialize', 1, { protocolVersion: 1 });
  assert.deepEqual((await read()).result, { protocolVersion: 1, agentCapabilities: {} });
  send('session/new', 2, { cwd: root });
  assert.equal((await read()).error.code, -32602);
  send('session/new', 3, { cwd: project });
  const { sessionId } = (await read()).result;
  const prompt = text => send('session/prompt', 4, { sessionId, prompt: [{ type: 'text', text }] });
  const cancel = () => send('session/cancel', undefined, { sessionId });
  return { root, project, sessionId, prompt, cancel, read };
}

test('a single successful turn records only a receipt', { timeout: 5000 }, async t => {
  const { root, project, sessionId, prompt, read } = await adapter(t);
  prompt('edit');
  assert.equal((await read()).params.update.content.text, 'done');
  assert.equal((await read()).result.stopReason, 'end_turn');
  assert.equal(await readFile(join(project, 'edit.txt'), 'utf8'), 'common:edit');
  const receipt = await readFile(join(root, '.fabric-ha2', sessionId + '.json'), 'utf8');
  assert.deepEqual(JSON.parse(receipt), { sessionId, stopReason: 'end_turn' });
  prompt('again');
  assert.equal((await read()).error.code, -32602);
});

for (const text of ['fail', 'block']) {
  test('ACP fails closed on ' + text, { timeout: 5000 }, async t => {
    const { prompt, cancel, read } = await adapter(t);
    prompt(text);
    if (text === 'block') cancel();
    const response = await read();
    assert.equal(response.error.code, -32603);
    assert.doesNotMatch(JSON.stringify(response), /private error details/);
  });
}

test('real local daemon accepts three isolated edits and rejects a failed batch',
  { skip: !process.env.FABRIC_BIN, timeout: 45000 }, async t => {
    const { root, project } = await setup(t);
    const git = (...args) => promisify(execFile)('git', args, { cwd: project, env: {
      HOME: root, PATH: process.env.PATH, GIT_CONFIG_NOSYSTEM: '1',
    } });
    await git('init', '-q');
    await git('add', 'base.txt');
    await git('-c', 'user.name=Fixture', '-c', 'user.email=a@example.invalid', 'commit', '-qm', 'base');
    const { runFabric } = await import(pathToFileURL(join(root, 'run-local.mjs')));
    const run = goals => runFabric({ project, goals, slots: 2, signal: AbortSignal.timeout(18000) });
    await assert.rejects(run(['edit', 'fail']), /failed|Incomplete/);
    assert.equal((await git('status', '--short')).stdout, '');
    const result = await run(['a', 'b', 'c']);
    assert.equal(new Set(result.jobs).size, 3);
    assert.deepEqual(result.files.sort(), ['a.txt', 'b.txt', 'c.txt']);
    for (const name of ['a', 'b', 'c']) {
      assert.equal(await readFile(join(project, name + '.txt'), 'utf8'), 'common:' + name);
    }
  });
