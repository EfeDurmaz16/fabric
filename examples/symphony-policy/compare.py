"""Run one cold policy from the patched Symphony checkout."""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

parser = argparse.ArgumentParser()
parser.add_argument("policy", choices=["auto-cost", "auto-performance", "auto-balance"])
parser.add_argument("--live", action="store_true", required=True)
args = parser.parse_args()
runs = Path("runs")
runs.mkdir(exist_ok=True)
output = runs / args.policy
if output.exists():
    sys.exit("Use a fresh checkout for each comparison")


def sample(path):
    events = [json.loads(line) for line in path.read_text().splitlines()]

    def event(key, name=None):
        return next(e for e in events if e.get(key) and (not name or e.get("name") == name))

    for provider in ("e2b", "daytona"):
        if not event("deleted", provider)["verified404"]:
            sys.exit("Unverified cleanup")
    event("syntaxVerified")
    demand = event("checkpoint")["ms"] - event("imageReady")["ms"]
    lead = event("targetRuntimeReady")["ms"] - event("opening", "daytona")["ms"]
    return demand, lead - sum(e.get("daySnapshotMs", 0) for e in events)


history = []
if args.policy == "auto-balance":
    history = [sample(Path("evidence/stages/b/recover.jsonl"))]
    history.extend(sample(runs / p / "provider.log") for p in ("auto-cost", "auto-performance"))
binary = Path(__file__).resolve().parents[2] / "target/debug/examples/reserve"
delay = subprocess.check_output(
    [binary, args.policy, *[",".join(str(row[i]) for row in history) for i in range(2)]],
    text=True,
).strip()
print(args.policy, history, delay, flush=True)
subprocess.run(
    [sys.executable, "paired.py", "recover", output, "--stage", "E", "--live"],
    env=dict(os.environ, SF_POLICY_COLD="yes", SF_RESERVE_MS=delay),
    check=True,
)
print("verified sample", sample(output / "provider.log"))
