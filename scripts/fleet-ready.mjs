#!/usr/bin/env node
// One dedicated Capsule route. Only --setup writes state or starts local nodes.
import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { once } from 'node:events';
import {
  closeSync, constants, fstatSync, lstatSync, mkdirSync, openSync, readFileSync, realpathSync, writeFileSync,
} from 'node:fs';
import { basename, dirname, isAbsolute, join, resolve } from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { checkWorkerCredentials } from './capsule_vercel_auth.mjs';

const env = process.env;
const home = env.FABRIC_HOME;
const bundle = import.meta.dirname;
const binary = join(bundle, 'fabric');
const ttl = 600_000;
const ports = [17601, 17602];
const names = ['primary', 'replacement'];
let step = 'Use Node 22.19 or newer.';
function check(ok) {
  if (!ok) throw Error();
}

function owned(file, limit = 128 * 1024, mask = 0o077) {
  check(isAbsolute(file));
  const fd = openSync(file, constants.O_RDONLY | constants.O_NOFOLLOW | constants.O_NONBLOCK);
  try {
    const info = fstatSync(fd);
    check(info.isFile() && info.uid === process.getuid() && !(info.mode & mask)
      && info.size > 0 && info.size <= limit);
    return readFileSync(fd);
  } finally {
    closeSync(fd);
  }
}

function privateDir(dir) {
  const info = lstatSync(dir);
  check(info.isDirectory() && info.uid === process.getuid() && !(info.mode & 0o077));
}

function save(file, data) {
  writeFileSync(join(home, file), data, { flag: 'wx', mode: 0o600, flush: true });
}

const digest = bytes => createHash('sha256').update(bytes).digest('hex');
const key = dir => join(dir, 'node.key');
const io = { stdio: ['ignore', 'pipe', 'ignore'], timeout: 15_000 };

// Only called on newly created state, before writing any pool configuration.
// Fabric owns key generation and the peer book. Pass no operator credentials.
async function newNode(dir, workers = []) {
  const options = { cwd: home, env: { HOME: home, FABRIC_HOME: dir, PATH: '/usr/bin:/bin' } };
  const child = spawn(binary, ['--json', 'serve', '--listen', '127.0.0.1:0', '--wire', 'tcp-tls'],
    { ...options, stdio: io.stdio });
  const closed = once(child, 'close').catch(() => {});
  const timer = setTimeout(() => child.kill('SIGKILL'), 15_000);
  try {
    let text = '';
    for await (const part of child.stdout) {
      text += part;
      if (!text.includes('\n')) continue;
      const id = JSON.parse(text).node.node;
      check(/^fab1[a-z2-7]{51}[aq]$/.test(id));
      workers.forEach(({ id }, i) => execFileSync(binary,
        ['node', 'add', id, '127.0.0.1:' + ports[i]], { ...options, ...io }));
      return { id, sha256: digest(owned(key(dir), 4096)) };
    }
    throw Error();
  } finally {
    child.kill('SIGTERM');
    await closed;
    clearTimeout(timer);
  }
}

function artifacts(config) {
  step = 'Check the Capsule bridge, Sandbox SDK and installed actuator files.';
  for (const file of [config.capsuleBridgeEntry, config.sandboxSdkEntry,
    ...['worker', 'auth', 'transport', 'guest', 'stop_cadence', 'stop_webhook']
      .map(name => join(bundle, 'capsule_vercel_' + name + '.mjs'))]) {
    check(isAbsolute(file));
    const info = lstatSync(file);
    check(info.isFile() && info.size > 0 && !(info.mode & 0o022));
  }
  step = 'Check the Linux x86-64 Fabric executable, ownership and approved SHA-256.';
  const bytes = owned(config.linuxBinary, 160 * 1024 * 1024, 0o022);
  check(bytes.subarray(0, 6).equals(Buffer.from('7f454c460201', 'hex'))
    && bytes.readUInt16LE(18) === 62 && digest(bytes) === config.sha256);
}

function files(config, [authority, ...workers], forecast) {
  const [primary, replacement] = workers.map(worker => worker.id);
  const command = [process.execPath, join(bundle, 'capsule_vercel_worker.mjs'), join(home, 'workers.json')];
  const pool = [
    'command = ' + JSON.stringify(command), 'ttl_ms = ' + ttl, 'verified_provider_stop = true',
    '[routes]', primary + ' = "' + replacement + '"', '[overflow]',
    'primaries = ["' + primary + '"]', 'max_active_routes = 1', 'disk_bytes = 4294967296',
    'steady_wait_ms = 500',
    ...(forecast ? ['forecast_file = "forecast.json"'] : []), '',
  ];
  const slots = [authority.id, primary, replacement].map(id => id + ' = 1');
  return {
    'authority.toml': ['[runner_slots]', ...slots, ''].join('\n'),
    'capsule-pool.toml': pool.join('\n'),
    'workers.json': JSON.stringify({
      ...config, authority: authority.id, stateDirectory: join(home, 'adapter'),
      workers: Object.fromEntries(workers.map(({ id }, i) =>
        [id, { localPort: ports[i], keyFile: key(join(home, names[i])) }])),
    }, null, 2) + '\n',
  };
}

async function checkCredentials(config) {
  step = 'Check project OIDC or the owner-only CI assertion, audience and separate AI Gateway key.';
  const { federated } = await checkWorkerCredentials({ config, expiresAtMs: Date.now() + ttl, env });
  if (!federated) return;

  // Inspect the trusted local modules without passing credentials or calling an exchange.
  step = 'Install a Capsule bridge with renewable Vercel credentials and its matching Sandbox SDK.';
  const result = execFileSync(process.execPath, ['--input-type=module', '-e', `
    import { pathToFileURL } from 'node:url';
    const bridge = await import(pathToFileURL(process.argv[1]));
    const sdk = await import(pathToFileURL(process.argv[2]));
    if (['vercelWorkerPool', 'createVercelOidcProvider', 'vercelConnector'].every(
      name => typeof bridge[name] === 'function') && typeof sdk.Sandbox?.get === 'function') {
      process.stdout.write('ready');
    }
  `, config.capsuleBridgeEntry, config.sandboxSdkEntry], { ...io, cwd: bundle, env: {}, encoding: 'utf8' });
  check(result === 'ready');
}

// The bundle includes a pinned bridge and a verified guest. Operators
// building from source can still supply both paths and their own digest.
function setupConfig(account, project, model) {
  const entries = env.FABRIC_CAPSULE_ENTRIES ?? execFileSync(join(bundle, 'fleet-ready-bridge.sh'), [],
    { ...io, env: { PATH: dirname(process.execPath) + ':/usr/bin:/bin' }, encoding: 'utf8' });
  check((env.FABRIC_LINUX_BINARY === undefined) === (env.FABRIC_LINUX_SHA256 === undefined));
  return {
    ...JSON.parse(entries), account, project,
    linuxBinary: env.FABRIC_LINUX_BINARY ?? join(bundle, 'linux/fabric'),
    sha256: env.FABRIC_LINUX_SHA256 ?? owned(join(bundle, 'linux/fabric.sha256'), 128, 0o022).toString().trim(),
    codex: { model, version: env.FABRIC_CODEX_VERSION },
  };
}

async function run() {
  const [major, minor] = process.versions.node.split('.').map(Number);
  check(major > 22 || (major === 22 && minor >= 19));
  const args = process.argv.slice(2);
  const setup = args.includes('--setup');
  const verify = args.includes('--check');
  step = 'Usage: fleet-ready.mjs [--setup] [--check]';
  check(args.length === Number(setup) + Number(verify));
  step = 'Run in a trusted Git project root with a commit.';
  const git = (...args) => execFileSync('git', ['rev-parse', ...args],
    { ...io, env: { PATH: env.PATH, GIT_NO_LAZY_FETCH: '1' } }).toString().trim();
  check(git('--show-toplevel') === process.cwd() && git('--verify', 'HEAD^{commit}'));
  step = 'Use a dedicated absolute FABRIC_HOME outside the project.';
  check(isAbsolute(home) && home === resolve(home)
    && ![home, join(realpathSync(dirname(home)), basename(home))]
      .some(dir => dir === process.cwd() || dir.startsWith(process.cwd() + '/')));
  step = 'Set VERCEL_ORG_ID, VERCEL_PROJECT_ID and FABRIC_DASHBOARD_CAPSULE_MODEL.';
  const account = env.VERCEL_ORG_ID;
  const project = env.VERCEL_PROJECT_ID;
  const model = env.FABRIC_DASHBOARD_CAPSULE_MODEL;
  check(/^team_[A-Za-z0-9]+$/.test(account) && /^prj_[A-Za-z0-9]+$/.test(project)
    && model && /^[a-zA-Z0-9/_.][a-zA-Z0-9/_.-]{0,127}$/.test(model));

  step = 'Check FABRIC_HOME and its private route.json. Use --setup only for a new home.';
  if (!setup) privateDir(home);
  const route = setup ? null : JSON.parse(owned(join(home, 'route.json')));
  step = 'Set FABRIC_FORECAST=1 only for a forecast route, or leave it unset.';
  const forecast = setup ? env.FABRIC_FORECAST === '1' : route.forecast ?? false;
  check(typeof forecast === 'boolean' && (env.FABRIC_FORECAST === undefined ||
    (env.FABRIC_FORECAST === '1' && forecast)));
  step = 'Check the bundled bridge, Linux binary, digest and pinned Codex version.';
  const config = setup ? setupConfig(account, project, model) : route.config;
  check(isDeepStrictEqual(Object.keys(config).sort(),
    ['account', 'capsuleBridgeEntry', 'codex', 'linuxBinary', 'project', 'sandboxSdkEntry', 'sha256']));
  check(/^\d+\.\d+\.\d+$/.test(config.codex.version) && Object.keys(config.codex).length === 2);
  step = 'Selected team, project or model differs from the prepared route.';
  check(config.account === account && config.project === project && config.codex.model === model);
  artifacts(config);
  const dirs = [home, ...names.map(name => join(home, name))];
  if (setup) {
    if (verify) {
      step = 'Unset FABRIC_DASHBOARD_CAPSULE_PRIMARY before creating a new route.';
      check(env.FABRIC_DASHBOARD_CAPSULE_PRIMARY === undefined);
      // A bad token should not consume a fresh home. Check it again after pairing.
      await checkCredentials(config);
    }
    step = 'Setup requires a new FABRIC_HOME. Existing state is never replaced.';
    mkdirSync(home, { mode: 0o700 });
    step = 'Check the matching Fabric binary, local loopback and socket path length.';
    const workers = [];
    for (const dir of dirs.slice(1)) workers.push(await newNode(dir));
    const authority = await newNode(home, workers);
    const nodes = [authority, ...workers];
    step = 'Incomplete setup. Inspect the new home and retry with a fresh path.';
    mkdirSync(join(home, 'adapter'), { mode: 0o700 });
    const generated = { config, nodes, forecast };
    save('route.json', JSON.stringify(generated));
    for (const [name, data] of Object.entries(files(config, nodes, forecast))) save(name, data);
    if (verify) {
      const persisted = JSON.parse(owned(join(home, 'route.json')));
      check(isDeepStrictEqual(persisted, generated));
      await verifyRoute(dirs, persisted, workers[0].id);
    }
    console.log('Prepared an offline route. The authority is stopped.');
    console.log('export FABRIC_DASHBOARD_CAPSULE_PRIMARY=' + workers[0].id);
    return;
  }

  await verifyRoute(dirs, route, env.FABRIC_DASHBOARD_CAPSULE_PRIMARY);
}

async function verifyRoute(dirs, { config, nodes, forecast = false }, primary) {
  step = 'Check the private state directories, generated node keys and pinned primary.';
  check(nodes.length === 3 && new Set(nodes.map(node => node.id)).size === 3);
  privateDir(join(home, 'adapter'));
  dirs.forEach((dir, i) => {
    privateDir(dir);
    check(/^fab1[a-z2-7]{51}[aq]$/.test(nodes[i].id) && digest(owned(key(dir), 4096)) === nodes[i].sha256);
  });
  check(primary === nodes[1].id);
  step = 'Check both paired loopback peers, slots, pool and worker configuration for drift.';
  const peers = owned(join(home, 'peers')).toString().trim().split('\n');
  check(peers.length === 2 && nodes.slice(1).every(({ id }, i) =>
    peers.some(line => {
      const [peer, address, seen, ...rest] = line.split(' ');
      return peer === id && address === '127.0.0.1:' + ports[i]
        && /^(?:-|\d+)$/.test(seen) && rest.length === 0;
    })));
  for (const [name, data] of Object.entries(files(config, nodes, forecast))) {
    check(owned(join(home, name)).toString() === data);
  }
  await checkCredentials(config);
  console.log('Local configuration matches. OIDC claims are unverified. No provider or model was contacted.');
}

run().catch(() => {
  console.error('Capsule check failed. ' + step);
  process.exitCode = 1;
});
