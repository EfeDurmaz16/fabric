import { createHash, createHmac, timingSafeEqual } from 'node:crypto';
import { existsSync, unwatchFile, watchFile } from 'node:fs';
import { lstat, open, readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const MAX_BODY = 16 * 1024;

export async function privateStopInbox(directory) {
  const state = await lstat(directory);
  if (!state.isDirectory() || state.uid !== process.getuid() || (state.mode & 0o077)) {
    throw new Error('Vercel stop inbox must be private and operator-owned');
  }
  return directory;
}

function filename({ account, project, name, session }) {
  return createHash('sha256').update(JSON.stringify([account, project, name, session])).digest('hex');
}

export function decodeStop(body, signature, secret, scope) {
  if (typeof signature !== 'string' || !/^[a-f0-9]{40}$/.test(signature)) return null;
  const expected = createHmac('sha1', secret).update(body).digest();
  if (!timingSafeEqual(expected, Buffer.from(signature, 'hex'))) return null;
  const event = JSON.parse(body);
  const { team, project, sandbox, session } = event?.payload ?? {};
  if (event?.type !== 'sandbox.session.stopped' || team?.id !== scope.account
    || project?.id !== scope.project || sandbox?.status !== 'stopped' || session?.status !== 'stopped'
    || !/^capsule-worker-[a-f0-9]{40}$/.test(sandbox.name ?? '')
    || typeof session.id !== 'string' || !session.id || sandbox.currentSessionId !== session.id
    || !Number.isSafeInteger(session.stoppedAt) || session.stoppedAt <= 0) return null;
  return { ...scope, name: sandbox.name, session: session.id, stoppedAt: session.stoppedAt };
}

// The inbox only wakes the matching actuator. Capsule and Vercel still
// independently verify the lease and the absence of the old sandbox.
export function watchStop(directory, binding) {
  const file = join(directory, filename(binding));
  const signal = Promise.withResolvers();
  const changed = current => {
    if (current.isFile()) signal.resolve(true);
  };
  watchFile(file, { persistent: false, interval: 100 }, changed);
  if (existsSync(file)) signal.resolve(true);
  return { promise: signal.promise, close: () => unwatchFile(file, changed) };
}

export function stopReceiver({ directory, account, project, secret }) {
  return createServer({ requestTimeout: 5000 }, async (req, res) => {
    if (req.method !== 'POST' || req.url !== '/sandbox-stop') {
      res.writeHead(404).end();
      return;
    }
    const chunks = [];
    let size = 0;
    try {
      for await (const chunk of req) {
        size += chunk.length;
        if (size > MAX_BODY) {
          res.writeHead(413).end();
          return;
        }
        chunks.push(chunk);
      }
      let event;
      try {
        event = decodeStop(Buffer.concat(chunks), req.headers['x-vercel-signature'], secret, { account, project });
      } catch (error) {
        if (!(error instanceof SyntaxError)) throw error;
      }
      if (!event) {
        res.writeHead(403).end();
        return;
      }
      const receivedAt = Date.now();
      try {
        const file = await open(join(directory, filename(event)), 'wx', 0o600);
        try { await file.writeFile(JSON.stringify({ stoppedAt: event.stoppedAt, receivedAt }) + '\n'); }
        finally { await file.close(); }
        console.log(JSON.stringify({ event: 'stopWebhookReceived', providerName: event.name,
          providerSession: event.session, stoppedAt: event.stoppedAt, receivedAt }));
      } catch (error) {
        if (error.code !== 'EEXIST') throw error;
      }
      res.writeHead(204).end();
    } catch {
      res.writeHead(503).end();
    }
  });
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
  const [directory, port, account, project, secretPath] = process.argv.slice(2);
  if (!/^\d{1,5}$/.test(port ?? '') || Number(port) < 1024 || Number(port) > 65535
    || !/^team_[a-zA-Z0-9]+$/.test(account ?? '') || !/^prj_[a-zA-Z0-9]+$/.test(project ?? '')) {
    throw new Error('Usage: node capsule_vercel_stop_webhook.mjs INBOX PORT TEAM_ID PROJECT_ID SECRET_FILE');
  }
  await privateStopInbox(directory);
  const info = await lstat(secretPath);
  if (!info.isFile() || info.uid !== process.getuid() || (info.mode & 0o077) || info.size > 1024) {
    throw new Error('Invalid Vercel webhook secret file');
  }
  const secret = (await readFile(secretPath, 'utf8')).trim();
  if (!secret) throw new Error('Missing Vercel webhook secret');
  stopReceiver({ directory, account, project, secret }).listen(Number(port), '127.0.0.1');
}
