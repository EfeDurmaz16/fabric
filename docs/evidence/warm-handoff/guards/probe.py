"""Observe guard costs on Darwin without running a Fabric job."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import time


def query(*args):
    started = time.monotonic_ns()
    result = subprocess.run(args, capture_output=True)
    elapsed = (time.monotonic_ns() - started) // 1000
    assert result.returncode in (0, 1) and not result.stderr
    return result.stdout, elapsed


with tempfile.TemporaryDirectory() as root:
    file = Path(root, "rollout")
    with file.open("wb") as writer:
        for index in range(1, 21):
            group = subprocess.Popen(["sleep", "30"], start_new_session=True)
            try:
                os.killpg(group.pid, 0)
            finally:
                group.terminate()
                group.wait()
            selected, narrow = query("/bin/ps", "-x", "-g", str(group.pid), "-o", "pid=,pgid=,stat=")
            assert not selected.strip()
            start = time.monotonic_ns()
            try:
                os.killpg(group.pid, 0)
            except ProcessLookupError:
                absent = (time.monotonic_ns() - start) // 1000
            else:
                raise AssertionError("the group still exists")
            table, full = query("/bin/ps", "-axo", "pid=,pgid=,stat=")
            assert all(int(line.split()[1]) != group.pid for line in table.splitlines())
            workspace, writers = query("/usr/sbin/lsof", "-X", "-w", "-F", "pan", "+D", root)
            assert f"p{os.getpid()}".encode() in workspace.splitlines() and b"aw" in workspace.splitlines()
            holders, rollout = query("/usr/sbin/lsof", "-t", "--", file)
            assert str(os.getpid()).encode() in holders.splitlines()
            print(json.dumps(dict(trial=index, selected_us=narrow, absent_us=absent, full_us=full,
                                  writers_us=writers, rollout_us=rollout)), flush=True)
