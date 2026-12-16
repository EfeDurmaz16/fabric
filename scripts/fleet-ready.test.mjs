import assert from 'node:assert/strict';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import {
  chmodSync, copyFileSync, mkdtempSync, mkdirSync, readFileSync, readdirSync, rmSync,
  realpathSync, statSync, symlinkSync, writeFileSync,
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
  const linux = join(root, 'guest');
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
    owner: 'fixture', aud: 'https://vercel.com/fixture',
    owner_id: route.VERCEL_ORG_ID, project_id: route.VERCEL_PROJECT_ID,
    environment: 'development', exp: Math.floor(Date.now() / 1000) + 3600,
  };
  const token = body => 'header.' + Buffer.from(JSON.stringify(body)).toString('base64url') + '.secret';
  const env = { ...route, FABRIC_DASHBOARD_CAPSULE_PRIMARY: primary, VERCEL_OIDC_TOKEN: token(claims) };
  const before = times(home);
  assert.equal(run({ ...env, FABRIC_FORECAST: '1' }).status, 1);
  assert.doesNotMatch(readFileSync(join(home, 'capsule-pool.toml'), 'utf8'), /forecast_file/);
  assert.equal(run(env, '--setup').status, 1);
  const result = run(env);
  assert.equal(result.status, 0, result.stderr);
  assert.match(result.stdout, /claims are unverified/);
  for (const changes of [
    { VERCEL_OIDC_TOKEN: undefined }, { VERCEL_OIDC_TOKEN: token({ ...claims, exp: 1 }) },
    { VERCEL_OIDC_TOKEN: token({ ...claims, project_id: 'prj_secret' }) },
    { VERCEL_OIDC_TOKEN: token({ ...claims, aud: 'other' }) },
    { VERCEL_OIDC_TOKEN: 'secret.bad.secret' }, { FABRIC_DASHBOARD_CAPSULE_PRIMARY: 'secret' },
    { FABRIC_DASHBOARD_CAPSULE_MODEL: 'secret' }, { VERCEL_ORG_ID: 'team_secret' },
  ]) {
    const rejected = run({ ...env, ...changes });
    assert.equal(rejected.status, 1);
    assert.doesNotMatch(rejected.stdout + rejected.stderr, /secret|header\./);
  }
  const assertion = join(root, 'ci-secret');
  writeFileSync(assertion, token({
    iss: 'https://issuer.example', aud: 'ci', exp: Math.floor(Date.now() / 1000) + 120,
  }), { mode: 0o600 });
  const ci = {
    ...env, VERCEL_OIDC_TOKEN: undefined, CAPSULE_VERCEL_OIDC_TOKEN_FILE: assertion,
    CAPSULE_VERCEL_OIDC_POLICY_ID: 'policy_secret', CAPSULE_VERCEL_OIDC_AUDIENCE: 'ci',
    AI_GATEWAY_API_KEY: 'vck_secret-model-key',
  };
  const probe = `
    if (Object.keys(process.env).some(name => /VERCEL|GATEWAY|CAPSULE|FABRIC|HOME/.test(name))) throw Error();
    if (process.argv.some(arg => arg.includes('secret'))) throw Error();
    export function vercelWorkerPool() { throw Error(); }
    export function createVercelOidcProvider() { throw Error(); }
    export class Sandbox { static get() { throw Error(); } }
  `;
  writeFileSync(adapter, probe);
  const unsupported = run(ci);
  assert.equal(unsupported.status, 1);
  assert.match(unsupported.stderr, /renewable Vercel credentials/);
  writeFileSync(adapter, probe + 'export function vercelConnector() { throw Error(); }');
  const accepted = run(ci);
  assert.equal(accepted.status, 0, accepted.stderr);
  assert.match(accepted.stdout, /claims are unverified/);
  assert.doesNotMatch(accepted.stdout + accepted.stderr, /secret|header\./);
  for (const changes of [
    { VERCEL_OIDC_TOKEN: env.VERCEL_OIDC_TOKEN }, { AI_GATEWAY_API_KEY: undefined },
    { CAPSULE_VERCEL_OIDC_AUDIENCE: 'other' },
  ]) {
    const rejected = run({ ...ci, ...changes });
    assert.equal(rejected.status, 1);
    assert.doesNotMatch(rejected.stdout + rejected.stderr, /secret|header\./);
  }
  assert.deepEqual(times(home), before);
  const freshCI = { ...ci, FABRIC_HOME: join(root, 'ci'), FABRIC_DASHBOARD_CAPSULE_PRIMARY: undefined };
  const prepared = run(freshCI, '--setup', '--check');
  assert.equal(prepared.status, 0, prepared.stderr);
  assert.doesNotMatch(prepared.stdout + prepared.stderr, /secret|header\./);
  for (const file of ['route.json', 'workers.json', 'capsule-pool.toml', 'authority.toml']) {
    assert.doesNotMatch(readFileSync(join(freshCI.FABRIC_HOME, file), 'utf8'), /secret|header\./);
  }

  // A relocated bundle can prepare a separate, forecast-enabled route
  // without referring to a Capsule checkout or inheriting the caller's token.
  const bundled = { ...env, FABRIC_HOME: join(root, 'second'), FABRIC_FORECAST: '1',
    FABRIC_LINUX_BINARY: undefined, FABRIC_LINUX_SHA256: undefined, FABRIC_CAPSULE_ENTRIES: undefined };
  const resolver = join(root, 'fleet-ready-bridge.sh');
  copyFileSync(join(import.meta.dirname, 'fleet-ready-bridge.sh'), resolver);
  chmodSync(resolver, 0o755);
  const capsule = join(root, 'capsule');
  const sdk = join(capsule, 'node_modules/@vercel/sandbox');
  mkdirSync(sdk, { recursive: true });
  mkdirSync(join(capsule, 'dist'));
  const entry = join(capsule, 'dist/index.js');
  writeFileSync(entry, 'if (process.env.VERCEL_OIDC_TOKEN) throw Error(); export function vercelWorkerPool() {}');
  writeFileSync(join(capsule, 'package.json'), '{"type":"module"}');
  writeFileSync(join(sdk, 'package.json'), '{"type":"module","exports":"./index.js"}');
  writeFileSync(join(sdk, 'index.js'), 'export class Sandbox {}');
  mkdirSync(join(root, 'linux'));
  writeFileSync(join(root, 'linux/fabric'), elf);
  const hash = join(root, 'linux/fabric.sha256');
  writeFileSync(hash, route.FABRIC_LINUX_SHA256);
  writeFileSync(join(capsule, 'REVISION'), 'wrong');
  assert.equal(run(bundled, '--setup').status, 1);
  writeFileSync(join(capsule, 'REVISION'), '6c95e51a8f434219d1447bd18f819998999398d8');
  assert.equal(run({ ...bundled, FABRIC_LINUX_BINARY: linux }, '--setup').status, 1);
  assert.equal(run({ ...bundled, FABRIC_FORECAST: 'yes' }, '--setup').status, 1);
  assert.equal(run(bundled, '--setup', '--check').status, 1); // previous primary still pinned
  delete bundled.FABRIC_DASHBOARD_CAPSULE_PRIMARY;
  assert.equal(run(bundled, '--setup', '--setup').status, 1);
  for (const credential of [undefined, token({ ...claims, exp: 1 }), token({ ...claims, project_id: 'other' })]) {
    const rejected = run({ ...bundled, VERCEL_OIDC_TOKEN: credential }, '--setup', '--check');
    assert.equal(rejected.status, 1);
    assert.match(rejected.stderr, /OIDC/);
    assert.doesNotMatch(rejected.stdout + rejected.stderr, /secret|header\.|PRIMARY=/);
  }
  assert.ok(!readdirSync(root).includes('second'));
  const ready = run(bundled, '--setup', '--check');
  assert.equal(ready.status, 0, ready.stderr);
  assert.match(ready.stdout, /claims are unverified/);
  assert.doesNotMatch(ready.stdout + ready.stderr, /secret|header\./);
  for (const file of ['route.json', 'workers.json', 'capsule-pool.toml', 'authority.toml']) {
    assert.doesNotMatch(readFileSync(join(bundled.FABRIC_HOME, file), 'utf8'), /secret|header\./);
  }
  const pool = join(bundled.FABRIC_HOME, 'capsule-pool.toml');
  const contents = readFileSync(pool, 'utf8');
  assert.match(contents, /forecast_file = "forecast\.json"/);
  const installed = JSON.parse(readFileSync(join(bundled.FABRIC_HOME, 'workers.json')));
  assert.equal(installed.capsuleBridgeEntry, realpathSync(entry));
  assert.equal(installed.linuxBinary, realpathSync(join(root, 'linux/fabric')));
  bundled.FABRIC_DASHBOARD_CAPSULE_PRIMARY = ready.stdout.match(/PRIMARY=(fab1[a-z2-7]+)/)[1];
  const paired = times(bundled.FABRIC_HOME);
  const duplicate = run({ ...bundled, FABRIC_DASHBOARD_CAPSULE_PRIMARY: undefined }, '--setup', '--check');
  assert.equal(duplicate.status, 1);
  assert.match(duplicate.stderr, /Existing state/);
  const checked = run({ ...bundled, FABRIC_FORECAST: undefined }, '--check');
  assert.equal(checked.status, 0, checked.stderr);
  assert.deepEqual(times(bundled.FABRIC_HOME), paired);
  writeFileSync(pool, contents.replace('forecast.json', 'alternate.json'));
  assert.equal(run(bundled).status, 1);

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
