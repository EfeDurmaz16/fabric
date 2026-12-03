#!/usr/bin/env python3
"""Reserve a bounded number of distinct managed creates on one local authority."""
import argparse
import hashlib
import json
from pathlib import Path
import sqlite3
import subprocess
import sys


def transition(args, db):
    db.execute("BEGIN IMMEDIATE")
    db.execute("CREATE TABLE IF NOT EXISTS pools (pool TEXT PRIMARY KEY, ceiling INTEGER NOT NULL)")
    db.execute("""CREATE TABLE IF NOT EXISTS reservations (
        pool TEXT, operation TEXT, request TEXT NOT NULL, state TEXT NOT NULL,
        PRIMARY KEY(pool, operation))""")
    if args.action == "init":
        if args.limit < 0:
            raise ValueError("limit must be nonnegative")
        db.execute("INSERT OR IGNORE INTO pools VALUES (?, ?)", (args.pool, args.limit))
    row = db.execute("SELECT ceiling FROM pools WHERE pool=?", (args.pool,)).fetchone()
    if row is None:
        raise ValueError("unknown pool")
    if args.action == "init":
        if row[0] != args.limit:
            raise ValueError("pool already has a different limit")
        return
    key = (args.pool, args.operation)
    prior = db.execute("SELECT request, state FROM reservations WHERE pool=? AND operation=?", key).fetchone()
    if args.action == "reserve":
        if args.estimated_cost_microusd < 0:
            raise ValueError("estimate must be nonnegative")
        request = json.dumps([str(Path(args.repo).resolve()), args.goal, args.harness,
                              args.estimated_cost_microusd])
        if prior:
            if prior[0] != request or prior[1] == "released":
                raise ValueError("operation already used")
            return
        used, = db.execute("SELECT COUNT(*) FROM reservations WHERE pool=? AND state!='released'",
                           (args.pool,)).fetchone()
        if used >= row[0]:
            raise ValueError("pool submission limit reached")
        db.execute("INSERT INTO reservations VALUES (?, ?, ?, 'reserved')", (*key, request))
        return
    if not prior:
        raise ValueError("unknown reservation")
    if args.action == "release":
        if prior[1] == "submitted":
            raise ValueError("submitted reservations cannot be released")
        db.execute("UPDATE reservations SET state='released' WHERE pool=? AND operation=?", key)
        return
    if prior[1] == "released":
        raise ValueError("reservation already released")
    db.execute("UPDATE reservations SET state='submitted' WHERE pool=? AND operation=?", key)
    repo, goal, harness, _estimate = json.loads(prior[0])
    operation = hashlib.sha256(json.dumps(key).encode()).hexdigest()
    return ["fabric", "managed", "create", "--repo", repo, "--goal", goal, "--harness",
            harness, "--operation-key", "experiment-" + operation]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--ledger", required=True)
    parser.add_argument("--pool", required=True)
    actions = parser.add_subparsers(dest="action", required=True)
    actions.add_parser("init").add_argument("--limit", required=True, type=int)
    reserve = actions.add_parser("reserve")
    reserve.add_argument("--repo", required=True)
    reserve.add_argument("--goal", required=True)
    reserve.add_argument("--harness", required=True)
    reserve.add_argument("--estimated-cost-microusd", type=int, default=0)
    for action in [reserve, actions.add_parser("release"), actions.add_parser("submit")]:
        action.add_argument("--operation", required=True)
    args = parser.parse_args()
    if args.ledger == ":memory:":
        parser.error("provide a persistent ledger path")
    try:
        with sqlite3.connect(args.ledger, timeout=30) as db:
            command = transition(args, db)
        if command:
            return subprocess.run(command, check=False).returncode
    except (sqlite3.Error, OSError, ValueError) as error:
        print(error, file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
