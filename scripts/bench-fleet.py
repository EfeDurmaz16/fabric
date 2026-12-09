"""Run the local fleet proof in its own process tree and emit a JSON record."""

import json
import resource
import subprocess
import time


def build():
    result = subprocess.run(
        ["cargo", "test", "--locked", "-p", "fabric", "--test", "e2e",
         "--no-run", "--message-format=json-render-diagnostics"],
        stdout=subprocess.PIPE, text=True, check=True,
    )
    messages = (json.loads(line) for line in result.stdout.splitlines())
    [executable] = [
        m["executable"] for m in messages
        if m["reason"] == "compiler-artifact" and m["target"]["name"] == "e2e"
        and m["profile"]["test"] and m["executable"]
    ]
    return executable


def run():
    binary = build()
    command = [binary, "--exact", "fixed_burst::fleet::one_command_ten_runners",
               "--ignored", "--nocapture"]
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    start = time.monotonic()
    trial = subprocess.run(command, check=True, stdout=subprocess.PIPE, text=True)
    elapsed = time.monotonic() - start
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    [record] = [json.loads(line.removeprefix("FLEET_REPORT "))
                for line in trial.stdout.splitlines() if line.startswith("FLEET_REPORT ")]
    user = after.ru_utime - before.ru_utime
    system = after.ru_stime - before.ru_stime
    record["test_process_tree"] = {
        "wall_seconds": elapsed, "user_seconds": user, "system_seconds": system,
        "average_cpu_cores": (user + system) / elapsed,
    }
    print(json.dumps(record))


if __name__ == "__main__":
    run()
