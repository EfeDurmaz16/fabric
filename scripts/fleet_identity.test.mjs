import assert from 'node:assert/strict';
import { execFileSync, spawn, spawnSync } from 'node:child_process';
import { createPublicKey, verify } from 'node:crypto';
import { once } from 'node:events';
import {
  chmodSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, statSync, writeFileSync,
} from 'node:fs';
import { join, resolve } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';

const script = join(import.meta.dirname, 'fleet_identity.mjs');
const issuer = 'https://issuer.example.invalid';
const authority = 'fab1' + 'a'.repeat(52);
const job = '0'.repeat(26);
const attempt = '1'.repeat(26);
const grant = { job, attempt, generation: 1, runner: authority, aud: 'artifact-store', scope: 'read:results', ttl: 90 };

function setup(t) {
  const root = realpathSync(mkdtempSync('/tmp/fi-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const dir = join(root, 'identity');
  const file = join(root, 'grant.json');
  function call(action, args = [], input = '', error) {
    const run = spawnSync(process.execPath, [script, action, dir, ...args], { encoding: 'utf8', input, timeout: 20000 });
    assert.equal(run.status, error ? 1 : 0, run.stderr);
    if (input) assert.ok(!(run.stderr + run.stdout).includes(input));
    if (error) {
      assert.equal(run.stdout, '');
      assert.match(run.stderr, new RegExp(error));
      return;
    }
    return JSON.parse(run.stdout);
  }
  let issued = 0;
  function mint() {
    const path = join(root, 'token' + issued++);
    const event = call('issue', [file, path]);
    const token = readFileSync(path, 'utf8').trim();
    assert.equal(statSync(path).mode & 0o777, 0o600);
    assert.ok(!JSON.stringify(event).includes(token));
    return { event, token };
  }
  const approve = value => writeFileSync(file, JSON.stringify(value), { mode: 0o600 });
  const consume = (token, reason) => call('consume', [file], token, reason);
  return { root, dir, file, call, mint, approve, consume };
}

function simulated(t) {
  const context = setup(t);
  const { root, call, approve } = context;
  const binary = join(root, 'fake-fabric');
  writeFileSync(binary, '#!/bin/sh\ncase "$1" in\nnode) cat owner;;\ninspect) cat report;;\n*) exit 1;;\nesac\n',
    { mode: 0o700 });
  const owner = value => writeFileSync(join(root, 'owner'), value);
  const report = changes => writeFileSync(join(root, 'report'), JSON.stringify({ inspection: {
    schema: 1, attempt, job: { job, generation: '1', state: 'active', tasks: [{ task: 't', state: 'open' }] },
    attempts: [{ attempt, generation: 1, task: 't', node: authority, status: 'running', ...changes }],
  } }));
  owner(authority);
  report();
  approve(grant);
  call('init', [issuer, binary, root, authority]);
  return { ...context, report, owner };
}

test('public JWKS verifies RS256, no policy widening, redemption is atomic across processes', async t => {
  const { call, mint, consume, approve, file, dir } = simulated(t);
  const { discovery, jwks } = call('metadata');
  assert.equal(discovery.issuer, issuer);
  assert.equal(discovery.jwks_uri, issuer + '/.well-known/jwks.json');
  const key = jwks.keys[0];
  assert.deepEqual(Object.keys(key).sort(), ['alg', 'e', 'kid', 'kty', 'n', 'use']);
  const { token, event } = mint();
  const [header, body, sig] = token.split('.');
  assert.deepEqual(JSON.parse(Buffer.from(header, 'base64url')), { alg: 'RS256', kid: key.kid, typ: 'JWT' });
  assert.ok(verify('sha256', Buffer.from(header + '.' + body),
    createPublicKey({ key, format: 'jwk' }), Buffer.from(sig, 'base64url')));
  assert.equal(event.job_sub, 'fabric:' + authority + ':job:' + job);
  assert.equal(event.sub, event.job_sub + ':attempt:' + attempt);
  consume(header + '.' + body + '.bad', 'invalid_signature');
  consume('A'.repeat(4096), 'invalid_token');
  consume('eyJhbGciOiJub25lIn0.' + body + '.aa', 'invalid_signature');
  for (const changes of [{ aud: 'other' }, { scope: 'write' }, { generation: 2 }, { job: attempt }]) {
    approve({ ...grant, ...changes });
    consume(token, 'wrong_grant');
  }
  approve(grant);
  const statuses = await Promise.all([1, 2].map(async () => {
    const proc = spawn(process.execPath, [script, 'consume', dir, file], { stdio: ['pipe', 'ignore', 'ignore'] });
    proc.stdin.end(token);
    return (await once(proc, 'close'))[0];
  }));
  assert.deepEqual(statuses.sort(), [0, 1]);
  consume(token, 'replayed');
  const rows = call('audit');
  assert.equal(rows.filter(row => row.action === 'consume').length, 1);
  assert.equal(rows.filter(row => row.reason === 'replayed').length, 2);
  assert.ok(!JSON.stringify(rows).includes(token));
});

test('rejects retired attempts, changed authority, forged status, unsafe policy and expiry', async t => {
  const { call, file, root, mint, consume, approve, owner, report } = simulated(t);
  const { token } = mint();
  for (const change of [{ generation: 2 }, { status: 'superseded' }, { status: 'unknown' },
    { status: 'granted' }, { status: 'succeeded' }, { ended_ms: 41 }, { node: 'other' }]) {
    report(change);
    consume(token, 'inactive_attempt');
    call('issue', [file, join(root, 'unissued')], '', 'inactive_attempt');
  }
  approve({ ...grant, status: 'running' });
  consume(token, 'invalid_grant');
  report();
  approve({ ...grant, ttl: 301 });
  call('issue', [file, join(root, 'unissued')], '', 'invalid_grant');
  approve(grant);
  owner('wrong');
  consume(token, 'wrong_authority');
  owner(authority);
  chmodSync(file, 0o644);
  consume(token, 'unsafe_permissions');
  chmodSync(file, 0o600);
  approve({ ...grant, ttl: 1 });
  const short = mint();
  await delay(1100);
  consume(short.token, 'outside_lifetime');
});

test('revocation survives process restarts, denial is audited, tampering fails closed', t => {
  const { call, mint, consume, root, dir, file } = simulated(t);
  const first = mint();
  call('revoke', ['jti', first.event.jti]);
  consume(first.token, 'revoked');
  const second = mint();
  call('revoke', ['attempt', attempt]);
  consume(second.token, 'revoked');
  call('issue', [file, join(root, 'unused')], '', 'revoked');
  call('revoke', ['job', job]);
  assert.equal(call('audit').filter(row => row.reason === 'revoked').length, 3);
  const db = new DatabaseSync(join(dir, 'audit.sqlite'));
  db.exec('DELETE FROM log WHERE seq=(SELECT max(seq) FROM log)');
  db.close();
  consume(first.token, 'audit_corrupt');
  call('audit', [], '', 'audit_corrupt');
});

const binary = process.env.FABRIC_IDENTITY_BIN;
test('live local Fabric daemon, scripted harness, completed job invalidates a fresh token',
  { skip: !binary, timeout: 60000 }, async t => {
    const { root, call, mint, consume, approve } = setup(t);
    const project = join(root, 'project');
    mkdirSync(project);
    const env = { PATH: root + ':/usr/bin:/bin', HOME: root, GIT_CONFIG_NOSYSTEM: '1', LC_ALL: 'C' };
    const run = (executable, ...args) => execFileSync(executable, args, {
      cwd: project, env, timeout: 10000, encoding: 'utf8',
    });
    const fabric = (...args) => JSON.parse(run(resolve(binary), ...args, '--json'));
    run('git', 'init', '-q');
    writeFileSync(join(project, 'hello.txt'), 'original\n');
    run('git', 'add', 'hello.txt');
    run('git', '-c', 'user.name=Fixture', '-c', 'user.email=test@example.invalid', 'commit', '-qm', 'fixture');
    // Reuse the project's offline Codex harness verbatim.
    const source = readFileSync(join(import.meta.dirname, 'zero-fleet-smoke.py'), 'utf8');
    writeFileSync(join(root, 'codex'), source.split("CODEX = r'''")[1].split("'''")[0], { mode: 0o700 });
    const init = fabric('init');
    assert.ok(init.started && init.pid > 1);
    const release = () => writeFileSync(join(root, 'release'), '');
    try {
      call('init', [issuer, resolve(binary), join(root, '.fabric'), init.node]);
      const batch = fabric('run', '--goal', 'first');
      const [job] = batch.jobs;
      let row;
      for (let i = 0; i < 150; i++) {
        row = fabric('inspect', job).inspection.attempts[0];
        if (row?.status === 'running') break;
        await delay(100);
      }
      assert.equal(row?.status, 'running');
      approve({ ...grant, job, attempt: row.attempt, generation: row.generation, runner: row.node });
      assert.equal(consume(mint().token).action, 'consume');
      const pending = mint();
      release();
      assert.equal(fabric('ps', batch.batch, '--watch').succeeded, 1);
      consume(pending.token, 'inactive_attempt');
    } finally {
      release();
      process.kill(init.pid, 'SIGTERM');
      await delay(300);
    }
  });
