"""One authority and ten Linux workers on a private Docker bridge."""

import argparse
import hashlib
import json
import os
import secrets
import signal
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path


HERE = Path(__file__).resolve().parent
IMAGE = "rust:1.97.1-bookworm"
COUNT = 100


def docker(*args, data=None, timeout=60):
    result = subprocess.run(["docker", *args], input=data, capture_output=True,
                            text=True, timeout=timeout)
    if result.returncode:
        raise RuntimeError(f"docker {args[:4]}: {result.stderr.strip()}")
    return result.stdout.strip()


def compile_cli(directory, image):
    binary = directory / "fabric"
    source = subprocess.check_output(
        ["git", "archive", "HEAD", "Cargo.toml", "Cargo.lock", "crates", "protocol"],
        cwd=HERE.parents[1])
    with binary.open("wb") as out, ExitStack() as cleanup:
        builder = docker(
            "create", "--pull", "never", "-i", "--cpus=4",
            "--memory=5g", image, "sh", "-ec",
            "mkdir /src; cd /src; tar -xf -; "
            "CARGO_BUILD_JOBS=4 CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 "
            "cargo build --locked -p fabric --bin fabric >&2; cat target/debug/fabric",
        )
        cleanup.callback(docker, "rm", "-f", builder)
        subprocess.run(["docker", "start", "-ai", builder], input=source,
                       stdout=out, check=True, timeout=900)
    binary.chmod(0o755)
    return binary


def cli(node, *args):
    return docker("exec", node, "fabric", *args, timeout=150)


def start(stack, network, image, binary, name, config=None):
    node = docker("create", "--pull", "never", "--network", network, "--hostname", name,
                  "--user=65534:65534", "--cap-drop=ALL", "--security-opt=no-new-privileges",
                  "--memory=512m", "--cpus=1", "--pids-limit=128",
                  "-e", "HOME=/tmp/home", "-e", "FABRIC_HOME=/tmp/state",
                  "-e", "PATH=/tmp:/usr/local/bin:/usr/bin:/bin", image,
                  "sh", "-ec", "mkdir -m 700 /tmp/home /tmp/state; "
                  "if test -f /tmp/limits; then cp /tmp/limits /tmp/state/authority.toml; "
                  "chmod 600 /tmp/state/authority.toml; fi; "
                  "exec fabric serve --listen 0.0.0.0:7777 --wire tcp-tls")
    stack.callback(docker, "rm", "-f", node)
    docker("cp", str(binary), f"{node}:/tmp/fabric")
    if config:
        docker("cp", str(config), f"{node}:/tmp/limits")
    else:
        docker("cp", str(HERE / "scripted-codex.sh"), f"{node}:/tmp/codex")
    docker("start", node)
    for _ in range(50):
        try:
            return node, cli(node, "node", "id").splitlines()[0]
        except RuntimeError:
            time.sleep(0.1)
    raise RuntimeError(f"{name} failed to start: {docker('logs', node)}")


def submit(authority, workers, nonce, auto):
    docker("exec", authority, "sh", "-ec", "mkdir /tmp/input; echo $1 >/tmp/input/input.txt",
           "sh", nonce)
    base = json.loads(cli(authority, "managed", "import", "/tmp/input", "--json"))["snapshot"]["snapshot"]
    runners = [key for _, key in workers]
    goals = [f"shard-{i}" for i in range(COUNT)]
    manifest = ('version = 1\noperation_key = "docker-proof"\nharness = "codex"\n'
                f'base = "{base}"\ngoals = {json.dumps(goals)}\n')
    if not auto:
        manifest += f"runners = {json.dumps(runners)}\n"
    docker("exec", "-i", authority, "sh", "-ec", "cat >/tmp/fleet.toml", data=manifest)
    result = json.loads(cli(authority, "run", "/tmp/fleet.toml", "--json"))
    jobs = result["jobs"]
    if len(jobs) != COUNT or len(set(jobs)) != COUNT or result["base"] != base:
        raise ValueError("invalid admission")
    return result


def wait(authority, result, workers, auto):
    jobs = result["jobs"]
    deadline = time.monotonic() + 300
    while time.monotonic() < deadline:
        report = json.loads(cli(authority, "managed", "ls", "--json"))
        attempts = {row["job"]: [a["status"] for a in row["attempts"]] for row in report["jobs"]}
        if set(attempts) != set(jobs):
            raise ValueError("incomplete authority listing")
        for job, statuses in attempts.items():
            if statuses not in ([], ["granted"], ["running"], ["succeeded"]):
                raise ValueError(f"unexpected attempts for {job}: {statuses}")
        if all(s == ["succeeded"] for s in attempts.values()):
            by_id = {row["job"]: row["attempts"][0] for row in report["jobs"]}
            lanes = {key: i for i, (_, key) in enumerate(workers)}
            placements = []
            for i, job in enumerate(jobs):
                attempt = by_id[job]
                lane = lanes.get(attempt["assigned_runner"])
                if (lane is None or (not auto and lane != i % len(workers))
                        or attempt["initial_checkpoint"] != result["base"]):
                    raise ValueError(f"incorrect runner or input for {job}")
                placements.append((lane, attempt["attempt"]))
            return placements
        time.sleep(1)
    raise TimeoutError("fleet did not finish in five minutes")


def verify(workers, jobs, nonce, lanes):
    for lane, (node, _) in enumerate(workers):
        outputs = docker("exec", node, "sh", "-ec",
                         '[ -d "$HOME/fabric/jobs" ] || exit 0; cd "$HOME/fabric/jobs"; '
                         'for f in */work/result.txt; do if [ -f "$f" ]; then '
                         'value=$(cat "$f"); echo "${f%%/*} $value"; fi; done')
        expected = []
        for i, assigned in enumerate(lanes):
            if assigned != lane:
                continue
            raw = f"{nonce}:shard-{i}:{jobs[i]}:runner{lane}\n"
            expected.append(f"{jobs[i]} {hashlib.sha256(raw.encode()).hexdigest()}  -")
        if sorted(outputs.splitlines()) != sorted(expected):
            raise ValueError(f"runner {lane} output mismatch")


def counters(nodes):
    # Count transmitted frames only, so each direction contributes once.
    cpu = tx = 0
    for node in nodes:
        usage, sent = docker("exec", node, "sh", "-ec",
                             "awk '/^usage_usec / {print $2}' /sys/fs/cgroup/cpu.stat; "
                             "cat /sys/class/net/eth0/statistics/tx_bytes").split()
        cpu += int(usage)
        tx += int(sent)
    return cpu, tx


def summarize(records, jobs, lanes, auto):
    kinds = ["command_accepted", "attempt_granted", "attempt_observed", "attempt_observed"]
    timeline = []
    samples = []
    for i, job in enumerate(jobs):
        rows = sorted((r for r in records if r["type"] == "event" and r["job"] == job
                       and r["kind"] in kinds), key=lambda r: r["seq"])
        if [r["kind"] for r in rows] != kinds:
            raise ValueError(f"unexpected grant or observation count for {job}")
        times = [r["at_ms"] for r in rows]
        if times != sorted(times):
            raise ValueError("authority clock moved backwards")
        samples.append(times)
        timeline.extend([(rows[1]["seq"], lanes[i], True), (rows[-1]["seq"], lanes[i], False)])
    active = set()
    peak = 0
    for _, lane, grant in sorted(timeline):
        if grant == (lane in active):
            raise ValueError("overlapping grants or missing reservation")
        if grant:
            active.add(lane)
        else:
            active.remove(lane)
        peak = max(peak, len(active))
    if active or peak < 2:
        raise ValueError("unclosed or serial reservations")

    def quantiles(start, end):
        values = sorted(row[end] - row[start] for row in samples)
        return [values[i - 1] for i in (50, 95, 99)]

    elapsed = max(row[-1] for row in samples) - min(row[0] for row in samples)
    counts = [lanes.count(i) for i in range(10)]
    return {
        "mode": "docker_scripted_auto" if auto else "docker_scripted_pinned",
        "hosts": 1, "runner_containers": 10, "jobs_per_runner": counts,
        "jain_job_count": round(sum(counts) ** 2 / (len(counts) * sum(n * n for n in counts)), 4),
        "verified_outputs": len(jobs), "peak_reserved_runners": peak,
        "elapsed_ms": elapsed, "jobs_per_second": round(len(jobs) * 1000 / elapsed, 3),
        "queue_ms_p50_p95_p99": quantiles(0, 1),
        "grant_to_first_observation_ms_p50_p95_p99": quantiles(1, 2),
        "completion_ms_p50_p95_p99": quantiles(0, 3),
        "reserved_ms": sum(row[3] - row[1] for row in samples),
        "provider_cost": None,
    }


def run(auto):
    endpoint = docker("context", "inspect", "--format", "{{.Endpoints.docker.Host}}")
    if not all(host.startswith("unix://") for host in (endpoint, os.getenv("DOCKER_HOST", endpoint))):
        raise ValueError("use a local Docker socket")
    image = docker("image", "inspect", "--format", "{{.Id}}", IMAGE)
    nonce = secrets.token_hex(12)
    with tempfile.TemporaryDirectory() as tmp, ExitStack() as stack:
        directory = Path(tmp)
        binary = compile_cli(directory, image)
        network = docker("network", "create", "--internal", f"fleet-{nonce}")
        stack.callback(docker, "network", "rm", network)
        workers = [start(stack, network, image, binary, f"runner{i}") for i in range(10)]
        config = directory / "limits"
        config.write_text("[runner_slots]\n" + "".join(f'"{key}" = 1\n' for _, key in workers))
        config.chmod(0o644)
        authority, key = start(stack, network, image, binary, "authority", config)
        # The authority has the Fabric CLI but no scripted or real Codex.
        docker("exec", authority, "sh", "-ec", "! command -v codex")
        for node, runner in workers:
            ip = docker("inspect", "--format", "{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}", node)
            cli(node, "node", "add", key)
            cli(authority, "node", "add", runner, f"{ip}:7777")
            cli(authority, "node", "ping", runner)
        print("Ten runners paired. Submitting fleet.", file=sys.stderr)
        nodes = [authority] + [node for node, _ in workers]
        cpu, tx = counters(nodes)
        result = submit(authority, workers, nonce, auto)
        placements = wait(authority, result, workers, auto)
        end_cpu, end_tx = counters(nodes)
        if result != json.loads(cli(authority, "run", "/tmp/fleet.toml", "--json")):
            raise ValueError("admission changed on replay")
        if placements != wait(authority, result, workers, auto):
            raise ValueError("attempt or runner changed on replay")
        lanes = [lane for lane, _ in placements]
        verify(workers, result["jobs"], nonce, lanes)
        records = json.loads(cli(authority, "audit", "export", "--json"))["records"]
        report = summarize(records, result["jobs"], lanes, auto)
        report.update(container_cpu_us=end_cpu - cpu, container_tx_bytes=end_tx - tx)
    print(json.dumps(report, indent=2))


def interrupt(signum, frame):
    raise KeyboardInterrupt


if __name__ == "__main__":
    signal.signal(signal.SIGTERM, interrupt)
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--auto", action="store_true", help="let Fabric select each runner")
    run(parser.parse_args().auto)
