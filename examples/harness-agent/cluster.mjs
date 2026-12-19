// Three real local nodes. Each ACP runner forwards only its opaque lease
// request to the provider broker. The daemons never receive cloud credentials.
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdir, mkdtemp, realpath, rm, symlink, writeFile } from 'node:fs/promises';
import { dirname, isAbsolute, join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import { prepareResident, startResident } from './resident.mjs';
import { FabricClient } from '../../sdk/typescript/dist/index.js';

const binary = process.env.FABRIC_BIN || 'fabric';
const names = ['local', 'vercel', 'daytona'];

async function stop(process) {
  if (!process.pid || process.exitCode !== null || process.signalCode !== null) return;
  const closed = once(process, 'close');
  process.kill('SIGTERM');
  const timeout = setTimeout(() => process.kill('SIGKILL'), 5000);
  try { await closed; } finally { clearTimeout(timeout); }
}

export async function cluster({ sockets, signal, resident = false }) {
  const paths = names.map(name => sockets[name]);
  if (!paths.every(path => typeof path === 'string' && isAbsolute(path)) || new Set(paths).size !== 3)
    throw new Error('Expected one private broker socket per runner');

  if (resident !== true && resident !== false &&
      (typeof resident?.binary !== 'string' || !isAbsolute(resident.binary)))
    throw new Error('Expected a prepared resident relay');

  const root = await realpath(await mkdtemp('/tmp/fab-slots-'));
  const children = [];
  const handlers = [];
  let closing, relay;
  function close() {
    return closing ??= (async () => {
      try { await Promise.all(children.map(stop)); }
      finally {
        try { await Promise.all(handlers.map(close => close())); }
        finally {
          await Promise.all([resident === true && relay?.close(), rm(root, { recursive: true, force: true })]);
        }
      }
    })();
  }

  async function serve(name) {
    signal?.throwIfAborted();
    const home = join(root, name);
    const state = join(home, '.fabric');
    const child = spawn(binary, ['--json', 'serve', '--listen', '127.0.0.1:0', '--wire', 'tcp-tls'], {
      cwd: home, stdio: ['ignore', 'pipe', 'inherit'],
      env: {
        HOME: home, FABRIC_HOME: state, HARNESS_SOCKET: sockets[name], GIT_CONFIG_NOSYSTEM: '1',
        PATH: [home, dirname(process.execPath), '/usr/bin', '/bin'].join(':'),
      },
    });
    children.push(child);
    const timeout = AbortSignal.timeout(10000);
    const ready = signal ? AbortSignal.any([signal, timeout]) : timeout;
    const lines = createInterface({ input: child.stdout });
    const [line] = await Promise.race([
      once(lines, 'line', { signal: ready }),
      once(child, 'close').then(() => { throw new Error('Fabric exited during startup'); }),
    ]);
    lines.close();
    const client = new FabricClient({ socketPath: join(state, 'fabric.sock') });
    const { node, listen } = await client.nodeId();
    if (node !== JSON.parse(line).node.node || !/^127\.0\.0\.1:[1-9]\d*$/.test(listen))
      throw new Error('Unexpected runner identity or address');
    return { child, client, node, listen };
  }

  try {
    relay = resident === true ? await prepareResident() : resident;
    for (const name of names) {
      const home = join(root, name);
      const state = join(home, '.fabric');
      await mkdir(state, { recursive: true, mode: 0o700 });
      if (relay) handlers.push(await startResident(home, sockets[name]));
      await symlink(relay?.binary ?? fileURLToPath(new URL('./lease-acp.mjs', import.meta.url)), join(home, 'fabric-lease'));
      await writeFile(join(state, 'harness.toml'),
        '[acp.fabric-lease]\nstate_dir = ".fabric-lease"\n', { mode: 0o600 });
    }
    // Discover fresh identities before writing the authority's slot table.
    const [local, vercel, daytona] = await Promise.all(names.map(serve));
    const nodes = { local: local.node, vercel: vercel.node, daytona: daytona.node };
    await stop(local.child);
    await writeFile(join(root, 'local', '.fabric', 'authority.toml'), [
      '[runner_slots]', '"' + nodes.local + '" = 2', '"' + nodes.vercel + '" = 1', '"' + nodes.daytona + '" = 1',
      '[routing.runners."' + nodes.local + '"]', 'scarce = true', '',
    ].join('\n'), { mode: 0o600 });
    const authority = await serve('local');
    if (authority.node !== nodes.local) throw new Error('Authority identity changed');
    for (const peer of [vercel, daytona]) {
      await peer.client.nodeAdd(authority.node, { addr: authority.listen });
      await authority.client.nodeAdd(peer.node, { addr: peer.listen });
      const pong = await authority.client.nodePing(peer.node);
      if (pong.node !== peer.node) throw new Error('Unexpected peer');
    }
    signal?.throwIfAborted();
    return { client: authority.client, nodes, close };
  } catch (error) {
    await close();
    throw error;
  }
}
