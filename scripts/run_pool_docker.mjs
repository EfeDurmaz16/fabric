// Local Docker dispatcher. The trusted Fabric authority publishes pool snapshots.
import { execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdirSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { setTimeout as wait } from 'node:timers/promises';
import { DatabaseSync } from 'node:sqlite';
import { fileURLToPath, pathToFileURL } from 'node:url';

const planner = fileURLToPath(new URL('reconcile_pool.py', import.meta.url));
const command = (program, args, input) => execFileSync(program, args, {
  encoding: 'utf8', timeout: 20_000, input, stdio: ['pipe', 'pipe', 'pipe'],
}).trim();

export function openPoolDispatcher(stateDirectory, settings, provider, probe) {
  mkdirSync(stateDirectory, { recursive: true, mode: 0o700 });
  const lock = new DatabaseSync(join(stateDirectory, 'dispatcher-lock.sqlite'));
  let db;
  try {
    lock.exec('BEGIN IMMEDIATE');
    db = new DatabaseSync(join(stateDirectory, 'dispatcher.sqlite'));
    db.exec(`PRAGMA synchronous=FULL;
      CREATE TABLE IF NOT EXISTS settings (id INTEGER PRIMARY KEY CHECK (id = 1), value TEXT NOT NULL);
      CREATE TABLE IF NOT EXISTS workers (
        key TEXT PRIMARY KEY, request TEXT NOT NULL, id TEXT, absent INTEGER NOT NULL DEFAULT 0
      )`);
    const frozen = JSON.stringify([settings.pool, settings.engine, settings.image, settings.ttlMs]);
    db.prepare('INSERT OR IGNORE INTO settings VALUES (1, ?)').run(frozen);
    if (db.prepare('SELECT value FROM settings WHERE id = 1').get().value !== frozen) {
      throw new Error('Dispatcher settings changed for this state directory');
    }
  } catch (error) {
    db?.close();
    lock.close();
    throw error;
  }

  const worker = db.prepare('SELECT * FROM workers WHERE key = ?');
  const record = db.prepare('INSERT OR IGNORE INTO workers (key, request) VALUES (?, ?)');
  const observed = db.prepare('UPDATE workers SET id = ? WHERE key = ?');
  const remove = db.prepare('UPDATE workers SET absent = 1 WHERE key = ?');
  return {
    async step(snapshot) {
      if (snapshot.pool !== settings.pool) throw new Error('Snapshot is for a different pool');
      if (!Number.isSafeInteger(snapshot.revision)) throw new Error('Snapshot revision is not a safe integer');
      for (const key of snapshot.verified_absent) {
        if (worker.get(key)?.absent !== 1) throw new Error('Worker absence lacks provider confirmation');
      }
      const intents = JSON.parse(command('python3', [
        planner, join(stateDirectory, 'fabric.sqlite'), '-',
      ], JSON.stringify(snapshot)));
      const outcomes = [];
      for (const intent of intents) {
        const key = intent.worker ?? intent.key;
        try {
          if (intent.action === 'sandbox.create') {
            const request = {
              sandbox: { name: `fabric-pool-${key}`, image: settings.image, idempotencyKey: key },
              requestedAtMs: Date.now(), ttlMs: settings.ttlMs,
            };
            // Freeze the full call before any provider side effect.
            record.run(key, JSON.stringify(request));
            const owned = worker.get(key);
            if (owned.absent) continue;
            const result = await provider.provision(JSON.parse(owned.request));
            if (result.status !== 'observed' || !/^[a-f0-9]{64}$/.test(result.id)
                || (owned.id && owned.id !== result.id)) throw new Error('Docker worker identity is uncertain');
            observed.run(result.id, key);
            if (!await probe(result.id, randomUUID())) throw new Error('Docker worker readiness probe failed');
            outcomes.push({ key, kind: 'ready_for_enrollment', id: result.id, expiresAtMs: result.expiresAtMs });
          } else {
            const source = snapshot.workers[key];
            // The authority must stop new claims before writing a terminal cordon.
            if (source?.state !== 'draining' || source.active_claims !== 0) {
              outcomes.push({ key, kind: 'awaiting_cordon' });
              continue;
            }
            const owned = worker.get(key);
            if (!owned) throw new Error('Drain requires a dispatcher-owned create');
            if (!owned.absent && (await provider.release(key)).status !== 'absent') {
              throw new Error('Docker worker absence is uncertain');
            }
            remove.run(key);
            outcomes.push({ key, kind: 'verified_absent' });
          }
        } catch (error) {
          outcomes.push({ key, kind: 'unresolved', message: error instanceof Error ? error.message : String(error) });
        }
      }
      return { revision: snapshot.revision, outcomes };
    },
    close() {
      db.close();
      lock.close();
    },
  };
}

async function main() {
  const [configPath, mode] = process.argv.slice(2);
  if (configPath === '--help' && !mode) {
    console.log('Usage: node scripts/run_pool_docker.mjs CONFIG.json [--once]');
    return;
  }
  if (!configPath || (mode && mode !== '--once')) {
    throw new Error('Usage: node scripts/run_pool_docker.mjs CONFIG.json [--once]');
  }
  const config = JSON.parse(readFileSync(configPath));
  if (typeof config.pool !== 'string' || !config.pool.trim()
      || !Number.isSafeInteger(config.pollMs) || config.pollMs < 100 || config.pollMs > 60_000
      || !Number.isSafeInteger(config.ttlMs) || config.ttlMs < 1 || config.ttlMs > 86_400_000
      || !/^[a-z0-9][\w./:-]*@sha256:[a-f0-9]{64}$/.test(config.image)) {
    throw new Error('Invalid pool interval, lease TTL or immutable image');
  }
  config.engine = command('docker', ['info', '--format', '{{.ID}}']);
  const { dockerWorkerPool } = await import(pathToFileURL(resolve(config.sdk)));
  const provider = dockerWorkerPool({
    sandboxStatePath: join(config.stateDirectory, 'capsule.sqlite'),
    engineId: config.engine, owner: { job: config.pool }, policy: { network: { mode: 'none' } },
  }, { pull: 'never' });
  const dispatcher = openPoolDispatcher(config.stateDirectory, config, provider, (id, challenge) =>
    command('docker', ['exec', id, 'printf', '%s', challenge]) === challenge);
  let stopped = false;
  process.once('SIGTERM', () => { stopped = true; });
  process.once('SIGINT', () => { stopped = true; });
  try {
    do {
      try {
        const result = await dispatcher.step(JSON.parse(readFileSync(config.snapshot)));
        console.log(JSON.stringify(result));
      } catch (error) {
        if (mode === '--once') throw error;
        console.error(error instanceof Error ? error.message : String(error));
      }
      if (mode !== '--once' && !stopped) await wait(config.pollMs);
    } while (mode !== '--once' && !stopped);
  } finally {
    dispatcher.close();
  }
}
if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) await main();
