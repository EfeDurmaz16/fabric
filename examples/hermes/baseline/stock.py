"""Run from pinned Hermes checkout via its venv Python."""
# Install the isolated environment before importing Hermes.

import json
import os
import subprocess as sp
import sys
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

import psutil

src = Path.cwd()
sys.path.insert(0, str(src))
out = Path(__file__).resolve().parent
stack = ExitStack()
root = Path(stack.enter_context(tempfile.TemporaryDirectory())).resolve()
codex = os.getenv("CODEX_HOME", str(Path.home() / ".codex"))
model = "gpt-6.2-sol"
os.environ.clear()
os.environ.update(
    HOME=str(root),
    HERMES_HOME=str(root / ".hermes"),
    PATH=f"{src}/.venv314/bin:/opt/homebrew/bin:/usr/bin:/bin",
    CODEX_HOME=codex,
)
from hermes_cli.auth_codex import (
    _codex_access_token_is_expiring,
    _import_codex_cli_tokens,
    _save_codex_tokens,
)

tokens = _import_codex_cli_tokens()
assert tokens and not _codex_access_token_is_expiring(tokens["access_token"], 1800)
_save_codex_tokens(tokens)
del tokens, os.environ["CODEX_HOME"]
home = root / ".hermes"
(home / "config.yaml").write_text(
    f"model:\n  default: {model}\n  provider: openai-codex\nkanban:\n  dispatch_in_gateway: false\n"
)
from hermes_cli import kanban_db as kb
from hermes_cli.kanban_db_dispatch import dispatch_once

kb.init_db()
from hermes_cli.kanban_db_connect import connect

db = connect()


def launch():
    return sp.Popen(
        ["hermes", "gateway", "run"],
        cwd=root,
        stdout=log,
        stderr=log,
        start_new_session=True,
    )


log = stack.enter_context((root / "gateway.log").open("a"))


def owned(child):
    try:
        return child.environ().get("HOME") == str(root)
    except (psutil.NoSuchProcess, psutil.AccessDenied):
        return False


def stop(p):
    if p.poll() is None:
        assert owned(psutil.Process(p.pid))
        p.terminate()
        p.wait(timeout=10)


def run(case):
    owner = launch()
    try:
        time.sleep(6)
        assert owner.poll() is None, "gateway stopped"
        tasks = {}
        for i in range(2 if case == "saturation" else 1):
            work = root / f"{case}{i}"
            work.mkdir()
            (work / "calc.py").write_text("def add(a,b):\n    return a-b\n")
            (work / "test.py").write_text("from calc import add\nassert add(3,2)==5\n")
            task = kb.create_task(
                db,
                title="Fix add in calc.py",
                body="Change a-b to a+b in calc.py only. Run python3 test.py and mark the card done.",
                workspace_kind="dir",
                workspace_path=str(work),
                assignee="default",
                model_override=model,
                provider_override="openai-codex",
            )
            tasks[task] = work
        start = time.monotonic()
        tick = start
        events = []
        seen = {}
        lost = False
        while time.monotonic() - start < 145:
            if (
                time.monotonic() >= tick
                and (not seen or case != "normal")
                and len({ev[3] for ev in events if len(ev) > 3 and ev[3]}) < 2
            ):
                dispatch_once(
                    db,
                    max_spawn=1,
                    max_in_progress=1,
                    failure_limit=2 if case == "loss" else 1,
                )
                tick = time.monotonic() + 1
            for key, work in tasks.items():
                t = kb.get_task(db, key)
                edited = "a+b" in (work / "calc.py").read_text().replace(" ", "")
                state = [t.status, t.current_run_id, edited]
                if seen.get(key) != state:
                    events.append([round(time.monotonic() - start, 3), key, *state])
                    print(events[-1], flush=True)
                    seen[key] = state
                if case == "loss" and edited and not lost:
                    executors = [
                        c
                        for c in psutil.Process(owner.pid).children(recursive=True)
                        if owned(c) and "agent.managed_worker" in c.cmdline()
                    ]
                    assert len(executors) == 1, len(executors)
                    executors[0].kill()
                    executors[0].wait(timeout=5)
                    lost = True
                    events.append(
                        [round(time.monotonic() - start, 3), key, "executor_lost"]
                    )
            if all(s[0] in ("blocked", "review", "done") for s in seen.values()):
                break
            time.sleep(0.025)
        tests = [
            sp.run(
                [sys.executable, "test.py"], cwd=p, capture_output=True, check=False
            ).returncode
            == 0
            for p in tasks.values()
        ]
        print(tests)
        with (out / "records.jsonl").open("a") as f:
            print(
                json.dumps(
                    {
                        "case": case,
                        "model": model,
                        "events": events,
                        "tests": tests,
                        "loss": lost,
                    }
                ),
                file=f,
            )
    finally:
        children = [c for c in psutil.Process().children(recursive=True) if owned(c)]
        stop(owner)
        for child in children:
            try:
                child.terminate()
            except psutil.NoSuchProcess:
                pass
        psutil.wait_procs(children, timeout=5)


try:
    for case in sys.argv[1:]:
        run(case)
finally:
    time.sleep(1)
    db.close()
    stack.close()
