"""Size a bounded warm reserve from observed first-grant delays, offline."""

import argparse
from bisect import bisect_left
import json
import sys

from fleet_usage import count, read, require


def p95(values):
    return sorted(values)[(95 * len(values) - 1) // 100]


def recommend(documents, startup_ms, wait_ms, max_warm):
    require(count(startup_ms) > 0, "startup must be positive")
    count(wait_ms)
    count(max_warm)
    jobs = set()
    arrivals = set()
    delayed = []
    waits = []
    for document in documents:
        timing = document["timings"]
        require(count(timing["schema"]) == 1, "unsupported timing schema")
        job = timing["job"]
        require(isinstance(job, str) and job.strip() and job not in jobs,
                "expected one timing document per job")
        jobs.add(job)
        created = count(timing["created_ms"])
        attempts = timing["attempts"]
        require(isinstance(attempts, list), "expected attempts")
        first = [row for row in attempts if count(row["generation"]) == 1]
        require(len(first) == 1, "expected one first grant for each job")
        wait = count(first[0]["granted_ms"]) - created
        require(wait >= 0, "grant precedes job creation")
        arrivals.add(created)
        waits.append(wait)
        if wait > wait_ms:
            delayed.append(created)

    require(jobs, "expected at least one job")
    # At t + startup a new slot could serve a job arriving at t + startup - wait
    # on time. Only earlier arrivals need a head start under this model.
    horizon = max(0, startup_ms - wait_ms)
    delayed.sort()
    bursts = [bisect_left(delayed, t + horizon) - bisect_left(delayed, t)
              for t in arrivals]
    demand = p95(bursts)
    return {
        "schema": 1, "jobs": len(jobs), "arrival_windows": len(arrivals),
        "startup_ms": startup_ms, "target_queue_ms": wait_ms,
        "observed_queue_p95_ms": p95(waits), "late_jobs": len(delayed),
        "lookahead_ms": horizon, "late_arrivals_p95": demand,
        "late_arrivals_peak": max(bursts), "max_warm": max_warm,
        "suggested_extra_warm_slots": min(demand, max_warm),
        "capped": demand > max_warm,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("timings", nargs="+", help="one inspect --timings --json file per job")
    parser.add_argument("--startup-ms", type=int, required=True,
                        help="measured p95 from requesting capacity to ready slot")
    parser.add_argument("--wait-ms", type=int, required=True,
                        help="target maximum job creation to first grant")
    parser.add_argument("--max-warm", type=int, required=True,
                        help="operator cap on additional single use warm slots")
    args = parser.parse_args()
    try:
        report = recommend((read(path) for path in args.timings),
                           args.startup_ms, args.wait_ms, args.max_warm)
    except (OSError, UnicodeError, KeyError, TypeError, json.JSONDecodeError):
        parser.error("missing or malformed timing input, see docs/fleet-capacity.md")
    except ValueError as error:
        parser.error(str(error))
    json.dump(report, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    main()
