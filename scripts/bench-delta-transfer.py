"""Measure fabric-sync pushes between local stores. Uses only Python's standard library."""

import argparse
import collections
from contextlib import closing
import json
import math
import os
from pathlib import Path
import random
import resource
import sqlite3
import subprocess
import tempfile
import time


def child_cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def data_objects(store):
    with closing(sqlite3.connect(store / "catalog.sqlite")) as db:
        return {
            store / "objects" / key.hex()[:2] / key.hex()
            for (key,) in db.execute("SELECT DISTINCT chunk_id FROM snapshot_chunks WHERE role=1")
        }


def sample(root, binary, profile, original, baseline):
    tree = root / "source" / "app"
    tree.mkdir(parents=True)
    target = root / "target"
    dest = root / "dest" / "app"
    source = tree / "edit.bin"
    source.write_bytes(original)
    env = dict(os.environ, FABRIC_SYNC_HOME=str(root / "sender"),
               FABRIC_SYNC_CHUNK_PROFILE=profile, GIT_CONFIG_GLOBAL=os.devnull,
               GIT_CONFIG_NOSYSTEM="1")
    env.pop("FABRIC_SYNC_FAULT", None)
    measurements = {}
    seen = set()
    current = set()
    for phase in ("cold", "repeat", "edit", "corrupt"):
        if phase == "edit":
            with source.open("r+b") as out:
                offset = len(original) // 2
                out.seek(offset)
                out.write(bytes([original[offset] ^ 1]))
        if phase == "corrupt":
            damaged = max(current, key=lambda p: p.stat().st_size)
            with damaged.open("r+b") as out:
                out.seek(-1, os.SEEK_END)
                byte = out.read(1)[0]
                out.seek(-1, os.SEEK_END)
                out.write(bytes([byte ^ 1]))
            head = (target / "heads" / "app").read_bytes()
        cpu = child_cpu()
        start = time.monotonic()
        run = subprocess.run([binary, "push", target, "--tree", tree, "--json"],
                             env=env, capture_output=True, check=False)
        wall = time.monotonic() - start
        cpu = child_cpu() - cpu
        if phase == "corrupt":
            assert run.returncode != 0 and b"corrupt" in run.stderr, run
            assert (target / "heads" / "app").read_bytes() == head
            assert data_objects(target / "store") == seen
            measurements[phase] = (None, None, 1000 * cpu, 1000 * wall)
            break
        run.check_returncode()
        report = json.loads(run.stdout)["sync"]
        store = target / "store"
        paths = data_objects(store)
        added = paths - seen
        seen = paths
        with closing(sqlite3.connect(store / "catalog.sqlite")) as db:
            key = bytes.fromhex(report["snapshot"])
            manifest = db.execute("SELECT manifest_len FROM snapshots WHERE id=?", (key,)).fetchone()[0]
            current = {
                store / "objects" / chunk.hex()[:2] / chunk.hex()
                for (chunk,) in db.execute(
                    "SELECT chunk_id FROM snapshot_chunks WHERE role=1 AND snapshot_id=?", (key,))
            }
        payload = sum(p.stat().st_size for p in added)
        assert report["objects_sent"] == len(added)
        assert report["bytes_sent"] == payload + manifest
        measurements[phase] = (payload, report["bytes_sent"], 1000 * cpu, 1000 * wall)
        if phase == "repeat":
            assert not added
        if phase == "edit":
            if profile == "delta":
                assert payload * 3 < measurements["cold"][0]
            subprocess.run([binary, "pull", target, "--tree", dest, "--json"],
                           env=dict(env, FABRIC_SYNC_HOME=str(root / "reader")),
                           check=True, capture_output=True)
            assert (dest / source.name).read_bytes() == source.read_bytes()
            if baseline:
                break  # Only the revised receiver promises to reject a damaged cache hit.
    return measurements


def quantiles(values):
    if all(value is None for value in values):
        return "refused"
    values = sorted(values)
    return [round(values[math.ceil(q * len(values)) - 1], 2) for q in (0.5, 0.95)]


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--baseline", type=Path)
    parser.add_argument("--runs", type=int, default=10)
    args = parser.parse_args()
    if args.runs < 1 or not __debug__:
        parser.error("run at least once and keep Python assertions enabled")
    cases = [("default", args.binary, "default"), ("delta", args.binary, "delta")]
    if args.baseline:
        cases.append(("before", args.baseline, "default"))
    results = collections.defaultdict(list)
    raw = random.Random(23).randbytes(6 << 20)
    for kind, data in [("binary", raw), ("six_bit", raw.translate(bytes(i % 64 for i in range(256))))]:
        for _ in range(args.runs):
            for label, binary, profile in cases:
                with tempfile.TemporaryDirectory(prefix="delta") as tmp:
                    trial = sample(Path(tmp).resolve(), binary, profile, data, label == "before")
                    for phase, row in trial.items():
                        results[kind, label, phase].append(row)
            cases.append(cases.pop(0))
    print("kind profile phase n [p50, p95] data_bytes total_bytes cpu_ms wall_ms")
    for key, rows in sorted(results.items()):
        print(*key, len(rows), *(quantiles(column) for column in zip(*rows)))
