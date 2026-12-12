"""Local mixed workload proof. No real agent, API credentials or paid runners."""
import argparse
import hashlib
import json
import os
import shlex
import subprocess
import sys
import tempfile
import time
from pathlib import Path

RUNNERS = 10
SLOTS = 2
WORK = """
import hashlib, json, sys, time
from pathlib import Path
goal = sys.argv[1]
data = Path("input.txt").read_bytes()
start = time.time_ns()
cpu = time.process_time_ns()
if goal.startswith("wait"):
    time.sleep(0.8)
    digest = hashlib.sha256(data + goal.encode()).hexdigest()
else:
    digest = hashlib.pbkdf2_hmac("sha256", data, goal.encode(), 400000).hex()
Path("result.txt").write_text(json.dumps([goal, digest, start, time.time_ns(), time.process_time_ns()-cpu]))
"""


def command(env, *args):
    proc = subprocess.run([binary, *args], cwd=env["HOME"], env=env,
                          capture_output=True, text=True, timeout=360)
    if proc.returncode:
        raise RuntimeError((args, proc.stdout[-600:], proc.stderr[-600:]))
    return proc.stdout.strip()


def start(root, name, processes, config=""):
    home = root / name
    state = home / "state"
    state.mkdir(mode=0o700, parents=True)
    if config:
        (state / "authority.toml").write_text(config)
        (state / "authority.toml").chmod(0o600)
    env = dict(HOME=str(home), FABRIC_HOME=str(state), PATH=f"{root}:/usr/bin:/bin")
    proc = subprocess.Popen([binary, "--json", "serve", "--listen", "127.0.0.1:0",
                             "--wire", "tcp-tls"], cwd=home, env=env,
                            stdout=subprocess.PIPE, text=True)
    processes.append(proc)
    node = json.loads(proc.stdout.readline())["node"]
    return node["node"], node["listen"], env


def run(root, processes, adaptive, count):
    source = Path(__file__).parent / "fleet-docker/scripted-codex.sh"
    fixture = root / "codex"
    script = source.read_text()
    # Keep the Docker fixture's Codex protocol, changing only its workload.
    before, sep, body = script.partition("printf '%s:%s:%s:%s")
    _, delay, after = body.partition("sleep 0.3\n")
    if not sep or not delay:
        raise ValueError("unexpected fixture format")
    fixture.write_text(before + f'''{shlex.quote(sys.executable)} - "$goal" <<'END'
{WORK}
END
''' + after)
    fixture.chmod(0o700)
    workers = [start(root, str(i), processes) for i in range(RUNNERS)]
    ids = [worker[0] for worker in workers]
    config = "[runner_slots]\n" + "".join(f"{key}={SLOTS}\n" for key in ids)
    if adaptive:
        config += "[adaptive_load_milli]\n" + "".join(f"{key}=1500\n" for key in ids)
    for key in ids:
        config += f"[runner_resources.{key}]\ncpu_millis=2000\nmemory_mib=1024\ndisk_bytes=17179869184\n"
    config += "[workload_resources.default]\ncpu_millis=1000\nmemory_mib=512\n"
    auth, _, env = start(root, "a", processes, config)
    for key, addr, runner in workers:
        command(env, "node", "add", key, addr)
        command(runner, "node", "add", auth)
        command(env, "node", "ping", key)
    data = b"fleet\n"
    (root / "input").mkdir()
    (root / "input/input.txt").write_bytes(data)
    base = command(env, "managed", "import", root / "input")
    goals = [("wait" if (i + i // RUNNERS) % 2 else "cpu") + str(i) for i in range(count)]
    path = root / "fleet.toml"
    path.write_text(f'''version = 1
operation_key = "mixed"
base = "{base}"
harness = "codex"
runners = {json.dumps(ids)}
goals = {json.dumps(goals)}
''')
    load = os.getloadavg()[0]
    submit = time.time_ns()
    result = json.loads(command(env, "run", path, "--json", "--follow"))
    wall = time.time_ns() - submit
    jobs = result["jobs"]
    if len(jobs) != count or len(set(jobs)) != count:
        raise ValueError("job count")
    if result["succeeded"] != count or result["failed"] or len(result["outcomes"]) != count:
        raise ValueError("unfinished jobs")
    for i, outcome in enumerate(result["outcomes"]):
        if outcome["job"] != jobs[i] or outcome["runner"] != ids[i % RUNNERS]:
            raise ValueError("unexpected placement")
    attempts, progress, cpu = [], [], 0
    for i, job in enumerate(jobs):
        timing = json.loads(command(env, "inspect", job, "--timings", "--json"))["timings"]
        attempts.append(timing["attempts"])
        output = root / str(i % RUNNERS) / "fabric/jobs" / job / "work/result.txt"
        goal, digest, first, _, duration = json.loads(output.read_text())
        expected = (hashlib.sha256(data + goal.encode()).hexdigest() if goal.startswith("wait")
                    else hashlib.pbkdf2_hmac("sha256", data, goal.encode(), 400000).hex())
        if goal != goals[i] or expected != digest:
            raise ValueError(job)
        progress.append(first)
        cpu += duration
    spans = [a for run in attempts for a in run]
    end = max(a["ended_ms"] for a in spans)
    active = sum(a["ended_ms"] - a["granted_ms"] for a in spans)
    peaks = []
    for worker in range(RUNNERS):
        events = [(a[field], change) for run in attempts[worker::RUNNERS] for a in run
                  for field, change in (("granted_ms", 1), ("ended_ms", -1))]
        busy = peak = 0
        for _, change in sorted(events):
            busy += change
            peak = max(peak, busy)
        peaks.append(peak)
    batch_ms = end - submit / 1e6
    queue = sorted(run[0]["queue_ms"] for run in attempts)
    summary = {
        "adaptive": adaptive,
        "jobs": count,
        "load": load,
        "peaks": peaks,
        "wall_ms": wall / 1e6,
        "end_ms": batch_ms,
        "first_ms": min(a["first_running_ms"] for a in spans) - submit / 1e6,
        "progress_ms": (min(progress) - submit) / 1e6,
        "active_ms": active,
        "idle_ms": batch_ms * RUNNERS * SLOTS - active,
        "cpu_ms": cpu / 1e6,
        "retries": len(spans) - count,
        "p95_queue_ms": queue[(count * 95 - 1) // 100],
    }
    print(json.dumps(summary), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--count", default=100, type=int)
    parser.add_argument("--adaptive-first", action="store_true")
    args = parser.parse_args()
    if args.count < 1:
        parser.error("--count must be positive")
    binary = args.binary.resolve(strict=True)
    for adaptive in (args.adaptive_first, not args.adaptive_first):
        with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
            processes = []
            try:
                run(Path(tmp), processes, adaptive, args.count)
            finally:
                for proc in processes:
                    proc.terminate()
                for proc in processes:
                    try:
                        proc.wait(3)
                    except subprocess.TimeoutExpired:
                        proc.kill()
                        proc.wait()
