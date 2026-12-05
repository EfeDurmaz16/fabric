"""Reconcile one pool snapshot into a durable Capsule intent outbox.

Run python3 scripts/reconcile_pool.py STATE.sqlite SNAPSHOT.json. The consumer
must deduplicate operation keys and report each enrolled worker's create key.
verified_absent contains original create keys whose absence is final: the
dispatcher has closed the create and verified no resource can still appear.
An in-flight create or a transient lookup miss must not be reported here.
Losing contact with an enrolled worker retains its capacity reservation.
Consumers must cordon and recheck active claims before performing a drain.
Snapshots are complete, monotonic observations from a trusted pool owner.
There is one job slot per worker. No provider calls are made by this command.
"""

import argparse
import hashlib
import json
import sqlite3
import sys
from pathlib import Path


def number(value, name):
    if type(value) is not int or value < 0:
        raise ValueError(f"{name} must be a nonnegative integer")
    return value


def labels(value):
    if not isinstance(value, dict) or not all(
        isinstance(k, str) and isinstance(v, str) for k, v in value.items()
    ):
        raise ValueError("expected string labels")
    return value


def reconcile(db, snapshot):
    pool = snapshot["pool"]
    if not isinstance(pool, str) or not pool:
        raise ValueError("missing pool")
    revision = number(snapshot["revision"], "revision")
    minimum = number(snapshot["min_warm"], "min_warm")
    maximum = number(snapshot["maximum"], "maximum")
    unit_cost = number(snapshot["worker_cost_units"], "worker_cost_units")
    budget = number(snapshot["budget_units"], "budget_units")
    if unit_cost:
        budget_cap = budget // unit_cost
    else:
        budget_cap = maximum
    grace = number(snapshot["idle_grace_seconds"], "idle_grace_seconds")
    if minimum > maximum:
        raise ValueError("min_warm exceeds maximum")
    maximum = min(maximum, budget_cap)
    offered = labels(snapshot["labels"])
    queued = sum(labels(req).items() <= offered.items()
                 for req in snapshot["queued"].values())
    workers = snapshot["workers"]
    idle = {}
    for key, worker in workers.items():
        if worker["state"] == "idle":
            idle[key] = number(worker["idle_seconds"], "idle_seconds")
        elif worker["state"] not in ("busy", "starting", "draining", "unknown"):
            raise ValueError("unknown worker state")

    digest = hashlib.sha256(json.dumps(snapshot, sort_keys=True).encode()).hexdigest()
    with db:
        db.execute("BEGIN IMMEDIATE")
        db.execute("CREATE TABLE IF NOT EXISTS observations "
                   "(pool TEXT PRIMARY KEY, revision INTEGER, digest TEXT)")
        db.execute("CREATE TABLE IF NOT EXISTS intents "
                   "(key TEXT PRIMARY KEY, pool TEXT, action TEXT, worker TEXT, done INTEGER)")
        if not db.execute("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='enrolled'").fetchone():
            db.execute("CREATE TABLE enrolled (pool TEXT, worker TEXT, PRIMARY KEY(pool, worker))")
            # Older journals recorded enrollment as completion of the create.
            # Keep uncertain resources until the dispatcher proves absence.
            db.execute("INSERT INTO enrolled SELECT pool,key FROM intents AS c "
                       "WHERE action='sandbox.create' AND done=1 AND NOT EXISTS "
                       "(SELECT 1 FROM intents WHERE pool=c.pool AND action='drain' AND done=1 AND worker=c.key)")
        previous = db.execute("SELECT revision,digest FROM observations WHERE pool=?",
                              (pool,)).fetchone()
        if previous and (revision < previous[0] or
                         (revision == previous[0] and digest != previous[1])):
            raise ValueError("stale or conflicting snapshot")
        for key in workers:
            db.execute("INSERT OR IGNORE INTO enrolled VALUES (?,?)", (pool, key))
            db.execute("UPDATE intents SET done=1 WHERE pool=? AND action='sandbox.create' "
                       "AND key=?", (pool, key))
        for key in snapshot["verified_absent"]:
            if key in workers:
                raise ValueError("absent worker also present")
            db.execute("DELETE FROM enrolled WHERE pool=? AND worker=?", (pool, key))
            db.execute("UPDATE intents SET done=1 WHERE pool=? AND action='sandbox.create' "
                       "AND key=?", (pool, key))
            db.execute("UPDATE intents SET done=1 WHERE pool=? AND action='drain' AND worker=?",
                       (pool, key))

        def pending():
            return db.execute("SELECT key,action,worker FROM intents WHERE pool=? AND done=0 "
                              "ORDER BY key", (pool,)).fetchall()

        outstanding = pending()
        opening = sum(action == "sandbox.create" for _, action, _ in outstanding)
        drains = {worker for _, action, worker in outstanding if action == "drain"}
        drains.update(key for key, worker in workers.items() if worker["state"] == "draining")
        available = len(idle.keys() - drains) + opening + sum(
            worker["state"] == "starting" and key not in drains for key, worker in workers.items()
        )
        desired = max(minimum, queued)
        enrolled = {row[0] for row in db.execute("SELECT worker FROM enrolled WHERE pool=?", (pool,))}
        occupied = len(enrolled | drains) + opening
        creates = min(max(0, maximum - occupied), max(0, desired - available))
        eligible = sorted((key for key in idle.keys() - drains if idle[key] >= grace),
                          key=lambda key: (-idle[key], key))
        excess = max(available - desired, occupied - maximum - len(drains), 0)
        operations = [("sandbox.create", None)] * creates
        operations.extend(("drain", key) for key in eligible[:excess])
        for index, (action, worker) in enumerate(operations):
            key = hashlib.sha256(json.dumps([pool, revision, index, action, worker]).encode()).hexdigest()
            db.execute("INSERT INTO intents VALUES(?,?,?,?,0)", (key, pool, action, worker))
        db.execute("INSERT OR REPLACE INTO observations VALUES(?,?,?)", (pool, revision, digest))
        return [dict(key=k, pool=pool, action=a, worker=w) for k, a, w in pending()
                if a != "drain" or workers.get(w, {}).get("state") not in ("busy", "starting", "unknown")]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("database")
    parser.add_argument("snapshot", type=Path)
    args = parser.parse_args()
    with sqlite3.connect(args.database) as connection:
        snapshot = json.load(sys.stdin) if args.snapshot == Path("-") else json.loads(args.snapshot.read_text())
        print(json.dumps(reconcile(connection, snapshot), indent=2))
