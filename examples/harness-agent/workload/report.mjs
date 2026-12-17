// Direct arm of the ten-task Capsule usage pilot. The ten modules and
// schema share one file here so workers do not need a checkout.

// Capsule JobStatusResult fields plus an observed timestamp atMs.
// Observed compute time and example rates estimate spend, not actual invoices.
// All APIs are synchronous, pure and do not modify their inputs.
export const statuses = ['queued', 'running', 'succeeded', 'failed', 'cancelled'];
export const terminal = ['succeeded', 'failed', 'cancelled'];
export const sample = [
  {provider: 'ecs', id: 'a', status: 'queued', atMs: 0},
  {provider: 'ecs', id: 'a', status: 'running', atMs: 1000},
  {provider: 'ecs', id: 'a', status: 'succeeded', atMs: 2400},
];

export function identity(row) {
  return JSON.stringify([row.provider, row.id]);
}

export function normalize(row) {
  if (row === null || typeof row !== 'object') {
    throw new TypeError('Expected an observation object');
  }

  const { provider, id, status, atMs } = row;
  if (
    typeof provider !== 'string' || provider.trim() === '' ||
    typeof id !== 'string' || id.trim() === '' ||
    !statuses.includes(status) ||
    !Number.isSafeInteger(atMs) || atMs < 0
  ) {
    throw new TypeError('Invalid observation');
  }

  return { provider, id, status, atMs };
}

export function histories(rows) {
  const groups = new Map();

  for (const row of rows) {
    const normalized = normalize(row);
    const key = identity(normalized);
    if (!groups.has(key)) {
      groups.set(key, []);
    }
    groups.get(key).push(normalized);
  }

  return Array.from(groups.values(), (group) =>
    group.sort((a, b) => a.atMs - b.atMs)
  );
}

export function latest(rows) {
  const newestByIdentity = new Map();

  for (const row of rows) {
    const normalized = normalize(row);
    const key = identity(normalized);
    const previous = newestByIdentity.get(key);

    if (previous === undefined || normalized.atMs >= previous.atMs) {
      newestByIdentity.set(key, normalized);
    }
  }

  return newestByIdentity;
}

export function durations(rows) {
  const runtimeByIdentity = new Map();

  for (const history of histories(rows)) {
    let startedAtMs = null;
    let runtimeMs = null;

    for (const event of history) {
      if (startedAtMs === null) {
        if (event.status === 'running') {
          startedAtMs = event.atMs;
        }
      } else if (terminal.includes(event.status)) {
        runtimeMs = event.atMs - startedAtMs;
        break;
      }
    }

    runtimeByIdentity.set(identity(history[0]), runtimeMs);
  }

  return runtimeByIdentity;
}

export function outcomes(rows) {
  const jobs = latest(rows);
  const counts = {total: jobs.size, active: 0, succeeded: 0, failed: 0, cancelled: 0};

  for (const {status} of jobs.values()) {
    counts[terminal.includes(status) ? status : 'active'] += 1;
  }

  return counts;
}

export function costs(rows, rates) {
  let micros = 0;
  let unknown = 0;

  for (const [key, milliseconds] of durations(rows)) {
    const [provider] = JSON.parse(key);

    if (milliseconds === null || !Object.hasOwn(rates, provider)) {
      unknown += 1;
      continue;
    }

    micros += Math.ceil(milliseconds / 1000) * rates[provider];
  }

  return { micros, unknown };
}

export function summary(rows) {
  const counts = outcomes(rows);
  let runtimeMs = 0;
  let measured = 0;

  for (const duration of durations(rows).values()) {
    if (duration !== null) {
      runtimeMs += duration;
      measured += 1;
    }
  }

  return {counts, runtimeMs, measured};
}

export function text(rows, rates) {
  const { counts, runtimeMs } = summary(rows);
  const { micros, unknown } = costs(rows, rates);
  const dollars = (micros / 1_000_000).toFixed(6);

  return `Jobs ${counts.total} | Active ${counts.active} | Failed ${counts.failed} | Runtime ${runtimeMs} ms | Estimate $${dollars} | Unknown ${unknown}`;
}

export function json(rows, rates) {
  return JSON.stringify({
    version: 1,
    usage: summary(rows),
    estimate: costs(rows, rates),
  });
}
