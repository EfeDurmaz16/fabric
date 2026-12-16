import assert from 'node:assert/strict';
import { chmod, link, mkdtemp, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { checkWorkerCredentials, workerConnections } from './capsule_vercel_auth.mjs';

const config = { account: 'team_test', project: 'prj_test', codex: { model: 'test' } };
const now = Math.floor(Date.now() / 1000);
const expiresAtMs = Date.now() + 1_800_000;
const model = 'vck_test-model-key';
const jwt = claims => 'fixture.' + Buffer.from(JSON.stringify(claims)).toString('base64url') + '.signature';
const project = { owner: 'test', owner_id: config.account, project_id: config.project,
  aud: 'https://vercel.com/test', environment: 'development', exp: now + 3600 };
const ci = { iss: 'https://issuer.example', aud: 'worker', exp: now + 60 };
const check = (env, overrides) => checkWorkerCredentials({ config, expiresAtMs, env, ...overrides });

async function workload(t) {
  const root = await mkdtemp(join(tmpdir(), 'fabric-oidc-'));
  t.after(() => rm(root, { recursive: true, force: true }));
  const file = join(root, 'assertion');
  await writeFile(file, jwt(ci) + '\n', { mode: 0o600 });
  return { CAPSULE_VERCEL_OIDC_TOKEN_FILE: file, CAPSULE_VERCEL_OIDC_POLICY_ID: 'oidc_test',
    AI_GATEWAY_API_KEY: model };
}

test('legacy JWT enforces team, project, environment, audience and full lease coverage', async () => {
  const env = { VERCEL_OIDC_TOKEN: jwt(project) };
  assert.equal((await check(env)).modelToken, env.VERCEL_OIDC_TOKEN);
  assert.equal((await check({ ...env, AI_GATEWAY_API_KEY: model })).modelToken, model);
  for (const patch of [
    { owner_id: 'other' }, { project_id: 'other' }, { environment: 'preview' },
    { aud: undefined }, { aud: 'other' }, { exp: now + 1859 }, { nbf: now + 10 },
  ]) await assert.rejects(check({ VERCEL_OIDC_TOKEN: jwt({ ...project, ...patch }) }));
  const custom = jwt({ ...project, aud: 'custom' });
  assert.equal((await check({ VERCEL_OIDC_TOKEN: custom, CAPSULE_VERCEL_OIDC_AUDIENCE: 'custom' })).token, custom);
  await assert.rejects(check({ ...env, AI_GATEWAY_API_KEY: '' }));
  await assert.rejects(check({ ...env, CAPSULE_VERCEL_OIDC_POLICY_ID: 'policy' }));
});

test('CI requires a distinct model capability before provisioning, except for compute-only and drain', async t => {
  const env = await workload(t);
  for (const patch of [
    { VERCEL_OIDC_TOKEN: jwt(project) }, { CAPSULE_VERCEL_OIDC_POLICY_ID: '' },
    { CAPSULE_VERCEL_OIDC_AUDIENCE: 'other' }, { AI_GATEWAY_API_KEY: undefined },
    { AI_GATEWAY_API_KEY: jwt(ci) }, { AI_GATEWAY_API_KEY: 'header\ninjection' }, { VERCEL_TOKEN: model },
  ]) await assert.rejects(check({ ...env, ...patch }));
  const noKey = { ...env, AI_GATEWAY_API_KEY: undefined };
  for (const overrides of [{ privateGateway: true }, { drain: true }, { config: { ...config, codex: undefined } }]) {
    assert.equal((await check(noKey, overrides)).modelToken, undefined);
  }
});

test('each CI exchange rereads an owner-only assertion and rejects issuer or audience drift and expiry', async t => {
  const env = await workload(t);
  const file = env.CAPSULE_VERCEL_OIDC_TOKEN_FILE;
  const { subjectToken } = await check(env);
  await writeFile(file, jwt({ ...ci, exp: now + 120 }));
  assert.equal(await subjectToken(), jwt({ ...ci, exp: now + 120 }));
  for (const patch of [{ exp: now }, { iss: 'other' }, { aud: 'other' }, { nbf: now + 60 }]) {
    await writeFile(file, jwt({ ...ci, ...patch }));
    await assert.rejects(subjectToken());
  }
  await writeFile(file, jwt(ci));
  await symlink(file, file + '-link');
  await assert.rejects(check({ ...env, CAPSULE_VERCEL_OIDC_TOKEN_FILE: file + '-link' }));
  await link(file, file + '-hardlink');
  await assert.rejects(subjectToken());
  await rm(file + '-hardlink');
  await chmod(file, 0o644);
  await assert.rejects(subjectToken());
});

test('Capsule pool and standalone handles share renewals and cannot downgrade to legacy credentials', async t => {
  const auth = await check(await workload(t));
  assert.equal(auth.modelToken, model);
  assert.throws(() => workerConnections({}, config, auth), /renewable/);
  const invalidated = [];
  const values = ['compute-a', 'compute-b', model];
  const bridge = {
    createVercelOidcProvider({ teamId, policyId, subjectToken }) {
      assert.equal(teamId, config.account);
      assert.equal(policyId, 'oidc_test');
      assert.equal(subjectToken, auth.subjectToken);
      return {
        async get() { return values.shift(); },
        invalidate(value) { invalidated.push(value); },
      };
    },
    vercelConnector({ binding, credentialProvider }) {
      assert.deepEqual(binding, { account: config.account, project: config.project });
      return () => credentialProvider.get();
    },
  };
  const { options, connect } = workerConnections(bridge, config, auth);
  assert.equal(options.token, undefined);
  assert.equal(await options.credentialProvider.get(), 'compute-a');
  options.credentialProvider.invalidate('compute-a');
  assert.deepEqual(invalidated, ['compute-a']);
  assert.equal(await connect(), 'compute-b');
  await assert.rejects(connect(), /distinct/);
});
