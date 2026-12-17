#!/usr/bin/env node
// One ACP turn holds one scheduler slot until the trusted broker releases it.
// The prompt is a single-use lookup key. No source, credentials or commands.
import { randomUUID } from 'node:crypto';
import { mkdir, realpath, writeFile } from 'node:fs/promises';
import { connect } from 'node:net';
import { isAbsolute, join } from 'node:path';
import { createInterface } from 'node:readline';

if (process.argv[2] === '--version') {
  console.log('fabric-lease 1.0.0');
  process.exit(0);
}

async function lease(key, signal) {
  const path = process.env.HARNESS_SOCKET;
  if (!path || !isAbsolute(path) || typeof key !== 'string' || key.length !== 36 ||
      !/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(key))
    throw new Error('Invalid lease');
  signal.throwIfAborted();
  const socket = connect({ path, signal });
  try {
    socket.write(key + '\n');
    let response = '';
    for await (const chunk of socket) {
      response += chunk.toString('utf8');
      if (response === 'ok\n') return;
      if (!'ok\n'.startsWith(response)) break;
    }
    throw new Error('Lease lost');
  } finally { socket.destroy(); }
}

const cwd = await realpath(process.cwd());
const sessionId = randomUUID();
const abort = new AbortController();
const send = reply => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', ...reply }) + '\n');
let phase = 'start';

async function handle({ method, id, params }) {
  if (method === 'session/cancel' && params?.sessionId === sessionId) {
    abort.abort();
    return;
  }
  if (id == null) return;
  if (phase === 'start' && method === 'initialize' && params?.protocolVersion === 1) {
    phase = 'ready';
    send({ id, result: { protocolVersion: 1, agentCapabilities: {} } });
  } else if (phase === 'ready' && method === 'session/new' && params?.cwd === cwd) {
    phase = 'open';
    send({ id, result: { sessionId } });
  } else if (phase === 'open' && method === 'session/prompt' && params?.sessionId === sessionId &&
      params.prompt?.length === 1 && params.prompt[0]?.type === 'text') {
    phase = 'busy';
    await lease(params.prompt[0].text, abort.signal);
    abort.signal.throwIfAborted();
    const state = join(process.env.HOME, '.fabric-lease');
    await mkdir(state, { recursive: true, mode: 0o700 });
    await writeFile(join(state, sessionId + '.json'),
      JSON.stringify({ sessionId, stopReason: 'end_turn' }), { mode: 0o600, flag: 'wx' });
    abort.signal.throwIfAborted();
    phase = 'done';
    send({ id, result: { stopReason: 'end_turn' } });
  } else {
    send({ id, error: { code: -32602, message: 'Unsupported lease request' } });
  }
}

const lines = createInterface({ input: process.stdin });
lines.on('line', line => {
  let message;
  try { message = JSON.parse(line); } catch {
    send({ id: null, error: { code: -32700, message: 'Invalid JSON' } });
    return;
  }
  handle(message).catch(() => {
    phase = 'done';
    send({ id: message?.id ?? null, error: { code: -32603,
      message: abort.signal.aborted ? 'Lease cancelled' : 'Lease failed' } });
  });
});
lines.on('close', () => abort.abort());
