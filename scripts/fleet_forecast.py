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
from fleet_usage import count, read, reconcile, require


def replay(case):
    fields = {"schema", "private_remaining_ms", "trusted_slot_ms", "deadline_ms",
              "steady_wait_ms", "local_ms", "cloud_ms", "comparable", "cloud_approved",
              "estimated_cost_microusd", "max_estimated_capsule_microusd"}
    require(isinstance(case, dict) and not set(case) - fields, "unknown scenario field")
    require(count(case["schema"]) == 1, "unsupported scenario schema")
    grace = count(case["steady_wait_ms"])
    require(grace <= 60000, "invalid steady wait")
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
    blocked = None
    if not case.get("cloud_approved"):
        blocked = "no_cloud_grant"
    elif cap is not None and (cost is None or cost > cap):
        blocked = "missing_estimate" if cost is None else "over_budget"

    wait = burst = baseline = baseline_route = None
    if not case.get("comparable"):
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
        if deadline is None:
            choice, reason = "bounded_wait", "no_deadline"
        elif wait <= deadline:
            choice, reason = "local", "local_meets_deadline"
        elif burst is not None and burst <= deadline:
            choice, reason = "burst", "only_cloud_meets_deadline"
        else:
            choice, reason = "local", "deadline_unreachable"
    if blocked:
        choice, reason = "local", blocked
    return {
        "schema": 1, "choice": choice, "reason": reason,
        "local_samples": len(local), "cloud_samples": len(cloud),
        "deadline_ms": deadline, "steady_wait_ms": grace, "bounded_wait_route": baseline_route,
        "estimated_ready_ms": {"local": wait, "burst": burst, "bounded_wait": baseline},
        "estimated_cost_microusd": cost, "max_estimated_capsule_microusd": cap,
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


def forecast(case, plan, goal, now):
    """Create only the daemon fields. Never copy goal text, paths or credentials."""
    hints = dict(case)
    observed_at = count(hints.pop("observed_at_ms"))
    validity = count(hints.pop("valid_for_ms"))
    saving = count(hints.pop("min_savings_ms", 1))
    model = hints.pop("model")
    # Reuse the exact scenario schema and validation used by offline replay.
    replay(hints)
    require(0 < validity <= 60000 and observed_at <= now < observed_at + validity,
            "expired or future observation")
    require(hints.get("cloud_approved") and hints.get("comparable"), "no matching evidence")
    require(0 < saving < 2**32, "invalid savings threshold")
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
    for name in ("private_remaining_ms", "trusted_slot_ms"):
        require(count(hints[name]) < 2**32, "invalid timing")
    if "deadline_ms" in hints:
        require(0 < count(hints["deadline_ms"]) < 2**32, "invalid deadline")
    for name in ("local_ms", "cloud_ms"):
        require(3 <= len(hints[name]) <= 1024 and all(0 < t < 2**32 for t in hints[name]),
                "missing or invalid samples")
    for name in ("estimated_cost_microusd", "max_estimated_capsule_microusd"):
        require(count(hints[name]) < 2**64, "missing or invalid price")
    del hints["cloud_approved"], hints["steady_wait_ms"]
    return dict(hints, batch_id=plan["batch"], goal_index=goal, model=model,
                observed_at_ms=observed_at, valid_for_ms=validity, min_savings_ms=saving)


def publish(data, home):
    # Only replace the dedicated forecast in the operator's private authority.
    require(home.is_absolute(), "use an absolute FABRIC_HOME")
    info = home.lstat()
    require(stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid()
            and info.st_mode & 0o077 == 0, "expected private authority")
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
        if args.publish_for:
            data = forecast(read(args.scenario), read(args.publish_for), args.goal,
                            time.time_ns() // 1_000_000)
            publish(data, Path(os.environ["FABRIC_HOME"]))
            print(json.dumps({"batch": data["batch_id"], "goal": args.goal,
                              "expires_ms": data["observed_at_ms"] + data["valid_for_ms"]}))
            return
        report = replay(read(args.scenario))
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
