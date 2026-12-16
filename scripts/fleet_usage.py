"""Join Fabric timing documents to normalized attempt counters and billing data."""

import argparse
import json
from pathlib import Path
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


def complete_sum(values):
    """Missing evidence anywhere in the group makes this counter unknown."""
    return None if not values or None in values else sum(values)


def reconcile(documents, export=None, *, expected_model=None):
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
            require(not set(row).difference(KEY, COUNTERS, {"cleanup", "served_model"}),
                    "unknown usage field")
            served = row.get("served_model")
            if served is not None:
                require(isinstance(served, str) and served.strip(), "invalid served model")
                require(expected_model is None or served == expected_model,
                        "served model differs from plan")
            for field in COUNTERS:
                if row.get(field) is not None:
                    count(row[field])
            require(row.get("cleanup") in (None, "pending", "failed", "confirmed"),
                    "invalid cleanup state")
            meters[key] = row

    attempts = []
    job_totals = []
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
        group = []
        for row in timing["attempts"]:
            key = identity(job, row)
            _, attempt, generation = key
            require(attempt not in ids and generation not in generations, "ambiguous attempt")
            ids.add(attempt)
            generations.add(generation)
            meter = meters.pop(key, {})
            group.append({
                **dict(zip(KEY, key)),
                "grant_to_end_ms": duration(row, "granted_ms"),
                "running_to_end_ms": duration(row, "first_running_ms"),
                "metered": bool(meter),
                "model_reported": meter.get("served_model") is not None,
                "cleanup": meter.get("cleanup"),
                **{name: meter.get(name) for name in COUNTERS},
                "total_microusd": complete_sum([meter.get("provider_microusd"),
                                                meter.get("model_microusd")]),
            })
        require(generations == set(range(1, len(group) + 1)), "expected unfiltered timings")
        attempts.extend(group)
        retries = [row["total_microusd"] for row in group if row["generation"] > 1]
        job_totals.append({
            "job": job, "attempts": len(group),
            "priced_attempts": sum(row["total_microusd"] is not None for row in group),
            "retry_microusd": complete_sum(retries) if retries or not group else 0,
            **{name: complete_sum([row[name] for row in group])
               for name in (*COUNTERS, "total_microusd")},
        })
    require(not meters, "usage row does not match any supplied attempt")

    # Parallel attempts overlap. Do not add their durations as fleet wall time.
    totals = {name: complete_sum([job[name] for job in job_totals])
              for name in (*COUNTERS, "total_microusd", "retry_microusd")}
    provider = totals["provider_microusd"]
    delta = None if None in (provider, bill) else bill - provider
    return {
        "schema": 1, "jobs": len(seen_jobs), "attempts": attempts,
        "job_totals": job_totals, "totals": totals,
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


def worker_usage(export, jobs):
    """A complete allocation export can count one VM shared by many attempts."""
    workers = export.get("workers") if export is not None else None
    if workers is None:
        return dict(paid_starts=None, vm_ms=None, unconfirmed_cleanup=None)
    require(isinstance(workers, list), "expected a list of worker allocations")
    seen, unconfirmed, total = set(), 0, 0
    for worker in workers:
        allocation = worker["allocation"]
        require(isinstance(allocation, str) and allocation.strip() and allocation not in seen,
                "missing or duplicate allocation")
        seen.add(allocation)
        require(worker["job"] in jobs, "worker belongs to another run")
        cleanup = worker.get("cleanup")
        require(cleanup in ("confirmed", "pending", "failed", None), "bad worker cleanup")
        unconfirmed += int(cleanup != "confirmed")
        measured = worker.get("vm_ms")
        if measured is not None:
            count(measured)
        total = None if total is None or measured is None else total + measured
    return dict(paid_starts=len(workers), vm_ms=None if unconfirmed else total,
                unconfirmed_cleanup=unconfirmed)


def measured_run(folder):
    """Bind the externally timed approval window to CLI output, not log text."""
    plan = read(folder / "plan.json")
    submitted = read(folder / "submitted.json")
    verified = read(folder / "verified.json")
    window = read(folder / "elapsed.json")
    usage = folder / "usage.json"
    export = None
    if usage.exists():
        export = read(usage)
        require(isinstance(export, dict), "expected usage object")
    batch, jobs = submitted["batch"], submitted["jobs"]
    require(all(doc["batch"] == batch for doc in (plan, verified, window))
            and (export is None or export["batch"] == batch), "mixed batches")
    require(isinstance(jobs, list) and jobs and verified["jobs"] == jobs == window["jobs"],
            "timer and verification must cover all jobs in order")
    goals, files, model = plan["goals"], plan["files"], plan["model"]
    require(isinstance(goals, list) and len(goals) == len(jobs)
            and isinstance(files, list) and files, "incomplete plan")
    check = verified["verification"]
    require(verified["applied"] is False and check and check["status"] == "passed",
            "expected a passing combined verification before apply")
    require(all(isinstance(s, str) and s.strip() for s in [
        batch, model, check["script_digest"], verified["patch_digest"], verified["head"],
        *goals, *files]), "expected explicit model, files and verification digests")
    for route in ("capsule", "automatic"):
        if plan.get(route) is not None:
            require(plan[route]["model"] == model, "model override differs from plan")
    elapsed = count(window["elapsed_ms"])
    require(elapsed > 0, "missing elapsed time")

    documents, starts, ends = [], [], []
    for index, job in enumerate(jobs, 1):
        document = read(folder / f"timing-{index}.json")
        timing = document["timings"]
        require(timing["job"] == job and timing["attempts"], "missing job timing")
        previous = count(timing["created_ms"])
        starts.append(previous)
        for generation, row in enumerate(timing["attempts"], 1):
            require(row["generation"] == generation, "expected unfiltered timings")
            end = count(row["ended_ms"])
            require(previous <= count(row["granted_ms"]) <= end, "inconsistent clock")
            previous = end
        ends.append(previous)
        documents.append(document)
    observed = max(ends) - min(starts)
    require(elapsed + 1 >= observed, "timer shorter than authority work")
    report = reconcile(documents, export, expected_model=model)
    totals = report["totals"]
    mismatch = report["provider_bill_minus_rows_microusd"]
    workload = (verified["head"], files, goals, plan.get("scope"), model, check["script_digest"])
    metrics = dict(
        approval_to_verified_ms=elapsed, authority_span_ms=observed,
        retries=len(report["attempts"]) - len(jobs), **worker_usage(export, jobs),
        missing_model_records=sum(not a["model_reported"] for a in report["attempts"]),
        outstanding_attempt_cleanup=sum(a["cleanup"] in ("pending", "failed")
                                        for a in report["attempts"]),
        retry_microusd=totals["retry_microusd"],
        provider_microusd=totals["provider_microusd"], model_microusd=totals["model_microusd"],
        provider_bill_minus_rows_microusd=mismatch,
        total_microusd=totals["total_microusd"] if mismatch in (None, 0) else None)
    return workload, set(jobs), verified["patch_digest"], metrics


def savings(before, after, same_patch):
    """Report signed reductions only for comparable, fully accounted runs."""
    reasons = [] if same_patch else ["different_patch"]
    for side, run in (("baseline", before), ("candidate", after)):
        if run["missing_model_records"]:
            reasons.append(side + "_missing_served_model")
        if None in (run["provider_microusd"], run["model_microusd"]):
            reasons.append(side + "_incomplete_charges")
        if run["provider_bill_minus_rows_microusd"] != 0:
            reasons.append(side + "_unreconciled_bill")
        if run["paid_starts"] is None:
            reasons.append(side + "_missing_inventory")
        elif run["unconfirmed_cleanup"] or run["outstanding_attempt_cleanup"]:
            reasons.append(side + "_unconfirmed_cleanup")
        elif run["vm_ms"] is None:
            reasons.append(side + "_missing_lifetime")

    fields = ("approval_to_verified_ms", "paid_starts", "vm_ms", "provider_microusd",
              "model_microusd", "retry_microusd", "total_microusd")
    saved = {name: None if reasons else before[name] - after[name] for name in fields}
    return dict(eligible=not reasons, reasons=reasons, **saved)


def compare(baseline, candidate):
    """Return aggregate observations only. Do not include goals, patches or IDs."""
    inputs, jobs, patch, before = measured_run(baseline)
    other, new_jobs, result, after = measured_run(candidate)
    require(inputs == other, "different workload, model, file scope or verification")
    require(jobs.isdisjoint(new_jobs), "reused jobs are not a second run")
    delta = {key: None if None in (value, after[key]) else after[key] - value
             for key, value in before.items() if key != "provider_bill_minus_rows_microusd"}
    return dict(schema=1, jobs=len(jobs), same_patch=patch == result,
                baseline=before, candidate=after, candidate_minus_baseline=delta,
                savings=savings(before, after, patch == result))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("timings", nargs="*", help="fabric inspect JOB --timings --json files")
    parser.add_argument("--usage", help="normalized attempt usage JSON")
    parser.add_argument("--check-bill", action="store_true",
                        help="exit 1 on unknown or mismatched provider total")
    parser.add_argument("--compare", type=Path, nargs=2, metavar=("BASELINE", "CANDIDATE"),
                        help="compare two verified run directories, see docs/fleet-usage.md")
    args = parser.parse_args()
    if args.compare:
        if args.timings or args.usage or args.check_bill:
            parser.error("--compare reads its own timing and usage files")
        try:
            report = compare(*args.compare)
        except (KeyError, TypeError, OSError, AttributeError, RecursionError, UnicodeError,
                json.JSONDecodeError):
            parser.error("malformed or missing comparison input, see docs/fleet-usage.md")
        except ValueError as error:
            parser.error(str(error))
        print(json.dumps(report, indent=2))
        return 0
    if not args.timings:
        parser.error("supply timing files or --compare BASELINE CANDIDATE")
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
