"""Run from the checkout with python3 scripts/fluid_regression.py target/fluid.

Preload the locked fabric-core dependencies first. The release lab then runs
offline and checks every eligibility mask against the scalar reference. This
gate independently pins the batch checksums and requires every CPU method.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import sys

LAB = Path(__file__).resolve().parent / "fluid-lab" / "run.py"
CHECKSUMS = {100: "14a90c190a978180", 1000: "a0c05ef7244adb80", 10000: "bd7065eee6faa600"}

# Broad p50 ceilings in ns/job for shared runners. Catch catastrophic slowdowns
# and superlinear growth. A single noisy run or tail spike cannot fail a PR.
LIMITS = {
    "rust-scalar": 500,
    "rust-bitset": 1500,
    "rust-bitset-query": 100,
    "fabric-place": 40000,
}


def check(records, *, macos):
    header, *rows = records
    if header["kernel"] != 1 or header["candidates"] != 64:
        raise ValueError("expected kernel v1 with 64 candidates")
    print(f'\n{header["host"]}, {header["cpu"]}, {header["placement_rustc"]}\n')
    if macos:
        # The counter interposer only runs on macOS. The baseline for 1,000
        # decisions is 71,710 allocations and 41,549,760 requested bytes.
        counts = rows.pop()
        calls, size = counts["allocation_calls"], counts["requested_bytes"]
        print(f'Placement allocations per 1,000 jobs: {calls} calls, {size} bytes.\n')
        if (counts["method"] != "fabric-place-allocations" or counts["jobs"] != 1000
                or not 0 < calls <= 80000 or not 0 < size <= 48 * 1024**2):
            raise ValueError("missing allocation counters or placement allocation budget exceeded")

    print("| Method | Jobs | p50 (ns) | p95 (ns) | p99 (ns) |")
    print("|---|---:|---:|---:|---:|")
    medians = {}
    for row in rows:
        method, jobs = key = row["method"], row["jobs"]
        if method not in LIMITS or jobs not in CHECKSUMS or key in medians:
            raise ValueError(f"unexpected or duplicate result for {key}")
        if row["checksum"] != CHECKSUMS[jobs] or row["samples"] != 101 or row["warmups"] != 5:
            raise ValueError(f"kernel v1 mismatch for {key}")
        times = [row[k] for k in ("p50_ns", "p95_ns", "p99_ns")]
        if any(type(t) is not int or t <= 0 for t in times) or times != sorted(times):
            raise ValueError(f"invalid quantiles for {key}")
        medians[key] = times[0]
        print(f"| {method} | {jobs} | {times[0]} | {times[1]} | {times[2]} |")

    breaches = set()
    for method, limit in LIMITS.items():
        for jobs in CHECKSUMS:
            if (method, jobs) not in medians:
                raise ValueError(f"missing {method} at {jobs} jobs")
            if medians[method, jobs] > jobs * limit:
                breaches.add(f"{method} at {jobs} jobs exceeded {limit} ns/job")
        # Allow cache and working-set effects up to 5x per job as the batch
        # grows 100x. A quadratic algorithm grows 100x per job here.
        if medians[method, 10000] > 500 * medians[method, 100]:
            breaches.add(f"{method} exceeded 5x median cost per job at 10,000 jobs")
    return breaches


def measure(output):
    with output.open("w") as stream:
        subprocess.run([sys.executable, LAB, "--place"], check=True, stdout=stream,
                       env=dict(os.environ, CARGO_NET_OFFLINE="true"))
    with output.open() as stream:
        return check([json.loads(line) for line in stream], macos=sys.platform == "darwin")


def gate(directory):
    directory.mkdir(parents=True, exist_ok=True)
    print("### Fluid CPU results")
    first = measure(directory / "initial.jsonl")
    if first:
        print("\nRechecking median limits\n")
        for reason in sorted(first):
            print(f"- {reason}")
        confirmed = first.intersection(measure(directory / "confirmation.jsonl"))
        if confirmed:
            raise SystemExit("Confirmed regression: " + ", ".join(sorted(confirmed)))
    print("\nAll CPU methods matched the reference. No confirmed regression.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="directory for raw JSONL results")
    gate(parser.parse_args().directory)
