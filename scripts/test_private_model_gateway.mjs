import assert from 'node:assert/strict';
import { createHash, randomBytes } from 'node:crypto';
import { cp, lstat, mkdir, mkdtemp, readFile, rm, writeFile } from 'node:fs/promises';
import { once } from 'node:events';
import { createServer } from 'node:net';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { pathToFileURL } from 'node:url';

const scratch = await mkdtemp(path.join(tmpdir(), 'fabric-private-gateway-test.'));
const source = await readFile('scripts/capsule_vercel_worker.mjs', 'utf8');
const footer = source.indexOf('\nconst token = process.env.VERCEL_OIDC_TOKEN;');
assert.notEqual(footer, -1);
await cp('scripts', path.join(scratch, 'scripts'), { recursive: true });
const imported = path.join(scratch, 'scripts', 'actuator-test-loader.mjs');
await writeFile(imported, source.slice(0, footer)
  + '\nexport { attestModelGateway, denyEgressOnCreate, freezeRequest, gatewayPolicy, prepare, requestModelFence, settings };\n');
const bindings = await import(pathToFileURL(imported));
const { attestModelGateway, denyEgressOnCreate, freezeRequest, gatewayPolicy, prepare, requestModelFence, settings } = bindings;
const account = 'team_test';
const project = 'prj_test';
const origin = 'https://sb-test.vercel.run';
const authority = 'fab1' + 'a'.repeat(52);
const node = 'fab1' + 'b'.repeat(52);
const job = '0'.repeat(26);
const sha = buffer => createHash('sha256').update(buffer).digest('hex');
const bearer = randomBytes(32).toString('base64url');
const token = 'mock.' + Buffer.from(JSON.stringify({
  owner_id: account, project_id: project, owner: 'test', aud: 'https://vercel.com/test',
  environment: 'development', exp: Math.floor(Date.now() / 1000) + 4000,
})).toString('base64url') + '.signature';
const binary = Buffer.from('fixture-binary');
const makeConfig = (privateGateway = true) => ({
  account, project, authority,
  image: 'fixture@sha256:' + 'a'.repeat(64),
  stateDirectory: path.join(scratch, 'state'),
  linuxBinary: path.join(scratch, 'fabric'),
  sha256: sha(binary),
  codex: {
    model: 'openai/gpt-5.4-nano',
    executable: '/usr/local/bin/codex',
    ...(privateGateway ? { gatewayOrigin: origin } : {}),
  },
  workers: { [node]: {
    localPort: 8044, keyFile: path.join(scratch, 'node.key'),
    ...(privateGateway ? { codexGatewayBearerFile: path.join(scratch, 'model-bearer') } : {}),
  } },
});
const save = async (config, operation, env = { VERCEL_OIDC_TOKEN: token }) => {
  const file = path.join(scratch, operation + '.json');
  await writeFile(file, JSON.stringify(config), { mode: 0o600 });
  return settings([file, node, job, operation, String(Date.now() - 1), '120000'], env);
};

await writeFile(path.join(scratch, 'fabric'), binary, { mode: 0o600 });
await writeFile(path.join(scratch, 'node.key'), 'key fixture', { mode: 0o600 });
await writeFile(path.join(scratch, 'model-bearer'), bearer + '\n', { mode: 0o600 });

test('creates an exact nonpersistent sandbox with egress denied and preserves fetch options', async () => {
  const requests = [];
  const transport = (input, init) => { requests.push({ input, init }); return Promise.resolve({ ok: true }); };
  const direct = denyEgressOnCreate(transport, { account, project });
  const uri = 'https://api.vercel.com/v3/sandboxes?teamId=' + account;
  const options = {
    method: 'POST', signal: new AbortController().signal,
    body: JSON.stringify({ projectId: project, persistent: false, name: 'test' }),
    headers: { 'content-length': '5', 'content-type': 'application/json' },
  };
  await direct(uri, options);
  assert.equal(requests[0].init.signal, options.signal);
  assert.equal(requests[0].init.headers.get('content-length'), null);
  assert.deepEqual(JSON.parse(requests[0].init.body), {
    projectId: project, persistent: false, name: 'test', networkPolicy: { mode: 'deny-all' },
  });
  assert.throws(() => direct(uri + 'bad', options), /scoped Vercel create/);
  assert.throws(() => direct(uri, {
    ...options, body: JSON.stringify({ projectId: project, persistent: true }),
  }), /nonpersistent/);
  assert.throws(() => direct('https://api.vercel.com/v4/sandboxes?teamId=' + account, options),
    /scoped Vercel create/);
  assert.equal(requests.length, 1);
  const read = { method: 'GET', signal: options.signal };
  await direct(uri, read);
  assert.equal(requests[1].init, read);
});

function fakeSandbox(spec, firewallFailure = false) {
  const policies = [];
  const uploads = [];
  const commands = [];
  return {
    policies, uploads, commands,
    async readFileToBuffer() { return null; },
    async updateNetworkPolicy(policy) {
      policies.push(policy);
      if (firewallFailure && policy !== 'deny-all') throw new Error(JSON.stringify(policy));
    },
    async writeFiles(files) { uploads.push(...files); },
    async runCommand({ args, env, detached }) {
      commands.push({ args, env, detached });
      const command = args.slice(4);
      let stdout = '';
      if (command.includes('fabric-worker-verify')) stdout = spec.config.sha256 + ' fixture';
      if (String(command[2]).includes('/proc/self/status')) {
        stdout = 'CapInh:\t0\nCapPrm:\t0\nCapEff:\t0\nCapBnd:\t0\nCapAmb:\t0\nNoNewPrivs:\t1\n';
      }
      if (command.includes('--json') && command.includes('id')) stdout = JSON.stringify({ node: { node } });
      return { exitCode: 0, stdout: async () => stdout };
    },
  };
}

test('gated startup keeps install closed and sends only scoped capability to the firewall', async () => {
  const spec = await save(makeConfig(), 'gated');
  const sandbox = fakeSandbox(spec);
  await prepare(spec, sandbox);
  assert.deepEqual(sandbox.policies, [
    'deny-all', gatewayPolicy(bearer, 'sb-test.vercel.run'),
  ]);
  const policy = sandbox.policies[1].allow;
  assert.deepEqual(Object.keys(policy), ['sb-test.vercel.run']);
  assert.deepEqual(policy['sb-test.vercel.run'].map(rule => rule.match), [
    { method: ['GET'], path: { exact: '/codex/v1/models' } },
    { method: ['POST'], path: { exact: '/codex/v1/responses' } },
    undefined,
  ]);
  assert.equal(policy['sb-test.vercel.run'][2].response.statusCode, 403);
  assert.doesNotMatch(JSON.stringify(policy), new RegExp(token));
  for (const file of sandbox.uploads) assert.ok(!file.content.includes(bearer));
  for (const command of sandbox.commands) {
    assert.ok(!command.args.includes('npm'));
    assert.ok(!JSON.stringify(command).includes(bearer));
  }
  const codex = sandbox.uploads.find(file => file.path.endsWith('/.codex/config.toml'));
  assert.match(codex.content.toString(), /base_url="https:\/\/sb-test\.vercel\.run\/codex\/v1"/);
  await assert.rejects(() => prepare(spec, fakeSandbox(spec, true)), {
    message: 'Private model gateway firewall setup failed',
  });
});

test('direct gateway remains the default and invalid gate settings fail closed', async () => {
  const spec = await save(makeConfig(false), 'default');
  const sandbox = fakeSandbox(spec);
  await prepare(spec, sandbox);
  assert.deepEqual(sandbox.policies, ['deny-all', gatewayPolicy(token)]);
  const invalidCases = [
    c => { c.codex.gatewayOrigin = 'https://ai-gateway.vercel.sh'; },
    c => { c.codex.gatewayOrigin = origin + '/elsewhere'; },
    c => { c.codex.gatewayOrigin = 'http://sb-test.vercel.run'; },
    c => { c.codex.gatewayOrigin = origin + ':443'; },
    c => { c.bootstrapHosts = ['registry.npmjs.org']; },
    c => { delete c.codex.executable; c.codex.version = '0.172.0'; },
    c => { c.image = 'unpinned:latest'; },
    c => { delete c.workers[node].codexGatewayBearerFile; },
  ];
  for (const [i, modify] of invalidCases.entries()) {
    const invalid = makeConfig();
    modify(invalid);
    await assert.rejects(() => save(invalid, 'invalid-' + i));
  }
});

test('only the separate model credential reaches direct egress, including on federated leases', async () => {
  const key = 'vck_fixture-model-key';
  const file = path.join(scratch, 'ci-token');
  const subject = 'ci.' + Buffer.from(JSON.stringify({
    iss: 'https://issuer.example', aud: 'workers', exp: Math.floor(Date.now() / 1000) + 60,
  })).toString('base64url') + '.signature';
  await writeFile(file, subject, { mode: 0o600 });
  const ci = { CAPSULE_VERCEL_OIDC_TOKEN_FILE: file };
  await assert.rejects(save(makeConfig(false), 'missing', ci), /separate AI Gateway/);
  for (const [operation, env] of [['separate', { VERCEL_OIDC_TOKEN: token }], ['ci', ci]]) {
    const spec = await save(makeConfig(false), operation, { ...env, AI_GATEWAY_API_KEY: key });
    const sandbox = fakeSandbox(spec);
    await freezeRequest(spec);
    await prepare(spec, sandbox);
    assert.deepEqual(sandbox.policies, ['deny-all', gatewayPolicy(key)]);
    const record = await readFile(path.join(spec.stateDirectory, sha(operation) + '.request.json'), 'utf8');
    for (const secret of [token, subject, key]) {
      assert.ok(!record.includes(secret));
      assert.ok(sandbox.uploads.every(upload => !upload.content.includes(secret)));
      assert.ok(!JSON.stringify(sandbox.commands).includes(secret));
    }
    await assert.rejects(freezeRequest({ ...spec, auth: { token, modelToken: token } }), /configuration changed/);
    await freezeRequest({ ...spec, auth: { token }, drain: true });
    await assert.rejects(prepare(spec, fakeSandbox(spec, true)), { message: 'Worker firewall setup failed' });
  }
  const gated = await save(makeConfig(), 'ci-private', ci);
  const sandbox = fakeSandbox(gated);
  await prepare(gated, sandbox);
  assert.deepEqual(sandbox.policies, ['deny-all', gatewayPolicy(bearer, 'sb-test.vercel.run')]);
});

test('only a fresh exact-session restricted policy can create the private marker', async () => {
  const dir = path.join(scratch, 'capsule-pool.leases');
  await mkdir(dir, { mode: 0o700 });
  const socket = path.join(scratch, 'model.sock');
  const spec = await save(makeConfig(), 'attested');
  const marker = path.join(dir, node + '.attested.model-gateway-only');
  const policy = gatewayPolicy(bearer, 'sb-test.vercel.run');
  const sandbox = (sessionId, networkPolicy) => ({
    status: 'running', persistent: false, currentSession: () => ({ sessionId, networkPolicy }),
  });

  for (const fake of [
    sandbox('wrong', policy),
    sandbox('expected', 'allow-all'),
    sandbox('expected', { allow: ['sb-test.vercel.run', 'ai-gateway.vercel.sh'] }),
    sandbox('expected', { allow: ['sb-test.vercel.run'], subnets: { allow: ['192.0.2.0/24'] } }),
  ]) {
    await assert.rejects(() => attestModelGateway(spec, async () => fake, 'expected', socket));
    await assert.rejects(() => lstat(marker), { code: 'ENOENT' });
  }

  const checked = sandbox('expected', policy);
  await attestModelGateway(spec, async () => checked, 'expected', socket);
  const stat = await lstat(marker);
  assert.ok(stat.isFile());
  assert.equal(stat.mode & 0o777, 0o600);
  assert.equal(await readFile(marker, 'utf8'), job + '\n');
});

test('relay wake sends the scoped request with an authenticated-disconnect guard', async () => {
  const ipc = path.join(scratch, 'relay.sock');
  const requests = [];
  const server = createServer({ allowHalfOpen: true }, stream => {
    let input = '';
    stream.setEncoding('utf8');
    stream.on('data', part => {
      input += part;
      if (input.endsWith('\n')) {
        requests.push(JSON.parse(input));
        stream.end('{"ok":true}\n');
      }
    });
  });
  server.listen(ipc);
  await once(server, 'listening');
  try {
    const spec = await save(makeConfig(), 'actor-ipc');
    assert.equal(await requestModelFence(spec, ipc), true);
    assert.deepEqual(requests, [{
      op: 'model_gate_fence', job, operation: 'actor-ipc', node, require_disconnected: true,
    }]);
    assert.equal(await requestModelFence(spec, ipc + '.missing'), false);
  } finally {
    await new Promise(resolve => server.close(resolve));
  }
});

test.after(() => rm(scratch, { recursive: true, force: true }));
