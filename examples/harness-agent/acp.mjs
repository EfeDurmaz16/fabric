#!/usr/bin/env node
// Minimal, single-turn ACP v1 adapter. The session receipt records completion,
// not a resumable model transcript. Never advertise load or resume.
import { randomUUID } from 'node:crypto';
import { mkdir, realpath, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { createInterface } from 'node:readline';

if (process.argv[2] === '--version') {
  console.log('fabric-ha2 1.0.0');
  process.exit(0);
}

const cwd = await realpath(process.cwd());
const sessionId = randomUUID();
const abort = new AbortController();
const send = envelope => process.stdout.write(JSON.stringify({ jsonrpc: '2.0', ...envelope }) + '\n');
const lines = createInterface({ input: process.stdin });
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
      params.prompt?.length === 1 && params.prompt[0]?.type === 'text' &&
      typeof params.prompt[0].text === 'string') {
    phase = 'busy';
    const { runJob } = await import('./job.mjs');
    const { text } = await runJob({ cwd, prompt: params.prompt[0].text, signal: abort.signal });
    abort.signal.throwIfAborted();
    const state = join(process.env.HOME, '.fabric-ha2');
    await mkdir(state, { recursive: true, mode: 0o700 });
    await writeFile(join(state, sessionId + '.json'),
      JSON.stringify({ sessionId, stopReason: 'end_turn' }), { mode: 0o600, flag: 'wx' });
    abort.signal.throwIfAborted();
    if (text) send({ method: 'session/update', params: { sessionId,
      update: { sessionUpdate: 'agent_message_chunk', content: { type: 'text', text } } } });
    send({ id, result: { stopReason: 'end_turn' } });
    phase = 'done';
  } else {
    send({ id, error: { code: -32602, message: 'Unsupported ACP request or session' } });
  }
}

lines.on('line', line => {
  let message;
  try { message = JSON.parse(line); } catch {
    send({ id: null, error: { code: -32700, message: 'Invalid JSON' } });
    return;
  }
  handle(message).catch(() => {
    phase = 'done';
    send({ id: message?.id ?? null, error: { code: -32603,
      message: abort.signal.aborted ? 'Job cancelled' : 'HarnessAgent job failed' } });
  });
});
lines.on('close', () => abort.abort());
