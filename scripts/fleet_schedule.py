"""Rank a fleet manifest's next wave offline. Requires Python 3.11+ and Fabric."""
import argparse
from graphlib import CycleError, TopologicalSorter
from hashlib import sha256
import json
import os
from pathlib import Path
import subprocess
import tempfile
import tomllib


def require(condition, message):
    if not condition:
        raise ValueError(message)


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), "duplicate JSON key")
    return obj


def preview(path):
    # Only call the offline command. Never log native diagnostics or goal text.
    result = subprocess.run(
        [os.environ.get("FABRIC_BIN", "fabric"), "run", path.absolute(), "--plan", "--json"],
        capture_output=True, timeout=30,
    )
    require(result.returncode == 0, "Fabric rejected manifest, check run --plan locally")
    return json.loads(result.stdout)


def pool(route):
    # Neither automatic nor overflow promises a particular machine.
    return route["node"] or "automatic"


def template(digest, placements):
    return {
        "schema": 1, "manifest_sha256": digest,
        "free_slots": {pool(p): 0 for p in placements},
        "goals": [{"after": [], "estimate_ms": None, "state": "held"} for _ in placements],
    }


def schedule(snapshot, digest, placements):
    expected = template(digest, placements)
    require(type(snapshot) is dict and snapshot.keys() == expected.keys()
            and type(snapshot["schema"]) is int and snapshot["schema"] == 1,
            "expected a schedule snapshot v1")
    require(snapshot["manifest_sha256"] == digest, "manifest changed, review a new template")
    slots, goals = snapshot["free_slots"], snapshot["goals"]
    require(type(slots) is dict and slots.keys() == expected["free_slots"].keys()
            and all(type(n) is int and 0 <= n <= 1000 for n in slots.values()),
            "supply 0 to 1000 free slots for each placement pool")
    require(type(goals) is list and len(goals) == len(placements), "goal count mismatch")
    graph = {}
    children = [[] for _ in goals]
    for i, goal in enumerate(goals):
        require(type(goal) is dict and goal.keys() == expected["goals"][i].keys(),
                f"invalid fields for goal {i}")
        require(goal["state"] in ("approved", "held", "running", "done", "failed"),
                f"invalid state for goal {i}")
        ms, after = goal["estimate_ms"], goal["after"]
        require(type(ms) is int and 0 < ms <= 2**53 // len(goals),
                f"expected positive integer milliseconds for goal {i}")
        require(type(after) is list and all(type(j) is int and 0 <= j < len(goals) for j in after)
                and len(after) == len(set(after)), f"invalid predecessors for goal {i}")
        graph[i] = after
        for j in after:
            children[j].append(i)

    order = list(TopologicalSorter(graph).static_order())
    reachable = {}
    rows = [{} for _ in goals]
    for i in order:
        state, route = goals[i]["state"], placements[i]
        waiting = [j for j in graph[i] if goals[j]["state"] != "done"]
        require(not waiting or state in ("approved", "held"),
                f"goal {i} started before a dependency finished")
        reachable[i] = state not in ("held", "failed") and all(reachable[j] for j in graph[i])
        reason = state
        if state == "approved":
            reason = "dependency" if waiting else "ready"
        rows[i] = {**route, "state": state, "waiting_for": waiting,
                   "estimate_ms": goals[i]["estimate_ms"], "reason": reason}

    # One next-hop pointer per goal explains the entire longest chain, even on a join.
    for i in reversed(order):
        if not reachable[i] or goals[i]["state"] == "done":
            continue
        successor = max((j for j in children[i] if reachable[j]),
                        key=lambda j: (rows[j]["path_ms"], -j), default=None)
        tail = rows[successor]["path_ms"] if successor is not None else 0
        rows[i].update(path_ms=goals[i]["estimate_ms"] + tail, next_goal=successor)

    ready = sorted((r for r in rows if r["reason"] == "ready"),
                   key=lambda r: (-r["path_ms"], r["goal_index"]))
    free, selected = slots.copy(), []
    for rank, row in enumerate(ready, 1):
        key, i = pool(row), row["goal_index"]
        row.update(rank=rank, pool=key, slots_before=free[key])
        if free[key]:
            row.update(reason="selected", manifest=f"goal-{i}.toml")
            selected.append(i)
            free[key] -= 1
        else:
            row["reason"] = "slots_taken" if slots[key] else "no_capacity"
    return {"schema": 1, "manifest_sha256": digest, "dispatch_order": selected, "goals": rows}


def child(source, row):
    i = row["goal_index"]
    # Key depends only on the original namespace and index, never rank or wave.
    namespace = sha256(source["operation_key"].encode()).hexdigest()
    values = {"version": 1, "operation_key": f"scheduled-v1:{namespace}:{i}",
              "base": source["base"], "harness": source["harness"],
              "goals": [source["goals"][i]]}
    if row["mode"] == "pin":
        values["runners"] = [row["node"]]
    for cap in ("max_capsule_goals", "max_estimated_capsule_microusd"):
        if cap in source:
            values[cap] = source[cap]

    def fields(data):
        # The v1 subset contains only strings, integers, booleans and string arrays.
        return "".join(f"{k} = {json.dumps(v, ensure_ascii=False)}\n" for k, v in data.items())

    text = fields(values)
    for route in source.get("capsule", []):
        if route["goal_index"] == i:
            text += "\n[[capsule]]\n" + fields(dict(route, goal_index=0))
    return text


def run(manifest, snapshot=None, emit=None, review=None):
    with manifest.open("rb") as f:
        raw = f.read(4 * 1024 * 1024 + 1)
    require(len(raw) <= 4 * 1024 * 1024, "manifest exceeds 4 MiB")
    digest = sha256(raw).hexdigest()
    with tempfile.TemporaryDirectory() as folder:
        # Validate the same immutable bytes we split, including aggregate Capsule limits.
        original = Path(folder) / "fleet.toml"
        original.write_bytes(raw)
        placements = preview(original)["placements"]
        source = tomllib.loads(raw.decode())
        # Refuse to drop new policy fields if the installed CLI evolves.
        require(source.keys() <= {"version", "operation_key", "base", "harness", "goals",
                                  "runners", "capsule", "max_capsule_goals",
                                  "max_estimated_capsule_microusd"}
                and all(r.keys() <= {"goal_index", "primary", "overflow", "replay_safe",
                                     "estimated_cost_microusd"} for r in source.get("capsule", [])),
                "unsupported fleet fields")
        require(source["version"] == 1 and len(source["goals"]) == len(placements)
                and all(p["goal_index"] == i and p["mode"] in ("automatic", "pin", "capsule", "overflow")
                        for i, p in enumerate(placements)), "unsupported native plan")
        if snapshot is None:
            require(emit is None, "supply a snapshot to emit")
            return template(digest, placements)
        state = json.loads(snapshot.read_bytes(), object_pairs_hook=unique)
        report = schedule(state, digest, placements)
        files = {}
        for i in report["dispatch_order"]:
            row = report["goals"][i]
            data = child(source, row).encode()
            row["sha256"] = sha256(data).hexdigest()
            files[i] = data
        serialized = json.dumps([state, report], sort_keys=True).encode()
        report["review_sha256"] = sha256(serialized).hexdigest()
        if emit is not None:
            require(review == report["review_sha256"], "review the current schedule before export")
            require(files, "no eligible work")
            for i, data in files.items():
                original.write_bytes(data)
                require(preview(original)["placements"] == [dict(placements[i], goal_index=0)],
                        "export would change placement")
            emit.mkdir(mode=0o700)
            for i, data in files.items():
                with (emit / report["goals"][i]["manifest"]).open("xb") as f:
                    os.fchmod(f.fileno(), 0o600)
                    f.write(data)
        return report


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("manifest", type=Path)
    parser.add_argument("snapshot", type=Path, nargs="?", help="omit to print a held template")
    parser.add_argument("--emit", type=Path, help="write selected manifests to a new private directory")
    parser.add_argument("--review", help="review_sha256 from the same preview")
    args = parser.parse_args()
    if (args.emit is None) != (args.review is None):
        parser.error("supply --emit and --review together")
    try:
        print(json.dumps(run(**vars(args)), indent=2))
    except CycleError:
        parser.error("dependency cycle")
    except (OSError, subprocess.SubprocessError, KeyError, TypeError, RecursionError,
            UnicodeError, json.JSONDecodeError, tomllib.TOMLDecodeError):
        parser.error("check inputs, output directory and Fabric CLI availability")
    except ValueError as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
