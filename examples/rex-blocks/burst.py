"""Local supervisor for an approved batch. The guest never gets a provider key."""

import contextlib
import json
import os
import re
import secrets
import select
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import bridge
import sol


def home_for(state_file):
    # Keep the sockaddr_un path short even on Darwin.
    key = bridge.project_id(state_file)
    return bridge.ROOT / "runs" / key


def settings():
    config = json.loads((bridge.ROOT / "daytona.json").read_text())
    for key in (
        "python",
        "hermes",
        "node",
        "capsule",
        "fabric",
        "codex",
        "host",
        "bwrap",
        "credentials",
    ):
        path = Path(config[key])
        bridge.check(path.is_absolute() and path.exists(), "Missing local " + key)
    return config


def launch(state_file):
    cfg = settings()
    home = home_for(state_file)
    home.mkdir(parents=True, mode=0o700, exist_ok=False)
    bridge.save(home / "status.json", {"phase": "starting", "updated": time.time()})
    subprocess.Popen(
        [cfg["python"], "-I", str(Path(__file__).resolve()), str(state_file)],
        cwd=home,
        env=bridge.ENV,
        start_new_session=True,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


@contextlib.contextmanager
def authority(home):
    env = dict(bridge.ENV, FABRIC_HOME=str(home))
    with (home / "daemon.log").open("ab") as log:
        p = subprocess.Popen(
            [
                bridge.BIN,
                "--json",
                "serve",
                "--listen",
                "127.0.0.1:0",
                "--wire",
                "tcp-tls",
            ],
            cwd=home,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=log,
        )
        try:
            bridge.check(
                select.select([p.stdout], [], [], 5)[0], "Authority start timeout"
            )
            yield json.loads(p.stdout.readline())["node"]["node"]
        finally:
            p.terminate()
            try:
                p.wait(5)
            except subprocess.TimeoutExpired:
                p.kill()
                p.wait()
            p.stdout.close()


@contextlib.contextmanager
def worker(home, cfg, mac, record):
    key = next(
        line.split("=", 1)[1].strip().strip('"').strip("'")
        for line in Path(cfg["credentials"]).read_text().splitlines()
        if line.startswith("DAYTONA_API_KEY=")
    )
    bridge.check(key, "No Daytona credentials")
    sys.path.append(cfg["hermes"])
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    with sol.relay(sol.login(), bridge.MODEL, home / "sol.sock") as events:
        record.update(requests=events, deleted=False)
        spec = {k: cfg[k] for k in ("capsule", "fabric", "codex", "bwrap", "host")}
        spec.update(
            name=record["sandbox"],
            guest=str(Path(__file__).with_name("guest.py")),
            mac=mac,
            localPort=port,
            modelSocket=str(home / "sol.sock"),
        )
        with tempfile.NamedTemporaryFile(mode="w", dir=home) as file:
            json.dump(spec, file)
            file.flush()
            p = subprocess.Popen(
                [cfg["node"], Path(__file__).with_name("daytona.cjs"), file.name],
                env={
                    "PATH": bridge.ENV["PATH"],
                    "HOME": str(home),
                    "DAYTONA_API_KEY": key,
                },
                cwd=home,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
            )

            def event(item):
                if item["event"] == "deleted":
                    record["deleted"] = item["confirmed"] is True
                if item["event"] == "error":
                    record["failure"] = item["message"]

            try:
                bridge.check(
                    select.select([p.stdout], [], [], 225)[0], "Worker startup timeout"
                )
                line = json.loads(p.stdout.readline())
                event(line)
                bridge.check(line["event"] == "ready", "Worker startup failed")
                guest = line["node"]
                bridge.check(
                    re.fullmatch("fab1[a-z2-7]{52}", guest) and guest != mac,
                    "Unexpected peer",
                )
                yield guest, port, p
            finally:
                p.stdin.close()
                try:
                    p.wait(timeout=115)
                except subprocess.TimeoutExpired:
                    p.terminate()
                    p.wait(timeout=40)
                for line in p.stdout:
                    event(json.loads(line))
                p.stdout.close()
                bridge.check(record["deleted"], "Check Daytona cleanup")
                bridge.check(p.returncode == 0, "Worker exited unexpectedly")


TERMINAL = ("succeeded", "failed", "cancelled")


def cancel_pending(call, batch, record):
    # A submission timeout may have committed before the client lost its reply.
    try:
        if not record.get("jobs"):
            record["jobs"] = call("ps", batch)["jobs"]
    except (OSError, ValueError, KeyError, subprocess.SubprocessError):
        record["submission_unknown"] = True
        return
    done = {
        row["job"] for row in record.get("outcomes", []) if row["state"] in TERMINAL
    }
    for job in record["jobs"]:
        if job not in done:
            try:
                call("managed", "cancel", job, "--reason", "Rex supervisor failed")
            except (OSError, ValueError, KeyError, subprocess.SubprocessError):
                record.setdefault("cancel_unconfirmed", []).append(job)


def supervise(path):
    os.umask(0o077)
    home = home_for(path)
    record = {"started": time.time()}

    def mark(phase):
        record.update(phase=phase, updated=time.time())
        bridge.save(home / "status.json", record)

    try:
        state = json.loads(path.read_text())
        repo = Path((path.parent / "root").read_text())
        cmd = bridge.command(state["goals"], True)
        batch = state["plan"]
        bridge.check(bridge.clean_head(repo) == state["head"], "Checkout changed")
        bridge.ENV["FABRIC_HOME"] = str(home)
        with authority(home) as mac:
            record["mac"] = mac
        (home / "authority.toml").write_text(f'[runner_slots]\n"{mac}" = 1\n')
        with authority(home):
            plan = bridge.call(repo, *cmd, "--plan")
            bridge.check(
                plan["batch"] == batch
                and plan["capacity"]["local_queue_lower_bound"] == 1,
                "Recheck local capacity and plan",
            )
        # Persist a lookup key before create, even if its response never arrives.
        record["sandbox"] = "rex-" + secrets.token_hex(12)
        mark("provisioning")
        with worker(home, settings(), mac, record) as (guest, port, proc):
            record["daytona"] = guest
            (home / "authority.toml").write_text(
                f'[runner_slots]\n"{mac}" = 1\n"{guest}" = 1\n'
            )
            mark("pairing")
            with authority(home):

                def call(*args):
                    return bridge.call(repo, *args)

                call("node", "add", guest, f"127.0.0.1:{port}")
                submitted = False
                try:
                    call("node", "ping", guest)
                    call("node", "rename", guest, "Daytona")
                    call("node", "rename", mac, "Mac")
                    bridge.check(
                        bridge.clean_head(repo) == state["head"]
                        and call(*cmd, "--plan")["batch"] == batch,
                        "Plan changed",
                    )
                    submitted = True
                    receipt = call(*cmd, "--expect-batch", batch)
                    record["jobs"] = receipt["jobs"]
                    bridge.check(receipt["batch"] == batch, "Unexpected submission")
                    while True:
                        rows = call("ps", batch)["outcomes"]
                        record["outcomes"] = rows
                        if len(rows) == 2 and all(
                            row["state"] == "running" for row in rows
                        ):
                            record.setdefault("parallel", time.time())
                            record["last_parallel"] = time.time()
                        if len(rows) == 2 and all(
                            row["state"] in TERMINAL for row in rows
                        ):
                            break
                        mark("running")
                        bridge.check(
                            proc.poll() is None
                            and time.time() - record["started"] < 420,
                            "Worker timeout",
                        )
                        time.sleep(0.35)
                    if all(row["state"] == "succeeded" for row in rows):
                        diff = call("diff", batch)
                        record["edits"] = {
                            item["job"]: len(item["changes"])
                            for item in diff["alternatives"]
                        }
                    mark("cleaning")
                except Exception:
                    if submitted:
                        cancel_pending(call, batch, record)
                    raise
                finally:
                    call("node", "rm", guest)
        mark("finished")
    except Exception as exc:  # noqa: BLE001 - redact credentials and provider errors
        record.setdefault(
            "failure",
            record.get("phase", "preflight") + " failed (" + type(exc).__name__ + ")",
        )
        mark("failed")


if __name__ == "__main__":
    supervise(Path(sys.argv[1]))
