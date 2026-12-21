"""Isolated two-card pilot. Never connect to an existing board."""

import argparse
import json
import os
import subprocess as sp
import sys
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

HERE = Path(__file__).resolve().parent
GOOD = "def add(a,b):\n    return a+b\n"
BAD = GOOD.replace("+", "-")
TEST = "from calc import add\nassert add(3,2)==5\n"
MODEL = "gpt-6.2-sol"


def replay(code):
    if code != GOOD:
        raise ValueError("Unexpected patch")
    with tempfile.TemporaryDirectory() as work:
        p = Path(work)
        (p / "calc.py").write_text(BAD)
        (p / "test.py").write_text(TEST)
        patch = "--- a/calc.py\n+++ b/calc.py\n@@ -1,2 +1,2 @@\n def add(a,b):\n-    return a-b\n+    return a+b\n"
        sp.run(["git", "apply", "-"], cwd=p, input=patch, text=True, check=True)
        if (p / "calc.py").read_text() != code:
            raise ValueError("Replay mismatch")
        sp.run([sys.executable, "test.py"], cwd=p, check=True)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--source", choices=["e2b", "daytona"])
    parser.add_argument("--warm", action="store_true")
    parser.add_argument("--fixture", action="store_true")
    parser.add_argument("--cancel", action="store_true")
    args = parser.parse_args()
    if args.cancel and not args.fixture:
        parser.error("Cancel test requires fixture")
    if args.fixture and args.source:
        parser.error("Fixtures are offline")
    with ExitStack() as stack:
        root = Path(stack.enter_context(tempfile.TemporaryDirectory()))
        os.environ["HERMES_HOME"] = str(root / "board")
        from hermes_cli import kanban_db as kb
        from hermes_cli.kanban_db_connect import connect
        from hermes_cli.kanban_db_dispatch import dispatch_once

        kb.init_db()
        db = connect()
        stack.callback(db.close)
        count = 2 if args.source else 1
        started = time.monotonic()
        jobs = {}
        stats = {
            "source": args.source,
            "fixture": args.fixture,
            "model": MODEL,
            "calls": [],
        }
        for i in range(count):
            p = root / str(i)
            p.mkdir()
            (p / "calc.py").write_text(BAD)
            (p / "test.py").write_text(TEST)
            kb.create_task(
                db,
                title="Fix add in calc.py",
                body="Change a-b to a+b in calc.py only. Run python3 test.py and mark the card done.",
                workspace_kind="dir",
                workspace_path=str(p),
                assignee="default",
                model_override=MODEL,
                provider_override="openai-codex",
            )

        def spawn(task, workspace, board=None):
            child = (
                stack.enter_context(
                    sp.Popen(
                        ["node", "lane.mjs"],
                        cwd=HERE,
                        text=True,
                        stdin=sp.PIPE,
                        stdout=sp.PIPE,
                    )
                )
                if not jobs
                else next(iter(jobs.values()))[1]
            )
            jobs[task.id] = (task, child, Path(workspace))
            return child.pid

        dispatch_once(db, spawn_fn=spawn, max_spawn=count, max_in_progress=count)
        if len(jobs) != count:
            raise RuntimeError("Unexpected dispatch")
        child = next(iter(jobs.values()))[1]

        def send(**obj):
            print(json.dumps(obj), file=child.stdin, flush=True)

        def read():
            return json.loads(child.stdout.readline())

        def grant(key):
            old = jobs[key][0]
            now = kb.get_task(db, key)
            if not (
                now.status == "running"
                and now.current_run_id == old.current_run_id
                and now.claim_expires
                and now.claim_expires > time.time()
                and now.claim_lock
                and now.claim_lock == old.claim_lock
            ):
                raise PermissionError("Claim no longer active")
            return old.current_run_id

        send(source=args.source, warm=args.warm, jobs=list(jobs))
        leases = read()
        stats["leases"] = leases
        models = {}
        if not args.fixture:
            for item in leases:
                key = item["id"]
                grant(key)
                models[key] = stack.enter_context(
                    sp.Popen(
                        [sys.executable, str(HERE / "edit.py")],
                        stdout=sp.PIPE,
                        stderr=sp.PIPE,
                        text=True,
                        env={
                            k: v
                            for k, v in os.environ.items()
                            if k in ("HOME", "PATH", "CODEX_HOME")
                        },
                    )
                )
        for index, lease in enumerate(leases):
            key = lease["id"]
            grant(key)
            code = GOOD
            if not args.fixture:
                result = models[key]
                output, errors = result.communicate(timeout=90)
                stats["calls"].append(json.loads(errors.splitlines()[-1]))
                if result.returncode or output != GOOD:
                    raise RuntimeError("Model validation failed")
                code = output
            grant(key)
            if lease["name"] == "overflow":
                send(run=True, id=key, code=code)
                if read() != {"checkpoint": key}:
                    raise ValueError("Checkpoint mismatch")
                grant(key)
                send(grant=key)
                if read() != {"restore": key}:
                    raise ValueError("Restore mismatch")
                grant(key)
                send(grant=key)
                stats["cloud"] = read()
            else:
                if index or lease["name"] != "local":
                    raise ValueError("Unexpected lease")
                (jobs[key][2] / "calc.py").write_text(code)
                sp.run([sys.executable, "test.py"], cwd=jobs[key][2], check=True)
            replay(code)
        if not args.source:
            send(run=False)
        for key in jobs:
            run = grant(key)
            if args.cancel:
                if not kb.block_task(
                    db, key, reason="Operator stopped", expected_run_id=run
                ):
                    raise AssertionError("Block failed")
                try:
                    grant(key)
                except PermissionError:
                    print("Blocked card rejected stale claim")
                    return
                raise AssertionError("Blocked claim accepted")
            if not kb.complete_task(
                db, key, summary="Clean replay passed", expected_run_id=run
            ):
                raise RuntimeError("Completion refused")
            try:
                grant(key)
            except PermissionError:
                continue
            raise AssertionError("Stale claim accepted")
        stats["elapsedMs"] = round(1000 * (time.monotonic() - started))
        print(json.dumps(stats))


if __name__ == "__main__":
    main()
