"""Replay a pair offline or publish a time-limited forecast for a reviewed batch."""

import argparse
import json
import os
from pathlib import Path
import re
import stat
import sys
import tempfile
import time

from fleet_capacity import p95
from fleet_usage import count, measured_run, read, reconcile, require


def label(value):
    require(isinstance(value, str) and value.strip() and len(value) <= 256, "invalid label")
    return value


def quota_window(case):
    """Return (blocked, remaining_ms) on the authority observation clock."""
    if "quota" not in case:
        return False, 0
    observed_at = count(case["observed_at_ms"])
    target = label(case["model"]), label(case["model_route"])
    require(isinstance(case["quota"], list), "expected quota events")
    wait = 0
    for event in case["quota"]:
        require(isinstance(event, dict) and not set(event) - {
            "model", "model_route", "status", "observed_at_ms", "retry_after_ms"
        } and count(event["status"]) == 429, "invalid throttle event")
        route = label(event["model"]), label(event["model_route"])
        at = count(event["observed_at_ms"])
        require(at <= observed_at, "future quota event")
        delay = event.get("retry_after_ms")
        if delay is not None:
            count(delay)
        if route == target:
            # A missing Retry-After is unresolved until the source clears it.
            wait = None if delay is None or wait is None else max(wait, at + delay - observed_at)
    return wait != 0, wait


def private_dir(path):
    info = path.lstat()
    require(stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid()
            and info.st_mode & 0o077 == 0, "expected private directory")


def history_price(export, job, metrics):
    """Only attribute a reconciled provider charge with confirmed termination."""
    if (metrics["provider_bill_minus_rows_microusd"] != 0 or metrics["vm_ms"] is None
            or metrics["outstanding_attempt_cleanup"]):
        return None
    rows = [row for row in export["rows"] if row["job"] == job]
    if not rows or not any(w["job"] == job for w in export["workers"]):
        return None
    return sum(count(row["provider_microusd"]) for row in rows)


def check_history_target(profile, plan, goal):
    require(count(profile["goal_index"]) == goal
            and all(plan[k] == profile[k] for k in ("goals", "files", "scope")),
            "history does not match preview")


def ingest(case, directory, plan=None, goal=None):
    """Reduce verified fleet_usage runs for one selected goal to daemon samples."""
    require(isinstance(case, dict), "expected a history scenario")
    hints = dict(case)
    profile = hints.pop("profile")
    require(not set(hints).intersection({"local_ms", "cloud_ms", "comparable",
                                        "estimated_cost_microusd", "model_route"}),
            "cannot mix measured and manual evidence")
    require(set(profile) == {"head", "files", "goals", "scope", "script_digest",
                             "resources", "model_route", "goal_index"}, "invalid profile")
    index = count(profile["goal_index"])
    target = (label(profile["head"]), profile["files"], profile["goals"], profile["scope"],
              label(hints["model"]), label(profile["script_digest"]))
    resources = label(profile["resources"])
    hints["model_route"] = label(profile["model_route"])
    now = count(hints["observed_at_ms"])
    count(hints["max_estimated_capsule_microusd"])
    scopes = profile["scope"]["goals"]
    require(isinstance(scopes, list) and 1 <= index <= len(profile["goals"]) == len(scopes),
            "invalid history goal")
    for names in scopes:
        require(isinstance(names, list) and names and all(name in profile["files"] for name in names),
                "invalid goal scope")
    if plan is not None:
        check_history_target(profile, plan, goal)

    private_dir(directory)
    seen, prices = set(), []
    samples = {"local": [], "cloud": []}
    for folder in sorted(directory.iterdir()):
        private_dir(folder)
        for file in folder.iterdir():
            info = file.lstat()
            require(stat.S_ISREG(info.st_mode) and info.st_uid == os.getuid()
                    and info.st_nlink == 1 and not info.st_mode & 0o022, "unsafe run file")
        workload, jobs, _, metrics = measured_run(folder)
        placement = read(folder / "placement.json")
        fields = {"schema", "batch", "job", "route", "resources", "model_route"}
        if placement["route"] == "cloud":
            fields.add("requested_ms")
        require(set(placement) == fields and count(placement["schema"]) == 1
                and placement["route"] in samples
                and placement["batch"] == read(folder / "submitted.json")["batch"]
                and placement["job"] in jobs, "unbound route evidence")
        if (workload != target or placement["resources"] != resources
                or placement["model_route"] != hints["model_route"]):
            continue
        timing = read(folder / f"timing-{index}.json")["timings"]
        if timing["job"] != placement["job"]:
            continue
        require(seen.isdisjoint(jobs), "repeated run")
        require(not metrics["missing_model_records"], "unknown served model")
        seen.update(jobs)
        route = placement["route"]
        export = read(folder / "usage.json")
        start = timing["attempts"][0]["granted_ms"]
        end = timing["attempts"][-1]["ended_ms"]
        if route == "cloud":
            requested = count(placement["requested_ms"])
            require(timing["created_ms"] <= requested <= start, "bad capacity timestamp")
            start = requested
            prices.append(history_price(export, timing["job"], metrics))
        else:
            require(not any(w["job"] == timing["job"] for w in export.get("workers") or []),
                    "paid worker in local history")
        require(end <= now and 0 < end - start < 2**32, "invalid history duration")
        samples[route].append(end - start)
        require(len(samples[route]) <= 1024, "too many samples")

    comparable = min(map(len, samples.values())) >= 3
    price = max(prices) if comparable and None not in prices else None
    return dict(hints, local_ms=samples["local"], cloud_ms=samples["cloud"],
                comparable=comparable, estimated_cost_microusd=price)


def check_schema(case):
    fields = {"schema", "private_remaining_ms", "trusted_slot_ms", "deadline_ms",
              "steady_wait_ms", "local_ms", "cloud_ms", "comparable", "cloud_approved",
              "estimated_cost_microusd", "max_estimated_capsule_microusd", "min_savings_ms",
              "max_microusd_per_second_saved", "quota", "model", "model_route",
              "observed_at_ms", "valid_for_ms"}
    require(isinstance(case, dict) and not set(case) - fields, "unknown scenario field")
    require(count(case["schema"]) == 1, "unsupported scenario schema")


def replay(case):
    check_schema(case)
    grace = count(case["steady_wait_ms"])
    require(grace <= 60000, "invalid steady wait")
    for name in ("model", "model_route"):
        if name in case:
            label(case[name])
    if "observed_at_ms" in case:
        count(case["observed_at_ms"])
    if "valid_for_ms" in case:
        require(0 < count(case["valid_for_ms"]) <= 60000, "invalid validity")
    throttled, retry = quota_window(case)
    saving = count(case.get("min_savings_ms", 1))
    require(0 < saving < 2**32, "invalid savings threshold")
    for name in ("comparable", "cloud_approved"):
        require(type(case.get(name, False)) is bool, "expected a boolean")
    for name in ("private_remaining_ms", "trusted_slot_ms", "deadline_ms",
                 "estimated_cost_microusd", "max_estimated_capsule_microusd"):
        if case.get(name) is not None:
            count(case[name])
    local, cloud = case.get("local_ms", []), case.get("cloud_ms", [])
    for samples in (local, cloud):
        require(isinstance(samples, list), "expected a duration array")
        for sample in samples:
            count(sample)

    private, slot = case.get("private_remaining_ms"), case.get("trusted_slot_ms")
    deadline = case.get("deadline_ms")
    cost = case.get("estimated_cost_microusd")
    cap = case.get("max_estimated_capsule_microusd")
    priced = "max_microusd_per_second_saved" in case
    if priced:
        rate = count(case["max_microusd_per_second_saved"])
        require(0 < rate < 2**64, "invalid rate")
        if cost is not None:
            saving = max(saving, (cost * 1000 + rate - 1) // rate)
    blocked = None
    if not case.get("cloud_approved"):
        blocked = "no_cloud_grant"
    elif priced and cost is None:
        blocked = "missing_estimate"
    elif cap is not None and (cost is None or cost > cap):
        blocked = "missing_estimate" if cost is None else "over_budget"

    wait = burst = baseline = baseline_route = None
    if throttled:
        choice, reason = "defer", "model_throttled"
    elif not case.get("comparable"):
        choice, reason = "bounded_wait", "incomparable"
    elif None in (private, slot) or min(len(local), len(cloud)) < 3:
        choice, reason = "bounded_wait", "insufficient_history"
    else:
        # Compare readiness of the pair. The private job runs through the grace period.
        wait = max(private, slot + p95(local))
        cloud_total = p95(cloud)
        if not blocked:
            burst = max(private, cloud_total)
        if blocked or slot <= grace:
            baseline_route, baseline = "local", wait
        else:
            baseline_route, baseline = "burst", max(private, grace + cloud_total)
        if deadline is None and not (priced or "min_savings_ms" in case):
            choice, reason = "bounded_wait", "no_deadline"
        elif deadline is not None and wait <= deadline:
            choice, reason = "local", "local_meets_deadline"
        elif deadline is not None and burst is not None and burst > deadline:
            choice, reason = "local", "deadline_unreachable"
        elif burst is None or wait - burst < saving:
            choice, reason = "local", "insufficient_savings"
        else:
            choice = "burst"
            reason = "only_cloud_meets_deadline" if deadline is not None else "sufficient_savings"
    if blocked:
        choice, reason = "local", blocked
    return {
        "schema": 1, "choice": choice, "reason": reason,
        "local_samples": len(local), "cloud_samples": len(cloud),
        "deadline_ms": deadline, "steady_wait_ms": grace, "bounded_wait_route": baseline_route,
        "estimated_ready_ms": {"local": wait, "burst": burst, "bounded_wait": baseline},
        "estimated_cost_microusd": cost, "max_estimated_capsule_microusd": cap,
        "min_savings_ms": saving, "quota_blocked": throttled, "retry_in_ms": retry,
    }


def observed(documents, decision_ms, usage=None):
    """Report the recorded pair end, without treating it as proof of success."""
    require(len(documents) == 2, "expected two timing files")
    count(decision_ms)
    report = reconcile(documents, usage)
    ends = []
    for doc in documents:
        job = doc["timings"]
        previous = count(job["created_ms"])
        require(previous <= decision_ms, "job created after decision")
        attempts = job["attempts"]
        require(attempts, "expected a completed job")
        for generation, attempt in enumerate(attempts, 1):
            require(attempt["generation"] == generation, "expected unfiltered timings")
            grant, end = count(attempt["granted_ms"]), count(attempt["ended_ms"])
            require(previous <= grant <= end, "inconsistent attempt timestamps")
            previous = end
        require(previous >= decision_ms, "job ended before decision")
        ends.append(previous)
    return {
        "pair_end_ms": max(ends) - decision_ms,
        "attempts": len(report["attempts"]),
        "provider_microusd": report["totals"]["provider_microusd"],
        "model_microusd": report["totals"]["model_microusd"],
        "provider_bill_minus_rows_microusd": report["provider_bill_minus_rows_microusd"],
    }


def forecast(case, plan, goal, now=None, *, history=None):
    """Create only the daemon fields. Never copy goal text, paths or credentials."""
    require(isinstance(case, dict), "expected scenario")
    hints = dict(case)
    if history is not None:
        profile = hints.pop("profile")
        check_history_target(profile, plan, goal)
        require("model_route" not in hints, "ambiguous quota route")
        hints["model_route"] = label(profile["model_route"])
    check_schema(hints)
    throttled, _ = quota_window(hints)
    if history is not None and not throttled:
        hints = ingest(case, history)
    observed_at = count(hints["observed_at_ms"])
    validity = count(hints["valid_for_ms"])
    model = label(hints["model"])
    if now is None:
        now = time.time_ns() // 1_000_000
    require(0 < validity <= 60000 and observed_at <= now < observed_at + validity,
            "expired or future observation")
    require(plan["submitted"] is False and re.fullmatch("[a-f0-9]{64}", plan["batch"]),
            "expected a routed preview")
    route = plan["automatic"]
    require(isinstance(model, str) and 0 < len(model) <= 128
            and model == plan["model"] == route["model"], "model mismatch")
    require(route["replay_safe"] is True and count(route["max_starts"]) == 1,
            "missing replay consent")
    require(isinstance(plan["goals"], list) and 1 <= count(goal) <= len(plan["goals"])
            and len(plan["scope"]["goals"]) == len(plan["goals"])
            and goal - 1 in [count(i) for i in route["goal_indices"]], "ineligible goal")
    if throttled:
        # A denial must supersede the previous permit even without pricing or
        # history. The daemon checks comparable and min_savings before pricing.
        return dict(schema=1, batch_id=plan["batch"], goal_index=goal, model=model,
                    observed_at_ms=observed_at, valid_for_ms=validity, comparable=False,
                    min_savings_ms=0, local_ms=[], cloud_ms=[], trusted_slot_ms=0,
                    private_remaining_ms=0, estimated_cost_microusd=0,
                    max_estimated_capsule_microusd=0)
    saving = replay(hints)["min_savings_ms"]
    hints.pop("quota", None)
    hints.pop("model_route", None)
    require(hints.get("cloud_approved") and hints.get("comparable"), "no matching evidence")
    require(0 < saving < 2**32, "invalid savings threshold")
    for name in ("private_remaining_ms", "trusted_slot_ms"):
        require(count(hints[name]) < 2**32, "invalid timing")
    if "deadline_ms" in hints:
        require(0 < count(hints["deadline_ms"]) < 2**32, "invalid deadline")
    for name in ("local_ms", "cloud_ms"):
        require(3 <= len(hints[name]) <= 1024 and all(0 < t < 2**32 for t in hints[name]),
                "missing or invalid samples")
    for name in ("estimated_cost_microusd", "max_estimated_capsule_microusd"):
        require(count(hints[name]) < 2**64, "missing or invalid price")
    if hints.pop("max_microusd_per_second_saved", None) is not None:
        # The daemon checks max(route price, forecast price) again under lock.
        # A higher live price needs a new minimum savings calculation.
        hints["max_estimated_capsule_microusd"] = min(
            hints["max_estimated_capsule_microusd"], hints["estimated_cost_microusd"])
    del hints["cloud_approved"], hints["steady_wait_ms"]
    return dict(hints, batch_id=plan["batch"], goal_index=goal, min_savings_ms=saving)


def publish(data, home):
    # Only replace the dedicated forecast in the operator's private authority.
    require(home.is_absolute(), "use an absolute FABRIC_HOME")
    private_dir(home)
    destination = home / "forecast.json"
    with tempfile.NamedTemporaryFile(mode="w", dir=home, delete=False) as temp:
        try:
            json.dump(data, temp, separators=(",", ":"))
            temp.flush()
            os.fsync(temp.fileno())
            os.replace(temp.name, destination)
        finally:
            Path(temp.name).unlink(missing_ok=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("scenario", help="scenario JSON (see docs/fleet-forecast.md)")
    parser.add_argument("--history", type=Path, help="private directory of verified run folders")
    parser.add_argument("--observed", nargs=2, metavar=("PRIVATE", "PUBLIC"),
                        help="two unfiltered inspect --timings --json files")
    parser.add_argument("--decision-ms", type=int, help="decision time on the authority clock")
    parser.add_argument("--usage", help="normalized fleet_usage.py export for the pair")
    parser.add_argument("--publish-for", metavar="PLAN", help="routed JSON preview for FABRIC_HOME")
    parser.add_argument("--goal", type=int, help="one eligible goal number, starting at 1")
    args = parser.parse_args()
    if bool(args.publish_for) != (args.goal is not None) or (args.publish_for and args.observed):
        parser.error("use --publish-for with --goal, separately from --observed")
    if bool(args.observed) != (args.decision_ms is not None) or (args.usage and not args.observed):
        parser.error("use --observed with --decision-ms and optional --usage")
    try:
        case = read(args.scenario)
        if args.publish_for:
            data = forecast(case, read(args.publish_for), args.goal, history=args.history)
            publish(data, Path(os.environ["FABRIC_HOME"]))
            print(json.dumps({"batch": data["batch_id"], "goal": args.goal,
                              "quota_blocked": not data["comparable"],
                              "expires_ms": data["observed_at_ms"] + data["valid_for_ms"]}))
            return
        report = replay(ingest(case, args.history) if args.history else case)
        report["observed"] = None
        if args.observed:
            report["observed"] = observed([read(path) for path in args.observed],
                                          args.decision_ms, read(args.usage) if args.usage else None)
    except (KeyError, TypeError, OSError, ValueError, AttributeError, RecursionError):
        parser.error("missing or invalid input, see docs/fleet-forecast.md")
    json.dump(report, sys.stdout, indent=2)
    print()


if __name__ == "__main__":
    main()
