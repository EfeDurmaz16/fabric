// Owner-only workload identity. Never expose this CLI, its keys or its policy
// files to the worker. Only an authenticated operator may approve a grant.
import { execFileSync } from 'node:child_process';
import {
  createHash, createHmac, createPrivateKey, createPublicKey, generateKeyPairSync,
  randomBytes, randomUUID, sign, verify,
} from 'node:crypto';
import { lstatSync, mkdirSync, readFileSync, readSync, realpathSync, writeFileSync } from 'node:fs';
import { isAbsolute, join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';

const id = /^[0-7][0-9A-HJKMNP-TV-Z]{25}$/;
const node = /^fab1[a-z2-7]{51}[aq]$/;
const uuid = /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/;
const now = () => Math.floor(Date.now() / 1000);
const encode = value => Buffer.from(JSON.stringify(value)).toString('base64url');
const hash = data => createHash('sha256').update(data).digest('base64url');
const save = (path, data) => writeFileSync(path, data, { flag: 'wx', mode: 0o600, flush: true });

class Denied extends Error {}
function check(ok, code = 'invalid_input') {
  if (!ok) throw new Denied(code);
}

function owned(path, directory = false) {
  const s = lstatSync(path);
  check((directory ? s.isDirectory() : s.isFile() && s.nlink === 1)
    && s.uid === process.getuid() && !(s.mode & 0o077), 'unsafe_permissions');
  return path;
}

// Only the fixed binary and daemon state from owner setup. Never use a cached
// inspection, the caller's PATH, or the surrounding project's environment.
function fabric(config, args) {
  try {
    return execFileSync(config.binary, args, {
      cwd: config.home, env: { FABRIC_HOME: config.home, HOME: config.home, PATH: '/usr/bin:/bin' },
      encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'], timeout: 5000, maxBuffer: 16 << 20,
    });
  } catch {
    throw new Denied('authority_unavailable');
  }
}

function pin(config) {
  check(fabric(config, ['node', 'id']).split('\n')[0] === config.authority, 'wrong_authority');
}

function active(config, grant) {
  pin(config);
  const { job, attempt, generation, runner } = grant;
  const { inspection: report } = JSON.parse(fabric(config, ['inspect', job, '--attempt', attempt, '--json']));
  const row = report?.attempts?.[0];
  check(report?.schema === 1 && report.attempt === attempt && report.attempts.length === 1
    && report.job.job === job && report.job.state === 'active'
    && report.job.generation === String(generation) && row.generation === generation
    && row.attempt === attempt && row.node === runner && row.status === 'running'
    && row.ended_ms === undefined && report.job.tasks.some(t => t.task === row.task && t.state === 'open'),
  'inactive_attempt');
}

function policy(file) {
  const value = JSON.parse(readFileSync(owned(file), 'utf8'));
  const { job, attempt, generation, runner, aud, scope, ttl } = value;
  check(Object.keys(value).length === 7 && [job, attempt, runner, aud, scope].every(x => typeof x === 'string')
    && id.test(job) && id.test(attempt) && node.test(runner)
    && Number.isSafeInteger(generation) && generation > 0
    && /^[A-Za-z0-9][A-Za-z0-9.:/_-]{0,199}$/.test(aud)
    && /^[a-z][a-z0-9._:-]{0,63}$/.test(scope)
    && Number.isInteger(ttl) && ttl >= 1 && ttl <= 300, 'invalid_grant');
  return { job, attempt, generation, runner, aud, scope, ttl };
}

function initialize(dir, [issuer, binary, home, authority]) {
  check(new URL(issuer).protocol === 'https:' && new URL(issuer).origin === issuer
    && node.test(authority) && isAbsolute(binary) && isAbsolute(home));
  const config = { issuer, binary: realpathSync(binary), home: realpathSync(home), authority };
  pin(config);
  mkdirSync(dir, { mode: 0o700 });
  const { privateKey } = generateKeyPairSync('rsa', { modulusLength: 3072 });
  save(join(dir, 'issuer.pem'), privateKey.export({ type: 'pkcs8', format: 'pem' }));
  save(join(dir, 'audit.key'), randomBytes(32));
  save(join(dir, 'config.json'), JSON.stringify(config));
  save(join(dir, 'audit.sqlite'), '');
}

function keys(dir) {
  const privateKey = createPrivateKey(readFileSync(owned(join(dir, 'issuer.pem'))));
  check(privateKey.asymmetricKeyType === 'rsa' && privateKey.asymmetricKeyDetails.modulusLength >= 3072);
  const publicKey = createPublicKey(privateKey);
  const kid = hash(publicKey.export({ format: 'der', type: 'spki' }));
  return { privateKey, publicKey, kid, header: encode({ alg: 'RS256', typ: 'JWT', kid }) };
}

function metadata({ issuer }, { publicKey, kid }) {
  return {
    discovery: {
      issuer, jwks_uri: issuer + '/.well-known/jwks.json',
      id_token_signing_alg_values_supported: ['RS256'], subject_types_supported: ['public'],
    },
    jwks: { keys: [{ ...publicKey.export({ format: 'jwk' }), alg: 'RS256', use: 'sig', kid }] },
  };
}

function identity({ issuer, authority }, grant) {
  const { job, attempt, generation, runner, aud, scope } = grant;
  const job_sub = 'fabric:' + authority + ':job:' + job;
  return { iss: issuer, sub: job_sub + ':attempt:' + attempt, job_sub,
    authority, job, attempt, generation, runner, aud, scope };
}

function unrevoked(events, claims) {
  check(!events.some(e => e.action === 'revoke' && claims[e.kind] === e.target), 'revoked');
}

function issue(config, key, events, grant) {
  const subject = identity(config, grant);
  unrevoked(events, subject);
  active(config, grant);
  const iat = now();
  const claims = { ...subject, iat, nbf: iat, exp: iat + grant.ttl, jti: randomUUID() };
  const body = key.header + '.' + encode(claims);
  const token = body + '.' + sign('sha256', Buffer.from(body), key.privateKey).toString('base64url');
  return { event: { action: 'issue', ...claims, digest: hash(token) }, token };
}

function credential() {
  const buffer = Buffer.alloc(4096);
  let n = 0;
  while (n < buffer.length) {
    const size = readSync(0, buffer, n, buffer.length - n);
    if (size === 0) return buffer.toString('utf8', 0, n).trim();
    n += size;
  }
  return '';
}

function consume(config, key, events, grant, token) {
  check(token.length < 4096 && /^[\w-]+\.[\w-]+\.[\w-]+$/.test(token), 'invalid_token');
  const [header, body, sig] = token.split('.');
  check(header === key.header && verify('sha256', Buffer.from(header + '.' + body),
    key.publicKey, Buffer.from(sig, 'base64url')), 'invalid_signature');
  const issued = events.find(e => e.action === 'issue' && e.digest === hash(token));
  check(issued, 'unregistered');
  const claims = JSON.parse(Buffer.from(body, 'base64url'));
  const { iat, nbf, exp, jti } = claims;
  check(Object.entries(identity(config, grant)).every(([k, v]) => claims[k] === v)
    && Number.isSafeInteger(iat) && iat === nbf && exp === iat + grant.ttl
    && uuid.test(jti) && jti === issued.jti, 'wrong_grant');
  unrevoked(events, claims);
  check(!events.some(e => e.action === 'consume' && e.jti === jti), 'replayed');
  active(config, grant);
  const at = now();
  check(nbf <= at && at < exp, 'outside_lifetime');
  return { event: { action: 'consume', ...claims } };
}

// The signed chain itself is the revocation and redemption journal. Replay it
// under the same exclusive writer transaction that records the decision.
function transact(dir, init, run) {
  const secret = readFileSync(owned(join(dir, 'audit.key')));
  check(secret.length === 32);
  const db = new DatabaseSync(owned(join(dir, 'audit.sqlite')));
  try {
    db.exec('PRAGMA busy_timeout=15000; PRAGMA synchronous=FULL; BEGIN IMMEDIATE');
    if (init) db.exec(`
      CREATE TABLE log (seq INTEGER PRIMARY KEY, body TEXT NOT NULL, mac TEXT NOT NULL) STRICT;
      CREATE TABLE head (id INTEGER PRIMARY KEY CHECK(id=1), seal TEXT NOT NULL) STRICT;
    `);
    const events = [];
    let previous = '';
    const mac = body => createHmac('sha256', secret).update(previous).update(body).digest('hex');
    const rows = db.prepare('SELECT * FROM log ORDER BY seq').all();
    for (const row of rows) {
      check(row.seq === events.length + 1 && row.mac === mac(row.body), 'audit_corrupt');
      previous = row.mac;
      events.push(JSON.parse(row.body));
    }
    const seal = digest => createHmac('sha256', secret).update('head:').update(digest).digest('hex');
    check(init || (events[0]?.action === 'init'
      && db.prepare('SELECT seal FROM head WHERE id=1').get()?.seal === seal(previous)), 'audit_corrupt');
    const result = run(events, rows);
    if (result.event) {
      const body = JSON.stringify({ at: now(), ...result.event });
      const digest = mac(body);
      db.prepare('INSERT INTO log(body, mac) VALUES (?, ?)').run(body, digest);
      db.prepare('INSERT OR REPLACE INTO head VALUES (1, ?)').run(seal(digest));
    }
    db.exec('COMMIT');
    return result;
  } finally {
    db.close();
  }
}

function main([action, dir, ...args]) {
  const counts = { init: 4, metadata: 0, issue: 2, consume: 1, revoke: 2, audit: 0 };
  check(dir && Object.hasOwn(counts, action) && args.length === counts[action], 'see_docs_fleet_identity');
  if (action === 'init') initialize(dir, args);
  owned(dir, true);
  const config = JSON.parse(readFileSync(owned(join(dir, 'config.json'))));
  // Read stdin before locking the journal. No credential on argv or stdout.
  const input = action === 'consume' ? credential() : undefined;
  const result = transact(dir, action === 'init', (events, rows) => {
    if (action === 'audit') return { output: rows.map(({ seq, mac }, i) => ({ seq, mac, ...events[i] })) };
    let grant;
    try {
      if (action === 'revoke') {
        const [kind, target] = args;
        check((kind === 'job' || kind === 'attempt') ? id.test(target) : kind === 'jti' && uuid.test(target));
        return { event: { action, kind, target } };
      }
      const key = keys(dir);
      const binding = hash(JSON.stringify([config, key.kid]));
      if (action === 'init') return { event: { action, binding, kid: key.kid, authority: config.authority } };
      check(events[0].binding === binding, 'issuer_changed');
      if (action === 'metadata') return { output: metadata(config, key) };
      grant = policy(args[0]);
      return action === 'issue' ? issue(config, key, events, grant) : consume(config, key, events, grant, input);
    } catch (error) {
      return { event: { action: 'deny', operation: action, job: grant?.job, attempt: grant?.attempt,
        reason: error instanceof Denied ? error.message : 'unavailable' } };
    }
  });
  if (result.event?.action === 'deny') throw new Denied(result.event.reason);
  if (result.token) save(args[1], result.token + '\n');
  console.log(JSON.stringify(result.output ?? result.event));
}

try {
  main(process.argv.slice(2));
} catch (error) {
  console.error(error instanceof Denied ? error.message : 'identity_unavailable');
  process.exitCode = 1;
}
