"""Join Fabric timing documents to normalized attempt counters and billing data."""

import argparse
import json
import sys


COUNTERS = (
    "cpu_ms", "provisioned_memory_mib_ms", "idle_ms", "transfer_in_bytes",
    "transfer_out_bytes", "input_tokens", "output_tokens",
    "provider_microusd", "model_microusd",
)
KEY = ("job", "attempt", "generation")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def count(value):
    require(type(value) is int and value >= 0, "expected a nonnegative integer")
    return value


def identity(job, row):
    attempt = row["attempt"]
    require(all(isinstance(s, str) and s.strip() for s in (job, attempt)), "invalid IDs")
    generation = count(row["generation"])
    require(generation > 0, "invalid generation")
    return job, attempt, generation


def duration(row, field):
    start, end = row.get(field), row.get("ended_ms")
    if start is None or end is None:
        return None
    delta = count(end) - count(start)
    return delta if delta >= 0 else None


def reconcile(documents, export=None):
    meters = {}
    bill = None
    if export is not None:
        require(count(export["schema"]) == 1, "unsupported export schema")
        require(isinstance(export["rows"], list), "expected export rows")
        if export.get("provider_bill_microusd") is not None:
            bill = count(export["provider_bill_microusd"])
        for row in export["rows"]:
            key = identity(row["job"], row)
            require(key not in meters, "duplicate usage row")
            require(not set(row).difference(KEY, COUNTERS, {"cleanup"}), "unknown usage field")
            for field in COUNTERS:
                if row.get(field) is not None:
                    count(row[field])
            require(row.get("cleanup") in (None, "pending", "failed", "confirmed"),
                    "invalid cleanup state")
            meters[key] = row

    attempts = []
    seen_jobs = set()
    for document in documents:
        timing = document["timings"]
        require(count(timing["schema"]) == 1, "unsupported timing schema")
        job = timing["job"]
        require(isinstance(job, str) and job.strip() and job not in seen_jobs,
                "expected one timing document per job")
        seen_jobs.add(job)
        require(isinstance(timing["attempts"], list), "expected attempts")
        ids, generations = set(), set()
        for row in timing["attempts"]:
            key = identity(job, row)
            _, attempt, generation = key
            require(attempt not in ids and generation not in generations, "ambiguous attempt")
            ids.add(attempt)
            generations.add(generation)
            meter = meters.pop(key, {})
            attempts.append({
                **dict(zip(KEY, key)),
                "grant_to_end_ms": duration(row, "granted_ms"),
                "running_to_end_ms": duration(row, "first_running_ms"),
                "metered": bool(meter),
                "cleanup": meter.get("cleanup"),
                **{name: meter.get(name) for name in COUNTERS},
            })
    require(not meters, "usage row does not match any supplied attempt")

    # Parallel attempts overlap. Do not add their durations as fleet wall time.
    totals = {}
    for name in COUNTERS:
        values = [row[name] for row in attempts]
        totals[name] = sum(values) if values and None not in values else None
    provider = totals["provider_microusd"]
    model = totals["model_microusd"]
    totals["total_microusd"] = None if None in (provider, model) else provider + model
    delta = None if None in (provider, bill) else bill - provider
    return {
        "schema": 1, "jobs": len(seen_jobs), "attempts": attempts, "totals": totals,
        "provider_bill_microusd": bill, "provider_bill_minus_rows_microusd": delta,
    }


def unique(pairs):
    # json keeps the last of a repeated key, which would hide a second amount.
    fields = dict(pairs)
    require(len(fields) == len(pairs), "repeated JSON key")
    return fields


def read(path):
    with open(path, encoding="utf8") as source:
        return json.load(source, object_pairs_hook=unique)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("timings", nargs="+", help="fabric inspect JOB --timings --json files")
    parser.add_argument("--usage", help="normalized attempt usage JSON")
    parser.add_argument("--check-bill", action="store_true",
                        help="exit 1 on unknown or mismatched provider total")
    args = parser.parse_args()
    try:
        report = reconcile((read(path) for path in args.timings),
                           read(args.usage) if args.usage else None)
    except (KeyError, TypeError, OSError, UnicodeError, json.JSONDecodeError, AttributeError):
        parser.error("missing or malformed input, see docs/observability.md")
    except ValueError as error:
        parser.error(str(error))
    json.dump(report, sys.stdout, indent=2)
    print()
    return int(args.check_bill and report["provider_bill_minus_rows_microusd"] != 0)


if __name__ == "__main__":
    sys.exit(main())
