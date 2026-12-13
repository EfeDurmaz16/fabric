import assert from 'node:assert/strict';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import {
  chmodSync, copyFileSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync,
  statSync, symlinkSync, writeFileSync,
} from 'node:fs';
import { join, resolve } from 'node:path';
import test from 'node:test';

function times(dir) {
  return readdirSync(dir, { recursive: true }).sort().map(file =>
    [file, statSync(join(dir, file), { bigint: true }).mtimeNs]);
}

test('fresh paired route, real local identities, offline adapter and synthetic OIDC', async t => {
  const root = mkdtempSync('/tmp/fr-');
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const home = join(root, 'state');
  const project = join(root, 'project');
  const binary = join(root, 'fabric');
  const script = join(root, 'fleet-ready.mjs');
  symlinkSync(resolve(process.env.FABRIC_BIN || 'target/debug/fabric'), binary);
  for (const file of readdirSync(import.meta.dirname).filter(f =>
    f === 'fleet-ready.mjs' || /^capsule_vercel_.*\.mjs$/.test(f))) {
    copyFileSync(join(import.meta.dirname, file), join(root, file));
    chmodSync(join(root, file), 0o644);
  }
  mkdirSync(project);
  const basic = { HOME: root, PATH: process.env.PATH, FABRIC_HOME: home };
  const options = { cwd: project, env: basic, encoding: 'utf8', timeout: 45_000 };
  execFileSync('git', ['init', '-q'], options);
  execFileSync('git', ['-c', 'user.name=Test', '-c', 'user.email=test@example.invalid',
    'commit', '-qm', 'fixture', '--allow-empty'], options);
  const elf = Buffer.alloc(64);
  elf.write('7f454c460201', 'hex');
  elf.writeUInt16LE(62, 18);
  const linux = join(root, 'linux');
  const adapter = join(root, 'not-loaded.mjs');
  writeFileSync(linux, elf, { mode: 0o600 });
  writeFileSync(adapter, 'throw Error("unexpected import")', { mode: 0o600 });
  const route = {
    ...basic, VERCEL_ORG_ID: 'team_fixture', VERCEL_PROJECT_ID: 'prj_fixture',
    FABRIC_DASHBOARD_CAPSULE_MODEL: 'model', FABRIC_CODEX_VERSION: '1.2.3',
    FABRIC_CAPSULE_ENTRIES: JSON.stringify({ capsuleBridgeEntry: adapter, sandboxSdkEntry: adapter }),
    FABRIC_LINUX_BINARY: linux, FABRIC_LINUX_SHA256: createHash('sha256').update(elf).digest('hex'),
  };
  const run = (env, ...args) => spawnSync(process.execPath, [script, ...args], { ...options, env });
  assert.equal(run(route).status, 1);
  assert.ok(!readdirSync(root).includes('state'));
  const setup = run(route, '--setup');
  assert.equal(setup.status, 0, setup.stderr);
  const primary = setup.stdout.match(/PRIMARY=(fab1[a-z2-7]+)/)[1];
  const claims = {
    owner_id: route.VERCEL_ORG_ID, project_id: route.VERCEL_PROJECT_ID,
    environment: 'development', exp: Math.floor(Date.now() / 1000) + 3600,
  };
  const token = body => 'header.' + Buffer.from(JSON.stringify(body)).toString('base64url') + '.secret';
  const env = { ...route, FABRIC_DASHBOARD_CAPSULE_PRIMARY: primary, VERCEL_OIDC_TOKEN: token(claims) };
  const before = times(home);
  assert.equal(run(env, '--setup').status, 1);
  const result = run(env);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /claims are unverified/);
  for (const changes of [
    { VERCEL_OIDC_TOKEN: undefined }, { VERCEL_OIDC_TOKEN: token({ ...claims, exp: 1 }) },
    { VERCEL_OIDC_TOKEN: token({ ...claims, project_id: 'prj_secret' }) },
    { VERCEL_OIDC_TOKEN: 'secret.bad.secret' }, { FABRIC_DASHBOARD_CAPSULE_PRIMARY: 'secret' },
    { FABRIC_DASHBOARD_CAPSULE_MODEL: 'secret' }, { VERCEL_ORG_ID: 'team_secret' },
  ]) {
    const rejected = run({ ...env, ...changes });
    assert.equal(rejected.status, 1);
    assert.doesNotMatch(rejected.stdout + rejected.stderr, /secret|header\./);
  }
  assert.deepEqual(times(home), before);

  // Real parser and peer book, no provider configuration in the environment.
  const daemon = spawn(binary, ['--json', 'serve', '--listen', '127.0.0.1:0', '--wire', 'tcp-tls'],
    { ...options, timeout: 15_000, stdio: ['ignore', 'pipe', 'ignore'] });
  const closed = once(daemon, 'close');
  try {
    const [line] = await once(daemon.stdout, 'data');
    assert.equal(JSON.parse(line).node?.node, JSON.parse(readFileSync(join(home, 'workers.json'))).authority);
  } finally {
    daemon.kill('SIGTERM');
    await closed;
  }
  const spare = join(home, 'replacement/node.key');
  chmodSync(spare, 0o644);
  assert.equal(run(env).status, 1);
  chmodSync(spare, 0o600);
  assert.equal(run(env).status, 0);
  for (const name of ['capsule-pool.toml', 'authority.toml', 'workers.json', 'primary/node.key']) {
    const file = join(home, name);
    const contents = readFileSync(file);
    writeFileSync(file, 'secret');
    const drift = run(env);
    assert.equal(drift.status, 1);
    assert.doesNotMatch(drift.stdout + drift.stderr, /secret/);
    writeFileSync(file, contents);
  }
  assert.equal(run(env).status, 0);
  elf[63] = 1;
  writeFileSync(linux, elf);
  assert.equal(run(env).status, 1);
  elf[63] = 0;
  writeFileSync(linux, elf);
  writeFileSync(join(home, 'peers'), '');
  assert.equal(run(env).status, 1);
});
