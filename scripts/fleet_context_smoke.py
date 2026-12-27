"""Exercise a real isolated daemon with two scripted harnesses, without model calls."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import time


CODEX = """#!/bin/sh
set -eu
if [ "$1" = --version ]; then echo 'codex-cli 0.155.1'; exit; fi
if [ "$1" = login ]; then exit 0; fi
[ "$1" = exec ]
echo checkpoint > marker
echo '{"type":"thread.started","thread_id":"019f233e-bb33-7342-85fa-f2d33b14368a"}'
touch "$HOME/started"
exec sleep 45
"""

CLAUDE = r"""#!/bin/sh
set -eu
if [ "$1" = --version ]; then echo '2.1.294 (Claude Code)'; exit; fi
while [ "$#" -gt 0 ]; do
  case "$1" in
    --resume) exit 1 ;;
    --session-id) session="$2"; shift ;;
    --) printf '%s' "$2" > "$HOME/goal"; break ;;
  esac
  shift
done
cp marker "$HOME/result"
printf '{"type":"result","subtype":"success","is_error":false,"result":"ok","session_id":"%s"}\n' "$session"
"""


def wait(check):
    for _ in range(100):
        if result := check():
            return result
        time.sleep(.1)
    raise RuntimeError("timed out waiting for " + check.__name__)


def smoke(binary, root):
    for name, script in (("codex", CODEX), ("claude", CLAUDE)):
        (root / name).write_text(script)
        (root / name).chmod(0o700)
    state = root / "state"
    state.mkdir(mode=0o700)
    env = dict(HOME=str(root), FABRIC_HOME=str(state), FABRIC_BIN=str(binary),
               PATH=f"{root}:/usr/bin:/bin")

    def cli(*args):
        return json.loads(subprocess.check_output([binary, *args, "--json"], env=env, timeout=10))

    def context(*args):
        return json.loads(subprocess.check_output([
            sys.executable, "-B", Path(__file__).with_name("fleet_context.py"),
            job, review, "--target", "claude", "--snapshot", ack["ref"], *args,
        ], env=env, timeout=15))

    daemon = subprocess.Popen([binary, "serve", "--listen", "127.0.0.1:0", "--wire", "tcp-tls"],
                              env=env, cwd=root, stdout=subprocess.DEVNULL)
    job = None
    try:
        wait((state / "fabric.sock").exists)
        runner = cli("node", "id")["node"]["node"]
        made = cli("managed", "create", "--goal", "Repair the parser", "--empty", "--pin",
                   runner, "--harness", "codex", "--operation-key", "test-context")
        job = made["operation"]["job"]["job"]
        wait((root / "started").exists)
        cli("managed", "note", job, "--decision", "Use strict mode", "--reason", "Avoid ambiguity")
        cli("managed", "note", job, "--question", "Are trailing bytes rejected?")
        cli("managed", "checkpoint", job)

        def acknowledged():
            rows = cli("inspect", job)["inspection"]["evidence"]
            return next((row for row in rows if row["kind"] == "checkpoint_ack"), None)

        ack = wait(acknowledged)
        # A change after the acknowledged cut must not reach the new workspace.
        marker = root / "fabric" / "jobs" / job / "work" / "marker"
        marker.write_text("after")
        review = root / "context.json"
        digest = context()["review_sha256"]
        child = context("--submit", digest)["job"]

        def terminal_attempt():
            attempts = cli("inspect", child)["inspection"]["attempts"]
            return attempts and attempts[0]["status"] in {"failed", "succeeded", "cancelled"}

        wait(terminal_attempt)
        received = (root / "goal").read_text().split("\n", 1)[1]
        if received != review.read_text() or (root / "result").read_text() != "checkpoint\n":
            raise RuntimeError("wrong goal or workspace")
        report = cli("inspect", child)["inspection"]
        if (report["attempts"][0]["initial_checkpoint"] != ack["ref"]
                or report["attempts"][0]["status"] != "succeeded"):
            raise RuntimeError("wrong initial snapshot")
        if context("--submit", digest)["job"] != child:
            raise RuntimeError("duplicate admission")
        print("Fresh Claude job received the Codex checkpoint and reviewed brief. Retry replayed.")
    finally:
        try:
            if job:
                cli("managed", "cancel", job)
                wait(lambda: cli("inspect", job)["inspection"]["job"]["state"] == "cancelled")
        finally:
            daemon.terminate()
            daemon.wait(timeout=15)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        smoke(Path(sys.argv[1]).resolve(), Path(tmp).resolve())
