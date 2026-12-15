// Run against a trusted installed fleet preview or the two local builds.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const bundle = import.meta.dirname;
const cli = resolve(process.argv[2] ?? join(bundle, 'fabric'));
const bridge = resolve(process.argv[3] ?? join(bundle, 'capsule/dist/index.js'));
const { localDrives } = await import(pathToFileURL(bridge));
const root = mkdtempSync(join(tmpdir(), 'fluid-workspace-'));
function workspace(...args) {
  const env = { HOME: root, FABRIC_HOME: join(root, 'state'), PATH: process.env.PATH };
  return JSON.parse(execFileSync(cli, ['workspace', ...args, '--json'], {
    env, cwd: root, encoding: 'utf8', stdio: 'pipe',
  }));
}

try {
  const pool = localDrives({ root: join(root, 'drives'), owner: 'local-demo' });
  const original = await pool.create('original');
  await pool.withMount(original, ({ source }) => writeFileSync(join(source, 'note'), 'original'));
  const { version: base } = await pool.withSnapshot(original, ({ source }) =>
    workspace('create', 'project', '--path', source));
  const [a, b] = await Promise.all(['a', 'b'].map(async name => {
    const id = await pool.fork(original, name);
    const first = workspace('fork', 'project', '--revision', base, '--branch', name);
    await pool.withMount(id, ({ source }) => {
      assert.equal(readFileSync(join(source, 'note'), 'utf8'), 'original');
      writeFileSync(join(source, 'note'), name);
    });
    const saved = await pool.withSnapshot(id, ({ source }) =>
      workspace('save', name, '--base', first.version, '--path', source));
    await pool.destroy(id);
    return saved.version;
  }));
  await pool.destroy(original);
  console.log('Removed all three local drives. Reviewing saved changes.');
  function inspect(name, version, path) {
    workspace('restore', name, '--revision', version, '--path', path);
    return readFileSync(join(root, path, 'note'), 'utf8');
  }
  assert.equal(inspect('a', a, 'review-a'), 'a');
  assert.equal(inspect('b', b, 'review-b'), 'b');
  const accept = (name, revision) =>
    workspace('accept', 'project', '--base', base, '--branch', name, '--candidate', revision);
  const accepted = accept('a', a);
  assert.throws(() => accept('b', b), error => error.status !== 0 && /stale target workspace version/.test(error.stderr));
  assert.equal(workspace('history', 'project').version, accepted.version);
  assert.equal(inspect('project', accepted.version, 'final'), 'a');
  console.log('Accepted A. Rejected stale B. Restored the reviewed bytes.');
} finally {
  rmSync(root, { recursive: true, force: true });
}
