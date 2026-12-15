import { AsyncLocalStorage } from 'node:async_hooks';
import { createHash } from 'node:crypto';
import { lstat, mkdir, readFile, rename, writeFile } from 'node:fs/promises';
import { createConnection } from 'node:net';
import path from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';
import {
  boundedStopRead, reserveStopWatch, stopReadRequestInit, stopWatchCadence, waitForStopObservation,
} from './capsule_vercel_stop_cadence.mjs';
import { privateStopInbox, watchStop } from './capsule_vercel_stop_webhook.mjs';
import { checkWorkerCredentials, privateFile, workerConnections } from './capsule_vercel_auth.mjs';
import { openBridge } from './capsule_vercel_transport.mjs';

const ROOT = '/vercel/sandbox/fabric-worker';
const BINARY = ROOT + '/fabric';
const STATE = ROOT + '/runner-state';
const HOME = ROOT + '/runner-home';
const RELAY = ROOT + '/relay.mjs';
const PORT = 7777;
const GATEWAY = 'ai-gateway.vercel.sh';
const VERIFIED_PROVIDER_STOP_EXIT = 42;
// A strict stop observation can include a Capsule GET and a separate SDK GET.
const STOP_OBSERVATION_TIMEOUT_MS = 1200;
const NO_PRIVS = ['--no-new-privs', '--bounding-set=-all', '--inh-caps=-all', '--ambient-caps=-all'];
const NODE_ID = /^fab1[a-z2-7]{52}$/;
const sha = buffer => createHash('sha256').update(buffer).digest('hex');
const ENV = {
  FABRIC_ACTUATOR_ROOT: ROOT, FABRIC_HOME: STATE, HOME,
  PATH: ROOT + '/bin:/usr/local/bin:/usr/bin:/bin',
};

function requireValue(condition, message) {
  if (!condition) throw new Error(message);
}

function localPath(value) {
  requireValue(typeof value === 'string' && path.isAbsolute(value), 'An absolute operator file path is required');
  return value;
}

function guestRelative(value) {
  return typeof value === 'string' && /^[A-Za-z0-9_.-]+(?:\/[A-Za-z0-9_.-]+)*$/.test(value)
    && !value.split('/').some(part => part === '.' || part === '..');
}

function allowedHosts(hosts) {
  requireValue(Array.isArray(hosts) && hosts.length <= 32 && hosts.every(host =>
    typeof host === 'string' && /^(?:[A-Za-z0-9-]+\.)+[A-Za-z0-9-]+$/.test(host)),
    'Invalid bootstrap host allowlist');
  return hosts;
}

async function privateModelGateway(codex, worker, image, bootstrapHosts) {
  const origin = codex?.gatewayOrigin;
  const bearerFile = worker.codexGatewayBearerFile;
  if (origin === undefined && bearerFile === undefined) return null;
  requireValue(typeof origin === 'string'
    && /^https:\/\/[a-z0-9-]+(?:\.[a-z0-9-]+)*\.[a-z][a-z0-9-]*\/?$/.test(origin)
    && typeof codex?.executable === 'string' && codex.executable.startsWith('/usr/local/bin/')
    && typeof image === 'string' && /@sha256:[a-f0-9]{64}$/.test(image)
    && bootstrapHosts.length === 0,
  'Private model gateway needs a pinned HTTPS host and a digest-pinned image with Codex preinstalled');
  const endpoint = new URL(origin);
  requireValue(endpoint.hostname !== GATEWAY, 'Private model gateway must be separate from AI Gateway');
  const bearer = (await privateFile(bearerFile, 44, 0o077)).toString('utf8').replace(/\n$/, '');
  requireValue(/^[A-Za-z0-9_-]{43}$/.test(bearer)
    && Buffer.from(bearer, 'base64url').toString('base64url') === bearer,
  'Invalid private model gateway capability');
  return { origin: endpoint.origin, host: endpoint.hostname, bearer };
}

// The pinned worker pool exposes its scoped fetch, but not Sandbox
// networkPolicy. Fail closed if its create request changes shape.
function denyEgressOnCreate(transport, config) {
  return (input, init) => {
    const method = init?.method ?? (input instanceof Request ? input.method : 'GET');
    if (method !== 'POST') return transport(input, init);
    const url = new URL(input instanceof Request ? input.url : input);
    requireValue(url.origin === 'https://api.vercel.com' && url.pathname === '/v3/sandboxes'
      && url.searchParams.get('teamId') === config.account && typeof init?.body === 'string',
    'Private model gateway requires the scoped Vercel create request');
    const body = JSON.parse(init.body);
    requireValue(body?.projectId === config.project && body.persistent === false,
      'Private model gateway requires a scoped nonpersistent sandbox');
    const headers = new Headers(init.headers);
    headers.delete('content-length');
    return transport(input, { ...init, headers,
      body: JSON.stringify({ ...body, networkPolicy: { mode: 'deny-all' } }) });
  };
}

async function settings([filename, node, job, operation, at, ttl, ...extra], env = process.env) {
  requireValue(!extra.length && NODE_ID.test(node) && /^[0-9A-Z]{26}$/.test(job)
    && /^[A-Za-z0-9_.:-]{1,256}$/.test(operation) && /^\d{1,16}$/.test(at) && /^\d{1,8}$/.test(ttl),
    'Usage: node scripts/capsule_vercel_worker.mjs CONFIG NODE JOB OPERATION REQUESTED_AT_MS TTL_MS');
  const config = JSON.parse((await privateFile(filename, 128 * 1024)).toString('utf8'));
  const worker = config.workers?.[node];
  const requestedAtMs = Number(at);
  const ttlMs = Number(ttl);
  const expiresAtMs = requestedAtMs + ttlMs;
  requireValue(Number.isSafeInteger(expiresAtMs) && requestedAtMs > 0 && requestedAtMs <= Date.now()
    && ttlMs >= 120_000 && ttlMs <= 2_700_000, 'Invalid or unsupported worker lease period (2 to 45 minutes)');
  requireValue(worker && Number.isInteger(worker.localPort) && worker.localPort >= 1024
    && worker.localPort <= 65535 && NODE_ID.test(config.authority) && node !== config.authority,
    'Worker node, authority or loopback port is not configured');
  requireValue(typeof config.account === 'string' && /^team_[A-Za-z0-9]+$/.test(config.account)
    && typeof config.project === 'string' && /^prj_[A-Za-z0-9]+$/.test(config.project), 'Vercel scope is not configured');
  const stateDirectory = localPath(config.stateDirectory);
  await mkdir(stateDirectory, { recursive: true, mode: 0o700 });
  const directory = await lstat(stateDirectory);
  requireValue(directory.isDirectory() && directory.uid === process.getuid() && !(directory.mode & 0o077),
    'State directory must be private and operator-owned');

  const stopInbox = config.stopInbox === undefined ? null : await privateStopInbox(localPath(config.stopInbox));
  const binary = await privateFile(config.linuxBinary, 160 * 1024 * 1024);
  requireValue(typeof config.sha256 === 'string' && /^[a-f0-9]{64}$/.test(config.sha256) && sha(binary) === config.sha256,
    'Fabric Linux binary digest does not match');
  const fabricExecutable = config.preinstalledFabric ?? BINARY;
  requireValue(fabricExecutable === BINARY || (
    typeof fabricExecutable === 'string' && fabricExecutable.startsWith('/usr/local/bin/')
    && guestRelative(fabricExecutable.slice(1))
    && typeof config.image === 'string' && /@sha256:[a-f0-9]{64}$/.test(config.image)
  ), 'Preinstalled Fabric requires a digest-pinned image and a path under /usr/local/bin');
  const key = await privateFile(worker.keyFile, 4096, 0o077);
  const codex = config.codex;
  if (codex) {
    requireValue(typeof codex.model === 'string' && /^[A-Za-z0-9/_.-]{1,160}$/.test(codex.model)
      && (codex.executable ? typeof codex.executable === 'string' && codex.executable.startsWith('/')
        && guestRelative(codex.executable.slice(1)) : typeof codex.version === 'string' && /^\d+\.\d+\.\d+$/.test(codex.version)),
      'Invalid pinned Codex or model configuration');
  }
  const bootstrap = worker.bootstrap;
  const files = [];
  if (bootstrap) {
    requireValue(typeof bootstrap.cmd === 'string' && bootstrap.cmd.length > 0 && bootstrap.cmd.length <= 256
      && !bootstrap.cmd.startsWith('-') && !bootstrap.cmd.includes('\0')
      && Array.isArray(bootstrap.args) && bootstrap.args.length <= 32
      && bootstrap.args.every(value => typeof value === 'string' && value.length <= 8192 && !value.includes('\0')),
      'Invalid operator bootstrap command');
    for (const [name, source] of Object.entries(bootstrap.files ?? {})) {
      requireValue(files.length < 16 && guestRelative(name) && name.startsWith('bootstrap/'),
        'Bootstrap uploads must be confined to the guest bootstrap directory');
      const bytes = await privateFile(source, 512 * 1024);
      files.push({ path: ROOT + '/' + name, content: bytes });
    }
  }

  const request = {
    sandbox: { idempotencyKey: operation, ...(config.image ? { image: config.image } : {}) }, requestedAtMs, ttlMs,
  };
  const bootstrapHosts = allowedHosts(config.bootstrapHosts ?? []);
  const modelGateway = await privateModelGateway(codex, worker, config.image, bootstrapHosts);
  const drain = env.FABRIC_CAPSULE_DRAIN === '1';
  const auth = await checkWorkerCredentials({
    config, expiresAtMs, env, privateGateway: Boolean(modelGateway), drain,
  });
  const fingerprint = sha(JSON.stringify({
    request, node, job, authority: config.authority, sha: config.sha256, ...(fabricExecutable !== BINARY ? { fabricExecutable } : {}), keySha: sha(key), localPort: worker.localPort,
    account: config.account, project: config.project, codex, bootstrapHosts,
    ...(modelGateway ? { modelGatewayBearerSha: sha(modelGateway.bearer) } : {}),
    bootstrap: bootstrap ? {
      cmd: bootstrap.cmd, args: bootstrap.args, files: files.map(file => [file.path, sha(file.content)]),
    } : null,
  }));
  return { config, worker, node, job, operation, expiresAtMs, request, stateDirectory, stopInbox, binary, fabricExecutable, key, codex, files, bootstrapHosts, fingerprint, modelGateway, auth, drain };
}

async function freezeRequest(spec) {
  const filename = path.join(spec.stateDirectory, sha(spec.operation) + '.request.json');
  // Preserve existing legacy records. A restarted worker must not silently
  // replace an independent model key with a compute token.
  const authMode = spec.auth.federated ? 'federated'
    : spec.auth.modelToken && spec.auth.modelToken !== spec.auth.token ? 'separate' : undefined;
  const record = mode => JSON.stringify({ request: spec.request, fingerprint: spec.fingerprint, authMode: mode }) + '\n';
  const sentinel = record(authMode);
  try {
    await writeFile(filename, sentinel, { flag: 'wx', mode: 0o600, flush: true });
  } catch (error) {
    if (error.code !== 'EEXIST') throw error;
    const saved = await privateFile(filename, 16 * 1024, 0o077);
    const allowed = spec.drain ? [undefined, 'separate', 'federated'] : [authMode];
    requireValue(allowed.some(mode => saved.toString('utf8') === record(mode)), 'Lease configuration changed under an existing operation');
  }
}

function guestRunner(sandbox, fabricExecutable) {
  async function run(cmd, args = [], { detached = false, env = ENV } = {}) {
    const result = await sandbox.runCommand({ cmd: 'setpriv', args: [...NO_PRIVS, cmd, ...args], env, detached });
    if (detached) return result;
    requireValue(result.exitCode === 0, 'Worker command failed (' + path.basename(cmd) + ', exit ' + result.exitCode + ')');
    return result.stdout();
  }
  return {
    run,
    async identity() {
      const info = JSON.parse(await run(fabricExecutable, ['--json', 'node', 'id']));
      return info.node.node;
    },
  };
}

function gatewayPolicy(token, host = GATEWAY) {
  return { allow: { [host]: [
    ...[['GET', '/codex/v1/models'], ['POST', '/codex/v1/responses']].map(([method, endpoint]) => ({
      match: { method: [method], path: { exact: endpoint } },
      transform: [{ headers: { Authorization: 'Bearer ' + token, Host: host } }],
    })),
    { response: { statusCode: 403 } },
  ] } };
}

async function setRuntimeNetworkPolicy(sandbox, policy, privateGateway) {
  try {
    await sandbox.updateNetworkPolicy(policy);
  } catch {
    // Provider errors can contain the rejected request body.
    if (privateGateway) throw new Error('Private model gateway firewall setup failed');
    throw new Error('Worker firewall setup failed');
  }
}

async function attestModelGateway(spec, getSandbox, sessionId, socketPath) {
  if (!socketPath) return false;
  requireValue(typeof sessionId === 'string' && sessionId.length > 0,
    'Private model gateway requires an exact provider session');
  let checked;
  try { checked = await getSandbox(); }
  catch { throw new Error('Private model gateway firewall readback failed'); }
  const session = checked.currentSession();
  requireValue(checked.status === 'running' && !checked.persistent
    && session.sessionId === sessionId, 'Private model gateway session changed');
  // The SDK redacts injection values and may represent the result as a
  // domain list or keyed rules. Check effective allowlisted destinations.
  const observed = session.networkPolicy;
  const allow = observed?.allow;
  const actual = Array.isArray(allow) ? allow : Object.keys(allow ?? {});
  const expected = [spec.modelGateway.host, ...(spec.reverse ? [spec.reverse.host] : [])];
  requireValue(!observed?.subnets?.allow?.length && actual.length === expected.length
    && expected.every(host => actual.includes(host)),
  'Private model gateway firewall readback did not match');

  const directory = path.join(path.dirname(localPath(socketPath)), 'capsule-pool.leases');
  const stat = await lstat(directory);
  requireValue(stat.isDirectory() && stat.uid === process.getuid() && !(stat.mode & 0o022),
    'Model gateway proof directory must be operator-owned');
  const marker = path.join(directory, spec.node + '.' + spec.operation + '.model-gateway-only');
  const temporary = marker + '.' + process.pid + '.tmp';
  await writeFile(temporary, spec.job + '\n', { mode: 0o600, flag: 'wx', flush: true });
  await rename(temporary, marker);
  return true;
}

function requestModelFence(spec, socketPath) {
  return new Promise(resolve => {
    const socket = createConnection({ path: socketPath });
    let received = '';
    const deadline = setTimeout(() => finish(false), 250);
    const finish = ok => {
      clearTimeout(deadline);
      socket.destroy();
      resolve(ok);
    };
    socket.setEncoding('utf8');
    socket.once('connect', () => socket.end(JSON.stringify({
      op: 'model_gate_fence', job: spec.job, operation: spec.operation, node: spec.node,
      require_disconnected: true,
    }) + '\n'));
    socket.once('error', () => finish(false));
    socket.once('close', () => finish(false));
    socket.on('data', part => {
      received += part;
      if (received.length > 128) return finish(false);
      if (!received.endsWith('\n')) return;
      try { finish(JSON.parse(received).ok === true); }
      catch { finish(false); }
    });
  });
}

function modelFenceRelayWake(spec, socketPath, isReady) {
  if (!spec.modelGateway || !socketPath || process.env.FABRIC_CAPSULE_MODEL_GATE_RELAY_WAKE !== '1') return null;
  let requested = false;
  return () => {
    if (requested || !isReady()) return;
    requested = true;
    // A single SDK relay can close before the authenticated native session
    // monitor runs. Retry once and let Rust recheck disconnection on both.
    void (async () => {
      if (await requestModelFence(spec, socketPath) || !isReady()) return;
      await sleep(40);
      if (isReady()) await requestModelFence(spec, socketPath);
    })().catch(() => {});
  };
}

async function prepare(spec, sandbox) {
  const runner = guestRunner(sandbox, spec.fabricExecutable);
  const phases = {};
  const measure = async (name, action) => {
    const start = performance.now();
    const value = await action();
    phases[name] = Math.round(performance.now() - start);
    return value;
  };
  const marker = await sandbox.readFileToBuffer({ path: ROOT + '/configured.sha256' }).catch(error => {
    if (error.response?.status === 404) return null;
    throw error;
  });
  if (marker) {
    requireValue(marker.toString('utf8') === spec.fingerprint, 'Runtime configuration changed under an existing lease');
  } else {
    if (spec.modelGateway) {
      await sandbox.updateNetworkPolicy('deny-all');
      await runner.run('test', ['-x', spec.codex.executable]);
    } else {
      const hosts = [...new Set([...spec.bootstrapHosts,
        ...(spec.codex && !spec.codex.executable ? ['registry.npmjs.org'] : [])])];
      await sandbox.updateNetworkPolicy(hosts.length ? { allow: hosts } : 'deny-all');
    }
    await runner.run('mkdir', ['-p', ROOT + '/bin', STATE, HOME + '/.codex',
      ...spec.files.map(file => path.posix.dirname(file.path))]);
    const content = await readFile(new URL('./capsule_vercel_guest.mjs', import.meta.url));
    const files = [
      ...(spec.fabricExecutable === BINARY ? [{ path: BINARY, content: spec.binary }] : []),
      { path: RELAY, content },
      { path: STATE + '/node.key', content: spec.key },
      ...spec.files,
    ];
    if (spec.codex) {
      const executable = spec.codex.executable ?? ROOT + '/tools/node_modules/.bin/codex';
      const cfg = [
        'model_provider="vercel"', 'model=' + JSON.stringify(spec.codex.model),
        'web_search="disabled"', 'sandbox_mode="workspace-write"', 'approval_policy="never"',
        '[sandbox_workspace_write]', 'network_access=false',
        '[model_providers.vercel]', 'name="Vercel AI Gateway"',
        'base_url=' + JSON.stringify((spec.modelGateway?.origin ?? 'https://' + GATEWAY) + '/codex/v1'),
        'env_key="FABRIC_FIREWALL_PLACEHOLDER"',
        'wire_api="responses"',
      ];
      const shim = '#!/bin/sh\nexport FABRIC_FIREWALL_PLACEHOLDER=replaced-on-egress\nexec ' + executable + ' "$@"\n';
      files.push(
        { path: HOME + '/.codex/config.toml', content: Buffer.from(cfg.join('\n') + '\n') },
        { path: ROOT + '/bin/codex', content: Buffer.from(shim) },
      );
    }
    const upload = async () => {
      await measure('artifact_upload', () => sandbox.writeFiles(files));
      const executable = [...(spec.fabricExecutable === BINARY ? [BINARY] : []),
        ...(spec.codex ? [ROOT + '/bin/codex'] : [])];
      const output = await runner.run('sh', ['-ec',
        'key=$1; binary=$2; shift 2; chmod 600 "$key"; if [ "$#" -gt 0 ]; then chmod 755 "$@"; fi; test -x "$binary"; sha256sum "$binary"',
        'fabric-worker-verify', STATE + '/node.key', spec.fabricExecutable, ...executable]);
      requireValue(output.split(' ')[0] === spec.config.sha256, 'Worker binary digest does not match uploaded artifact');
    };
    // Codex installs in tools/, disjoint from the identity and shim uploads.
    // Wait for both operations to settle before starting the runner or draining the VM.
    const tasks = [upload()];
    if (spec.codex && !spec.codex.executable) {
      tasks.push(measure('npm_install', () => runner.run('npm', ['install',
        '--ignore-scripts', '--no-audit', '--no-fund', '--prefix', ROOT + '/tools',
        '@openai/codex@' + spec.codex.version])));
    }
    const failed = (await Promise.allSettled(tasks)).find(result => result.status === 'rejected');
    if (failed) throw failed.reason;
    if (spec.worker.bootstrap) {
      const { cmd, args } = spec.worker.bootstrap;
      await runner.run(cmd, args);
    }
    const status = await runner.run('sh', ['-ec',
      'test -z "${VERCEL_OIDC_TOKEN-}${VERCEL_TOKEN-}${AI_GATEWAY_API_KEY-}${CAPSULE_VERCEL_OIDC_TOKEN_FILE-}${OPENAI_API_KEY-}"; awk "/^Cap|^NoNewPrivs/{print}" /proc/self/status']);
    requireValue(['Inh', 'Prm', 'Eff', 'Bnd', 'Amb'].every(field =>
      new RegExp('Cap' + field + ':\\s+0+\\n').test(status)) && /NoNewPrivs:\s+1/.test(status),
      'Worker privilege boundary did not match');
    await sandbox.writeFiles([{ path: ROOT + '/configured.sha256', content: Buffer.from(spec.fingerprint) }]);
  }

  const policy = spec.codex
    ? gatewayPolicy(spec.modelGateway?.bearer ?? spec.auth.modelToken, spec.modelGateway?.host) : 'deny-all';
  await measure('network_policy', () => setRuntimeNetworkPolicy(sandbox, policy, spec.modelGateway !== null));
  await measure('runner_start', async () => {
    let identity = marker || spec.worker.bootstrap ? await runner.identity().catch(() => null) : null;
    if (!identity) {
      await runner.run(spec.fabricExecutable, ['serve', '--listen', '127.0.0.1:' + PORT, '--wire', 'tcp-tls'], { detached: true });
      for (let attempts = 0; attempts < 15 && !identity; attempts++) {
        identity = await runner.identity().catch(() => null);
        if (!identity) await sleep(400);
      }
    }
    requireValue(identity === spec.node, 'Vercel runner did not present its approved public identity');
    await runner.run(spec.fabricExecutable, ['node', 'add', spec.config.authority]);
  });
  return phases;
}

async function main(args) {
  const spec = await settings(args);
  const { config, operation, node, job } = spec;
  const gateSocket = process.env.FABRIC_CAPSULE_MODEL_GATE_SOCKET;
  const capsule = await import(pathToFileURL(localPath(config.capsuleBridgeEntry)));
  const { Sandbox } = await import(pathToFileURL(localPath(config.sandboxSdkEntry)));
  await freezeRequest(spec);

  const fastStop = process.env.FABRIC_CAPSULE_VERIFIED_STOP === '1';
  const cadenceEnabled = fastStop && process.env.FABRIC_CAPSULE_STOP_CADENCE === '1';
  const observeSignal = cadenceEnabled ? new AsyncLocalStorage() : null;
  const { options, connect } = workerConnections(capsule, config, spec.auth, spec.modelGateway?.bearer);
  const getSandbox = async (name, signal) => Sandbox.get({ ...await connect(), name, resume: false, signal });
  const observeFetch = observeSignal
    ? (input, init) => fetch(input, stopReadRequestInit(input, init, observeSignal.getStore())) : null;
  const poolFetch = spec.modelGateway
    ? denyEgressOnCreate(observeFetch ?? globalThis.fetch, config) : observeFetch;
  const pool = capsule.vercelWorkerPool({
    ...options, owner: 'fabric:' + config.authority,
    statePath: path.join(spec.stateDirectory, 'capsule.sqlite'),
    ...(poolFetch ? { fetch: poolFetch } : {}),
  });
  const eventPath = path.join(spec.stateDirectory, sha(operation) + '.json');
  const update = async (event, fields = {}) => {
    const evidence = JSON.stringify({ event, node, job, operation, expiresAtMs: spec.expiresAtMs, ...fields }) + '\n';
    const temporary = eventPath + '.' + process.pid + '.tmp';
    await writeFile(temporary, evidence, { mode: 0o600, flag: 'wx' });
    await rename(temporary, eventPath);
    process.stdout.write(evidence);
  };

  let providerName = null;
  let previousEvent;
  let verifiedProviderStop = false;
  try {
    const previous = JSON.parse((await privateFile(eventPath, 16 * 1024, 0o077)).toString('utf8'));
    requireValue(previous.operation === operation && previous.node === node && previous.job === job,
      'Worker state does not match the requested lease');
    providerName = previous.providerName ?? null;
    previousEvent = previous.event;
    verifiedProviderStop = previous.event === 'released' && previous.verifiedProviderStop === true
      && previous.providerHttpStatus === 404 && Boolean(providerName);
  } catch (error) {
    if (error.code !== 'ENOENT') throw error;
  }

  async function release({ allowMissingLease = false, providerStopped = false } = {}) {
    if (!providerName) {
      let observation;
      try { observation = await pool.observe(operation); }
      catch (error) {
        if (!allowMissingLease || error.message !== 'No durable Vercel worker ownership claim.') throw error;
        await update('released', { reason: 'no_prior_lease' });
        return;
      }
      // A terminal, unsent claim can close an unused lease. It cannot fence
      // a writer or produce a verified provider stop receipt.
      if (observation.status === 'absent' && observation.reason === 'never_started') {
        requireValue(allowMissingLease && !providerStopped && !observation.id,
          'An unused lease cannot prove provider stop');
        await update('released', { reason: 'never_started' });
        return;
      }
      providerName = observation.id ?? null;
    }
    let result;
    for (let attempt = 0; attempt < 4 && result?.status !== 'absent'; attempt++) {
      result = await pool.release(operation).catch(() => null);
      if (result?.status !== 'absent') await sleep(1000);
    }
    requireValue(result?.status === 'absent', 'Vercel worker absence is uncertain; preserve the lease state');
    requireValue(providerName, 'Provider name unknown; independent deletion verification unavailable');
    let missing = false;
    try { await getSandbox(providerName); }
    catch (error) { missing = error.response?.status === 404; }
    requireValue(missing, 'Vercel did not independently confirm worker deletion');
    await update('released', { providerName, providerHttpStatus: 404, ...(providerStopped ? { verifiedProviderStop: true } : {}) });
    if (providerStopped) {
      process.stdout.write(JSON.stringify({
        event: 'verified_stop_receipt_ready', providerName, node, job, operation, atMs: Date.now(),
      }) + '\n');
    }
  }

  if (fastStop && verifiedProviderStop) {
    process.exitCode = VERIFIED_PROVIDER_STOP_EXIT;
    return;
  }

  if (spec.drain) {
    // An expired grant can still own a writer. A missing local ownership
    // claim alone must never fence it or authorize reuse.
    if (process.env.FABRIC_CAPSULE_REQUIRE_STOP_PROOF === '1') {
      requireValue(fastStop, 'An expired grant requires verified provider stop');
      await release({ providerStopped: true });
      process.exitCode = VERIFIED_PROVIDER_STOP_EXIT;
    } else {
      await release({ allowMissingLease: true });
    }
    return;
  }

  requireValue(!['released', 'provider_lost'].includes(previousEvent),
    'This lease already has a terminal observation');
  // Reject denied exchanges before the ambiguous-create retry loop.
  if (spec.auth.federated) await connect();
  let watch;
  let watchRequested = false;
  let relayPending = false;
  let wakeRelay;
  let lastReadStarted;
  let lastReadEnded;
  let consecutiveReadDeadlines = 0;
  let modelGatewayAttested = false;
  let released = false;
  const gateWake = modelFenceRelayWake(spec, gateSocket,
    () => modelGatewayAttested && !released && Date.now() < spec.expiresAtMs);
  const bridge = await openBridge({
    localPort: spec.worker.localPort, guestPort: PORT, guestScript: RELAY,
    onRelayLoss: cadenceEnabled || gateWake ? () => {
      gateWake?.();
      if (!cadenceEnabled || watchRequested || relayPending) return;
      relayPending = true;
      wakeRelay?.('relay');
    } : undefined,
  });
  const shutdown = new Promise(resolve => {
    process.stdin.once('end', () => {
      released = true;
      resolve();
    });
    process.stdin.resume();
  });
  let dispatched = Boolean(providerName);
  let drain;
  let stopHint;
  const drainOnExit = () => drain ??= release({ allowMissingLease: true });

  try {
    const provisionStart = performance.now();
    let observation;
    while (!released && Date.now() < spec.expiresAtMs && observation?.status !== 'observed') {
      dispatched = true;
      // Capsule reports definitive refusals as absent. An uncertain send
      // stays under observation with the original operation key.
      observation = await pool.reconcile(spec.request).catch(() => null);
      providerName ??= observation?.id ?? null;
      if (observation?.status === 'absent') throw new Error('Capsule reports worker absent');
      if (observation?.status !== 'observed') await Promise.race([shutdown, sleep(1500)]);
    }
    if (released) {
      if (dispatched) await drainOnExit();
      return;
    }
    requireValue(observation?.status === 'observed' && Date.now() < spec.expiresAtMs,
      'Capsule worker was not observed before lease expiry');
    requireValue(providerName === observation.id && observation.expiresAtMs === spec.expiresAtMs,
      'Capsule lease observation changed');
    const provisionMs = Math.round(performance.now() - provisionStart);
    await update('provisioned', { providerName, provisionMs });
    const sandbox = await getSandbox(providerName);
    requireValue(sandbox.name === providerName && sandbox.status === 'running' && !sandbox.persistent,
      'Vercel did not return the running nonpersistent worker');
    const setupStart = performance.now();
    const gateSession = spec.modelGateway ? sandbox.currentSession().sessionId : null;
    const phases = await prepare(spec, sandbox);
    if (spec.modelGateway) {
      requireValue(sandbox.currentSession().sessionId === gateSession, 'Private model gateway session changed');
      const getExactSandbox = async () => {
        const checked = await getSandbox(providerName);
        requireValue(checked.name === providerName, 'Private model gateway sandbox changed');
        return checked;
      };
      modelGatewayAttested = await attestModelGateway(spec, getExactSandbox, gateSession, gateSocket);
    }
    const setupMs = Math.round(performance.now() - setupStart);
    if (released) {
      await drainOnExit();
      return;
    }
    const activeSession = cadenceEnabled || (fastStop && spec.stopInbox) ? sandbox.currentSession().sessionId : null;
    if (fastStop && spec.stopInbox) {
      stopHint = watchStop(spec.stopInbox, {
        account: config.account, project: config.project, name: providerName,
        session: activeSession,
      });
    }

    async function armWatch(reason) {
      if (!cadenceEnabled || watchRequested) return;
      watchRequested = true;
      const started = performance.now();
      const admitted = await reserveStopWatch(spec.stateDirectory, config.account);
      if (admitted) watch = stopWatchCadence(started, { readTimeoutMs: STOP_OBSERVATION_TIMEOUT_MS });
      process.stdout.write(JSON.stringify({
        event: 'stop_cadence_begin', node, job, operation, reason, admitted, atMs: Date.now(),
      }) + '\n');
    }

    async function observeWorker(signal) {
      const readLease = () => pool.observe(operation);
      const current = await (signal ? observeSignal.run(signal, readLease) : readLease()).catch(() => null);
      if (signal?.aborted || current?.status !== 'pending') return { current, provider: null };
      const provider = await getSandbox(providerName, signal).catch(() => null);
      return { current, provider };
    }

    function exactSession({ current, provider }) {
      return current?.id === providerName && provider?.name === providerName && !provider.persistent
        && (!cadenceEnabled || (current.expiresAtMs === spec.expiresAtMs
          && provider.currentSession().sessionId === activeSession));
    }

    bridge.attach(sandbox);
    await update('ready', { providerName, localPort: spec.worker.localPort, provisionMs, setupMs, phases });
    while (!released && Date.now() < spec.expiresAtMs) {
      const { promise: relay, resolve: resolveRelay } = Promise.withResolvers();
      wakeRelay = resolveRelay;
      if (relayPending) wakeRelay('relay');
      const now = performance.now();
      const watchDelay = watch?.nextDelay(now);
      if (watchDelay === null) {
        process.stdout.write(JSON.stringify({
          event: 'stop_cadence_end', node, job, operation, reason: watch.exhausted(now), atMs: Date.now(),
        }) + '\n');
        watch = undefined;
      }
      let reason;
      try {
        reason = await waitForStopObservation(watchDelay ?? 3000, {
          shutdown, relay, webhook: stopHint?.promise,
        });
      } finally {
        wakeRelay = undefined;
      }
      if (reason === 'relay') relayPending = false;
      if (reason === 'webhook') {
        stopHint.close();
        stopHint = undefined;
        await update('stop_webhook_wake', { providerName });
      }
      if (released || Date.now() >= spec.expiresAtMs) break;
      if (reason === 'relay' || reason === 'webhook') await armWatch(reason);

      const startedAtMs = Date.now();
      if (released || startedAtMs >= spec.expiresAtMs) break;
      const started = performance.now();
      const permit = watch?.claim(started);
      const bound = permit && await boundedStopRead(observeWorker, Math.min(permit.timeoutMs, spec.expiresAtMs - startedAtMs));
      let observation = permit ? bound.value ?? {} : await observeWorker();
      if (permit) {
        const { current, provider } = observation;
        const ended = performance.now();
        process.stdout.write(JSON.stringify({
          event: 'stop_cadence_read', node, job, operation, ordinal: permit.ordinal, reason, startedAtMs,
          completedAtMs: Date.now(), elapsedMs: ended - started,
          idleSincePreviousReadMs: lastReadEnded === undefined ? undefined : started - lastReadEnded,
          startGapMs: lastReadStarted === undefined ? undefined : started - lastReadStarted,
          outcome: bound.timedOut ? 'deadline' : bound.error ? 'error' : current?.status ?? 'unavailable',
          providerStatus: exactSession(observation) ? provider.status : undefined,
        }) + '\n');
        lastReadStarted = started;
        lastReadEnded = ended;
        if (released || Date.now() >= spec.expiresAtMs) break;
        consecutiveReadDeadlines = bound.timedOut ? consecutiveReadDeadlines + 1 : 0;
        if (consecutiveReadDeadlines === 2) {
          watch = undefined;
          process.stdout.write(JSON.stringify({
            event: 'stop_cadence_end', node, job, operation, reason: 'consecutive_read_deadlines', atMs: Date.now(),
          }) + '\n');
          observation = await observeWorker();
          if (released || Date.now() >= spec.expiresAtMs) break;
        }
      }
      const { current, provider } = observation;
      const exact = exactSession(observation);
      if (current?.status === 'absent') {
        if (fastStop) {
          await release({ providerStopped: true });
          process.exitCode = VERIFIED_PROVIDER_STOP_EXIT;
          return;
        }
        await update('provider_lost', { providerName });
        throw new Error('Vercel worker disappeared');
      }
      if (current?.status === 'pending') {
        if (fastStop && exact && ['stopped', 'failed'].includes(provider.status)) {
          await release({ providerStopped: true });
          process.exitCode = VERIFIED_PROVIDER_STOP_EXIT;
          return;
        }
        if (exact && provider.status === 'stopping') await armWatch('provider_stopping');
        if (!fastStop && provider && ['stopping', 'stopped', 'failed'].includes(provider.status)) {
          await update('provider_lost', { providerName, providerStatus: provider.status });
          throw new Error('Vercel worker is no longer running');
        }
      }
    }
    await drainOnExit();
    if (!released) throw new Error('Vercel worker lease expired');
  } catch (error) {
    if (!released) throw error;
    if (dispatched) await drainOnExit();
  } finally {
    stopHint?.close();
    process.stdin.destroy();
    await bridge.close();
  }
}

const token = process.env.VERCEL_OIDC_TOKEN;
try {
  const args = process.argv.slice(2);
  if (args.length === 1 && args[0] === '--help') {
    console.log('Usage: node scripts/capsule_vercel_worker.mjs CONFIG NODE JOB OPERATION REQUESTED_AT_MS TTL_MS');
  } else {
    await main(args);
  }
} catch (error) {
  // SDK failures may echo opaque credentials in headers or response bodies.
  const message = process.env.CAPSULE_VERCEL_OIDC_TOKEN_FILE !== undefined || process.env.AI_GATEWAY_API_KEY !== undefined
    ? 'Worker failed. Verify credentials and inspect the local lease state.'
    : String(error?.message ?? error);
  console.error((token ? message.replaceAll(token, '[redacted]') : message)
    .replace(/\b[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{20,}\b/g, '[redacted]')
    .slice(0, 500));
  process.exitCode = 1;
}
