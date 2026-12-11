import { join } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';

export const STOP_WATCH_WINDOW_MS = 10_500;
const MAX_CONTINUATION_READS = 22;
const CONTINUATION_READ_TIMEOUT_MS = 600;

// Called only after a relay woke the existing short serial cycle. All times
// use the actuator's monotonic clock, including the overall watch deadline.
export function stopWatchCadence(relayAt, {
  windowMs = STOP_WATCH_WINDOW_MS,
  maxReads = MAX_CONTINUATION_READS,
  readTimeoutMs = CONTINUATION_READ_TIMEOUT_MS,
} = {}) {
  let reads = 0;
  const remaining = now => relayAt + windowMs - now;
  const canRead = now => reads < maxReads && remaining(now) > 0;
  return {
    exhausted(now) {
      if (remaining(now) <= 0) return 'deadline';
      return reads >= maxReads ? 'quota' : null;
    },
    nextDelay(now) {
      if (!canRead(now)) return null;
      const age = now - relayAt;
      const delay = age < 1200 ? 150 : age < 4000 ? 300 : 650;
      return Math.min(delay, remaining(now));
    },
    claim(now) {
      if (!canRead(now)) return null;
      reads++;
      return { ordinal: reads, timeoutMs: Math.min(readTimeoutMs, remaining(now)) };
    },
  };
}

export async function boundedStopRead(read, timeoutMs) {
  const controller = new AbortController();
  try {
    return await Promise.race([
      Promise.resolve().then(() => read(controller.signal)).then(value => ({ value })),
      sleep(timeoutMs, { timedOut: true }, { signal: controller.signal }),
    ]);
  } catch {
    return { error: true };
  } finally {
    controller.abort();
  }
}

// Actuators in one controller state directory share this account budget.
// Fail closed on a busy/unavailable database and keep serial verification.
export async function reserveStopWatch(directory, account, now = Date.now(), cooldownMs = STOP_WATCH_WINDOW_MS) {
  let db;
  try {
    const { DatabaseSync } = await import('node:sqlite');
    db = new DatabaseSync(join(directory, 'stop-probe-limits.sqlite'));
    db.exec(`
      PRAGMA busy_timeout=0;
      CREATE TABLE IF NOT EXISTS stop_probe_limits (
        account TEXT PRIMARY KEY, next_at_ms INTEGER NOT NULL
      ) STRICT;
    `);
    return db.prepare(`
      INSERT INTO stop_probe_limits (account, next_at_ms) VALUES (?1, ?2)
      ON CONFLICT(account) DO UPDATE SET next_at_ms=excluded.next_at_ms
      WHERE stop_probe_limits.next_at_ms<=?3
    `).run(account, now + cooldownMs, now).changes === 1;
  } catch {
    return false;
  } finally {
    db?.close();
  }
}


export function stopReadRequestInit(input, init, signal) {
  if (!signal) return init;
  const upstream = init?.signal ?? (input instanceof Request ? input.signal : null);
  return { ...init, signal: upstream ? AbortSignal.any([signal, upstream]) : signal };
}

export async function waitForStopObservation(delay, { shutdown, relay, webhook }) {
  const timer = new AbortController();
  try {
    return await Promise.race([
      shutdown, sleep(delay, 'poll', { signal: timer.signal }), relay,
      webhook?.then(() => 'webhook'),
    ].filter(Boolean));
  } finally {
    timer.abort();
  }
}
