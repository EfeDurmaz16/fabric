// Inventory and database paths belong to the operator, outside the request.
import { createHash } from "node:crypto";
import { DatabaseSync } from "node:sqlite";

const nodeId = /^fab1[a-z2-7]{51}[aq]$/;
const maxAgeMs = 60_000;

export function chooseWorker(databasePath, authority, inventory, request, now = Date.now()) {
  if (typeof databasePath !== "string" || !databasePath.trim() || databasePath === ":memory:" || databasePath.startsWith("file:")) {
    throw new Error("Use a persistent filesystem path for worker bindings");
  }
  if (!nodeId.test(authority) || inventory?.authority !== authority ||
      inventory.capability !== request.capability || !Number.isSafeInteger(inventory.observedAtMs) ||
      inventory.observedAtMs > now || now - inventory.observedAtMs >= maxAgeMs ||
      !Array.isArray(inventory.workers) || !inventory.workers.length ||
      inventory.workers.some((id) => typeof id !== "string" || !nodeId.test(id))) {
    throw new Error("Invalid, stale or empty operator inventory");
  }
  const workers = [...new Set(inventory.workers)].sort();
  const members = JSON.stringify(workers);
  const identity = JSON.stringify([authority, request.parent, request.capability, request.input, request.output]);
  const key = createHash("sha256").update(identity).digest("hex");
  const db = new DatabaseSync(databasePath);
  try {
    db.exec("PRAGMA busy_timeout = 5000");
    db.exec("PRAGMA synchronous = FULL");
    db.exec("BEGIN IMMEDIATE");
    db.exec("CREATE TABLE IF NOT EXISTS bindings (request TEXT PRIMARY KEY, members TEXT NOT NULL, worker TEXT NOT NULL)");
    const previous = db.prepare("SELECT members, worker FROM bindings WHERE request = ?").get(key);
    if (previous && (previous.members !== members || !workers.includes(previous.worker))) {
      throw new Error("Approved pool changed for this request; refusing to repin");
    }
    const worker = previous?.worker ?? workers[Number(BigInt("0x" + key.slice(0, 16)) % BigInt(workers.length))];
    if (!previous) {
      db.prepare("INSERT INTO bindings (request, members, worker) VALUES (?, ?, ?)").run(key, members, worker);
    }
    db.exec("COMMIT");
    return worker;
  } finally {
    db.close();
  }
}
