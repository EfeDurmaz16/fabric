#!/usr/bin/env python3
"""Run a trusted local release archive with scripted Codex, Git and no checkout.

Usage: python3 scripts/zero-fleet-smoke.py [--loopback] /path/to/fabric-<target>.tar.gz
Archive extraction starts the clock. Optional loopback transfer is timed separately.
"""

import argparse
import hashlib
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, HTTPServer
import json
import os
from pathlib import Path
import platform
import shutil
import signal
import subprocess
import tarfile
import tempfile
import threading
import time


# Keep both attempts running until a new CLI observes them. Use a private home.
CODEX = r'''#!/bin/sh
set -eu
case "$1" in
  --version) echo 'codex-cli 0.155.1'; exit 0 ;;
  login) test "$2" = status; exit 0 ;;
  exec) ;;
  *) exit 2 ;;
esac
for arg do goal=$arg; done
case "$goal" in
  first|second) ;;
  *) exit 3 ;;
esac
test "$(cat hello.txt)" = original
test ! -e hidden.txt
thread=$(basename "$(dirname "$(pwd -P)")")
dir="$HOME/.codex/sessions/2026/12/12"
mkdir -p "$dir"
printf '{"type":"session_meta","payload":{"id":"%s","cwd":"%s","cli_version":"0.155.1"}}\n' \
  "$thread" "$(pwd -P)" > "$dir/rollout-2026-12-12T10-00-00-$thread.jsonl"
printf '{"type":"thread.started","thread_id":"%s"}\n' "$thread"
printf '%s\n' "$goal" > hello.txt
echo "$thread" > "$HOME/$goal.started"
i=0
while [ ! -f "$HOME/release" ]; do
  i=$((i+1))
  test "$i" -lt 1200 || exit 4
  sleep 0.05
done
echo '{"type":"turn.completed","usage":{"input_tokens":1,"cached_input_tokens":0,"output_tokens":1}}'
'''


def require(ok, detail):
    if not ok:
        raise RuntimeError(detail)


def transfer(archive, target):
    """Serve only the trusted archive, never its containing directory."""
    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(200)
            self.send_header("Content-Length", str(archive.stat().st_size))
            self.end_headers()
            with archive.open("rb") as src:
                shutil.copyfileobj(src, self.wfile)

        def log_message(self, *args):
            pass

    with HTTPServer(("127.0.0.1", 0), Handler) as server:
        threading.Thread(target=server.handle_request, daemon=True).start()
        client = HTTPConnection(*server.server_address, timeout=30)
        try:
            start = time.monotonic()
            client.request("GET", "/fabric.tar.gz")
            with client.getresponse() as response, target.open("xb") as out:
                require(response.status == 200, response.status)
                shutil.copyfileobj(response, out)
            elapsed = round(1000 * (time.monotonic() - start))
        finally:
            client.close()
    require(archive.read_bytes() == target.read_bytes(), "transfer mismatch")
    return elapsed


def smoke(archive, root, loopback):
    home = root / "home"
    project = root / "project"
    tools = root / "bin"
    for folder in (home, project, tools):
        folder.mkdir()
    env = {"HOME": str(home), "PATH": f"{tools}:/usr/bin:/bin",
           "GIT_CONFIG_NOSYSTEM": "1", "LC_ALL": "C"}
    codex = tools / "codex"
    codex.write_text(CODEX)
    codex.chmod(0o700)

    def call(*cmd):
        proc = subprocess.run(cmd, env=env, cwd=project, capture_output=True,
                              timeout=60, text=True)
        require(proc.returncode == 0, (cmd, proc.stderr, proc.stdout))
        return proc.stdout

    def fabric(*args):
        return json.loads(call(str(tools / "fabric"), *args, "--json"))

    source = project / "hello.txt"
    source.write_text("original\n")
    call("git", "init", "-q")
    call("git", "add", "hello.txt")
    call("git", "-c", "user.name=Fixture", "-c", "user.email=test@example.invalid",
         "commit", "-qm", "test input")
    source.write_text("dirty\n")
    (project / "hidden.txt").write_text("untracked\n")
    download = None
    if loopback:
        local = root / "fabric.tar.gz"
        download = transfer(archive, local)
        archive = local
    ticks = {}
    start = time.monotonic()

    def tick(label):
        ticks[label] = round(1000 * (time.monotonic() - start))

    with tarfile.open(archive, "r:gz") as bundle:
        matches = [m for m in bundle if m.isfile() and Path(m.name).name == "fabric"]
        require(len(matches) == 1, "Archive must contain exactly one Fabric binary")
        binary = tools / "fabric"
        with binary.open("xb") as out:
            shutil.copyfileobj(bundle.extractfile(matches[0]), out)
        binary.chmod(0o700)
    tick("installed")
    init = fabric("init")
    pid = init["pid"]
    require(init["started"] and pid > 1, init)
    try:
        tick("ready")
        require(fabric("init", "--check")["node"] == init["node"], "node changed")
        args = ("run", "--goal", "first", "--goal", "second")
        plan = fabric(*args, "--plan")
        require(plan["files"] == ["hello.txt"] and not fabric("ps")["jobs"], plan)
        tick("planned")
        batch = fabric(*args)
        tick("submitted")
        key = batch["batch"]
        require(key == plan["batch"] and len(set(batch["jobs"])) == 2, batch)
        while True:
            listing = fabric("ps", key)
            statuses = [row["state"] for row in listing["outcomes"]]
            if any(home.glob("*.started")) and "first_edit_seen" not in ticks:
                tick("first_edit_seen")
            if statuses == ["running", "running"] and len(list(home.glob("*.started"))) == 2:
                break
            require(time.monotonic() - start < 45, listing)
            require("failed" not in statuses, listing)
            time.sleep(0.05)
        tick("both_running")
        (home / "release").touch()
        watched = fabric("ps", key, "--watch")
        require(watched["succeeded"] == 2 and watched["jobs"] == batch["jobs"], watched)
        tick("completed")
        review = fabric("diff", key)
        require(review["overlaps"] == ["hello.txt"] and review["base"] == batch["base"], review)
        for i, goal in enumerate(("first", "second")):
            row = review["alternatives"][i]
            require(row["job"] == batch["jobs"][i] and row["input"], row)
            require(row["changes"][0]["edit"]["added"].strip() == goal, row)
        tick("reviewed")
        require(fabric(*args) == batch and len(fabric("ps")["jobs"]) == 2, "duplicate jobs")
        require(source.read_text() == "dirty\n", "checkout changed")
        require(ticks["both_running"] < 300000, ticks)
        print(json.dumps({"os": platform.system(), "machine": platform.machine(),
                          "archive_sha256": hashlib.sha256(archive.read_bytes()).hexdigest(),
                          "harness": "scripted Codex", "loopback_ms": download,
                          "archive_bytes": archive.stat().st_size,
                          "elapsed_ms": ticks, "jobs": batch["jobs"]}))
    finally:
        (home / "release").touch(exist_ok=True)
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
        for _ in range(100):
            if not (home / ".fabric/fabric.sock").exists():
                break
            time.sleep(0.05)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("archive", type=Path)
    parser.add_argument("--loopback", action="store_true")
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="zf-", dir="/tmp") as tmp:
        smoke(args.archive.resolve(), Path(tmp).resolve(), args.loopback)
