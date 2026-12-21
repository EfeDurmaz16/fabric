"""One isolated Hermes board, one run and two Fabric attempts."""

import json
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path


def main(root):
    os.environ["HERMES_HOME"] = str(root / "board")
    from hermes_cli import kanban_db as kb
    from hermes_cli.kanban_db_connect import connect
    from hermes_cli.kanban_db_dispatch import dispatch_once

    kb.init_db()
    db = connect()
    key = kb.create_task(
        db,
        title="Fix add then implement twice using add",
        body="Synthetic two-turn arithmetic test",
        workspace_kind="dir",
        workspace_path=str(root),
        assignee="default",
        model_override="gpt-6.2-sol",
        provider_override="openai-codex",
    )
    handles = []

    def spawn(task, workspace, board=None):
        if handles or task.id != key:
            raise ValueError("unexpected card")
        child = subprocess.Popen(
            ["node", "session.mjs", key, str(task.current_run_id)],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
            env={**os.environ, "PY": sys.executable},
        )
        handles.append((task, child))
        return child.pid

    try:
        dispatch_once(db, spawn_fn=spawn, max_spawn=1, max_in_progress=1)
        [(task, child)] = handles
        final = None
        for line in child.stdout:
            event = json.loads(line)
            now = kb.get_task(db, key)
            if not (
                now.status == "running"
                and now.current_run_id == task.current_run_id
                and now.claim_lock
                and now.claim_lock == task.claim_lock
                and now.claim_expires > time.time()
            ):
                child.stdin.close()
                raise PermissionError("claim revoked")
            if "grant" in event:
                print("ok", file=child.stdin, flush=True)
            else:
                print(line.strip(), flush=True)
                final = event
        if child.wait() or not final or not final.get("passed"):
            raise RuntimeError("session incomplete")
        if not kb.complete_task(
            db, key, expected_run_id=task.current_run_id, summary="Both edits verified"
        ):
            raise RuntimeError("completion denied")
        print(
            json.dumps(
                {
                    "card": key,
                    "run": task.current_run_id,
                    "status": kb.get_task(db, key).status,
                }
            )
        )
    finally:
        for _, child in handles:
            child.stdin.close()
            child.wait()
        db.close()


if __name__ == "__main__":
    os.chdir(Path(__file__).resolve().parent)
    with tempfile.TemporaryDirectory() as d:
        main(Path(d))
