// One private, durable slot per operator database. A restart may retire an
// expired intent but never adopt an old grant or issue another create for it.
import { randomUUID } from "node:crypto";
import { isAbsolute } from "node:path";
import { DatabaseSync } from "node:sqlite";

function journal(path, work) {
  if (!isAbsolute(path)) throw Error("Use an absolute reserve database path");
  const db = new DatabaseSync(path);
  try {
    db.exec(`
      PRAGMA busy_timeout = 5000;
      PRAGMA synchronous = FULL;
      CREATE TABLE IF NOT EXISTS reserve (
        id TEXT PRIMARY KEY, job TEXT UNIQUE NOT NULL, intent TEXT NOT NULL,
        phase TEXT NOT NULL, retained INTEGER
      );
      CREATE UNIQUE INDEX IF NOT EXISTS single_live
        ON reserve ((1)) WHERE phase != 'removed';
    `);
    return work(db);
  } finally {
    db.close();
  }
}

const count = (v) => Number.isSafeInteger(v) && v >= 0;

function supported(policy) {
  return policy?.enforcesExpiry === true &&
    ["trust", "open", "drain", "remove"].every(k => typeof policy[k] === "function");
}

function update(path, id, phase, retained = null) {
  journal(path, db => db.prepare(
    "UPDATE reserve SET phase=?, retained=? WHERE id=? AND phase!='removed'"
  ).run(phase, retained, id));
}

async function retire(policy, intent) {
  const { path } = policy;
  // Persist before either remote operation. Both must be idempotent even for
  // a timed out create. A completed drain also fences delayed create replies.
  update(path, intent.id, "draining");
  try {
    const ack = await policy.drain(intent);
    if (ack?.id !== intent.id || ack.drained !== true) throw Error();
    const deletion = await policy.remove(intent);
    if (deletion?.id !== intent.id || deletion.removed !== true) throw Error();
    const retainedBytes = count(deletion.retainedBytes) ? deletion.retainedBytes : null;
    update(path, intent.id, "removed", retainedBytes);
    return { removed: true, retainedBytes };
  } catch {
    throw Error("Sandbox cleanup unconfirmed");
  }
}

export async function reconcileReserve(policy) {
  if (!supported(policy)) throw Error("Missing provider lifecycle capability");
  const row = journal(policy.path, db => db.prepare(
    "SELECT phase,intent FROM reserve WHERE phase!='removed'"
  ).get());
  if (!row) return { occupied: false };
  const intent = Object.freeze(JSON.parse(row.intent));
  if (policy.provider !== intent.provider || policy.trust(intent) !== true)
    throw Error("Reserve ownership unconfirmed");
  // A live broker may be using it. Only the independently enforced provider
  // expiry or a recorded close authorizes cleanup after restart.
  if (row.phase !== "draining" && Date.now() < intent.expiresAt)
    return { occupied: true, expiresAt: intent.expiresAt };
  return { occupied: false, ...await retire(policy, intent) };
}

// Called by the trusted broker only after verifying a live source grant.
// Null selects the existing on-demand callback. No second create is allowed
// after an ambiguous provider response.
export function reserveOne(route, policy) {
  if (!supported(policy) ||
      policy.provider !== route.provider ||
      !["job", "runner", "scope", "provider"].every(k =>
        typeof route[k] === "string" && route[k].trim()) ||
      policy.trust(route) !== true ||
      !count(policy.maxMicrousd) || !count(policy.quoteMicrousd) ||
      policy.quoteMicrousd > policy.maxMicrousd ||
      !count(policy.leaseMs) || policy.leaseMs < 1 || policy.leaseMs > 2_147_483_647 ||
      policy.report?.schema !== 1 ||
      !count(policy.report.suggested_extra_warm_slots) ||
      policy.report.suggested_extra_warm_slots < 1) return null;

  const { path } = policy;
  const { job, runner, scope, provider } = route;
  const intent = Object.freeze({
    id: randomUUID(), job, runner, scope, provider,
    expiresAt: Date.now() + policy.leaseMs,
    maxMicrousd: policy.maxMicrousd,
  });
  const inserted = journal(path, db => {
    const added = db.prepare(
      "INSERT INTO reserve(id,job,intent,phase) VALUES(?,?,?,'pending') ON CONFLICT DO NOTHING"
    ).run(intent.id, job, JSON.stringify(intent));
    if (!added.changes && db.prepare("SELECT id FROM reserve WHERE job=?").get(job))
      throw Error("Reserve job already recorded");
    return added.changes;
  });
  if (!inserted) return null;

  let opened = false;
  return async () => {
    if (opened) throw Error("Reserve already opened");
    opened = true;
    try {
      if (Date.now() >= intent.expiresAt) throw Error();
      const lease = await policy.open(intent);
      if (lease?.id !== intent.id || lease.env == null ||
          lease.expiresAt !== intent.expiresAt || Date.now() >= intent.expiresAt)
        throw Error();
      return {
        get env() {
          if (Date.now() >= intent.expiresAt) throw Error("Reserve expired");
          return lease.env;
        },
        cleanup: () => retire(policy, intent),
      };
    } catch {
      update(path, intent.id, "draining");
      throw Error("Reserve creation unconfirmed");
    }
  };
}
