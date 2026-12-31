import { execFile } from 'node:child_process';
import { once } from 'node:events';
import { mkdtemp, rm } from 'node:fs/promises';
import { createServer } from 'node:net';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { serveLease } from './lease-acp.mjs';

// Build once, outside all timed runs. Call close after the last cluster exits.
export async function prepareResident() {
  const root = await mkdtemp('/tmp/fab-relay-');
  const binary = join(root, 'relay');
  const close = () => rm(root, { recursive: true, force: true });
  try {
    await promisify(execFile)('rustc', ['--edition=2024', '-O',
      fileURLToPath(new URL('./resident-relay.rs', import.meta.url)), '-o', binary]);
    return { binary, close };
  } catch (error) {
    await close();
    throw error;
  }
}

// One private endpoint per daemon. No caller-supplied home or broker path.
export async function startResident(home, path) {
  const connections = new Set();
  const server = createServer(socket => {
    connections.add(socket);
    socket.once('close', () => connections.delete(socket));
    socket.on('error', () => socket.destroy());
    socket.setTimeout(65_000, () => socket.destroy());
    serveLease({ home, path, input: socket, output: socket });
  });
  server.maxConnections = 32;
  server.listen(join(home, 'resident.sock'));
  await once(server, 'listening');
  return async function close() {
    const done = once(server, 'close');
    server.close();
    for (const socket of connections) socket.destroy();
    await done;
  };
}
