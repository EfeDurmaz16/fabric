"""Estimate agent activity from owner inspections. Read-only unless explicitly yielding a slot."""

import argparse
from dataclasses import dataclass
import json
import subprocess
import time

from fleet_events import MAX_U64, ULID
from fleet_usage import read, require, unique


FRESH_MS = 7000
STATES = {
    "unknown", "idle", "running", "requires_action", "waiting_for_model", "generating",
    "executing_tool", "waiting_for_permission", "waiting_for_input", "waiting_for_auth",
    "waiting_for_dependency", "checkpointing", "restoring",
}


def identifier(value):
    require(isinstance(value, str) and ULID.fullmatch(value), "expected a canonical ULID")
    return value


def number(value, limit=MAX_U64):
    require(type(value) is int and 0 <= value <= limit, "invalid counter")
    return value


def generation(value):
    if isinstance(value, str):
        require(value.isascii() and value.isdigit() and len(value) <= 20
                and not value.startswith("0"), "invalid generation")
        value = int(value)
    require(number(value) > 0, "invalid generation")
    return value


@dataclass(frozen=True)
class Event:
    seq: int
    elapsed: int
    state: str
    background: int
    children: int
    plan: tuple

    @property
    def bucket(self):
        # Child sessions can remain listed after work stops.
        return "background" if self.background else self.state


def event_of(row):
    activity = row.get("activity")
    if activity is None:
        return None
    state = activity["state"]
    children = activity["children"]
    require(number(activity["seq"]) > 0, "invalid event sequence")
    require(isinstance(children, list) and len(children) <= 32, "invalid children")
    done, total = activity.get("plan_done"), activity.get("plan_total")
    if done is not None or total is not None:
        require(number(done, 2**32 - 1) <= number(total, 2**32 - 1), "invalid plan")
    return Event(activity["seq"], number(activity["elapsed_ms"]),
                 state if state in STATES else "unknown",
                 number(activity["background"], 2**32 - 1), len(children), (done, total))


def inspection(doc):
    # The CLI adds an outer job key to the wire Inspection.
    view = doc if "attempts" in doc["job"] else doc["job"]
    job = view["job"]
    job_id = identifier(job["job"])
    current = generation(job["generation"])
    rows = job["attempts"]
    require(isinstance(rows, list), "invalid attempts")
    if not rows or job["state"] != "active":
        return job_id, None, None, False
    row = rows[-1]
    require(generation(row["generation"]) == current, "grant mismatch")
    if row["status"] != "running":
        return job_id, None, None, False
    key = (identifier(row["attempt"]), current)
    event = event_of(row)
    # Eligibility here is only a hint. The authority checks the exact grant,
    # replay policy, placement, single-slot capacity and beneficiary at yield.
    tasks = job.get("tasks")
    safe = (event is not None and event.bucket == "idle" and not event.children
            and row["activity"].get("permission") is None
            and isinstance(tasks, list) and len(tasks) == 1
            and tasks[0]["task"] == job["primary_task"] == row["task"]
            and tasks[0]["state"] == "open"
            and view.get("parked") is False
            and all(view.get(field) == [] for field in ("provider_operations", "blockers", "residuals")))
    return job_id, key, event, safe


def counters():
    return dict.fromkeys(sorted(STATES | {"background"}), 0)


class Activity:
    def __init__(self, job=None):
        self.job = job
        self.attempts = {}
        self.events = {}
        self.observer = counters()
        self.occupancy_ms = 0
        self.previous = None
        self.idle_ms = 0
        self.samples = 0

    def observe(self, doc, now=None):
        job, key, event, safe = inspection(doc)
        require(self.job in (None, job), "different job")
        self.job = job
        if now is not None:
            number(now)
        if key:
            self.attempts.setdefault(key, counters())
        gap = False
        if self.previous:
            last_key, last, last_safe, then = self.previous
            require((then is None) == (now is None), "mixed observer clocks")
            delta = number(now - then) if now is not None else None
            same = key == last_key and event is not None and last is not None
            gap = delta is not None and delta >= FRESH_MS
            idle_update = (same and safe and last_safe and event.seq == last.seq + 1
                           and event.elapsed >= last.elapsed)
            stable = same and not gap and (event == last or idle_update)
            if delta is not None:
                self.observer[event.bucket if stable else "unknown"] += delta
                if key and key == last_key and not gap:
                    self.occupancy_ms += delta
            self.idle_ms = self.idle_ms + delta if (
                stable and safe and last_safe and delta is not None) else 0
        if key and event:
            # Retain a grant's last event across missing inspections only to
            # bound the unknown interval. Never bridge a missing sample as idle.
            last_seen = self.samples
            prior = self.events.get(key)
            if prior is not None:
                old, index = prior
                require(event == old or (event.seq > old.seq and event.elapsed >= old.elapsed),
                        "conflicting or reversed activity")
                missing = gap or index + 1 != self.samples
                if event == old and missing:
                    # A repeated heartbeat cannot fill an earlier observation gap.
                    last_seen = index
                contiguous = not missing and event.seq == old.seq + 1
                bucket = old.bucket if contiguous else "unknown"
                self.attempts[key][bucket] += event.elapsed - old.elapsed
            self.events[key] = event, last_seen
        self.previous = key, event, safe, now
        self.samples += 1

    def report(self):
        return dict(schema=1, job=self.job, samples=self.samples,
                    observer_ms=self.observer if self.previous[3] is not None else None,
                    observed_idle_streak_ms=self.idle_ms,
                    attempts=[dict(attempt=a, generation=g, runner_ms=totals)
                              for (a, g), totals in self.attempts.items()],
                    observed_occupancy_ms=self.occupancy_ms if self.previous[3] is not None else None,
                    provider_microusd=None)


class YieldRefused(ValueError):
    """A local refusal before attempting a write."""


def managed(*args):
    command = ["fabric", "managed", *args, "--json"]
    result = subprocess.run(command, capture_output=True, check=True, timeout=5)
    return json.loads(result.stdout, object_pairs_hook=unique)


def live(args):
    job = identifier(args.job)
    target = None
    if args.preempt_for:
        require(identifier(args.preempt_for) != job and args.trust_runner and args.replay_safe,
                "yield needs a different queued job, --trust-runner and --replay-safe")
        target = identifier(args.attempt), generation(args.generation)
    else:
        require(not (args.trust_runner or args.replay_safe or args.attempt or args.generation),
                "yield options require --preempt-for")
    stats = Activity(job)
    for index in range(args.samples):
        if index:
            time.sleep(1)
        doc = managed("inspect", job)
        stats.observe(doc, time.monotonic_ns() // 1_000_000)
        if target and stats.previous[0] != target:
            raise YieldRefused("the requested grant is not running")
    if not target:
        return stats.report()
    if stats.idle_ms < args.idle_ms:
        raise YieldRefused(f"only {stats.idle_ms} ms of continuous eligible idle time")
    # Re-read immediately. Only the authority can fence an attempt atomically.
    last_event = stats.previous[1]
    stats.observe(managed("inspect", job), time.monotonic_ns() // 1_000_000)
    if stats.previous[:2] != (target, last_event) or stats.idle_ms < args.idle_ms:
        raise YieldRefused("idle grant changed before yield")
    result = managed("preempt", job, "--attempt", args.attempt,
                     "--urgent", args.preempt_for, "--replay-safe")
    require(result["outcome"] in ("requested", "unchanged"), "unexpected yield reply")
    return dict(stats.report(), preemption=result["outcome"])


def run(args):
    if args.files:
        require(not any((args.job, args.preempt_for, args.attempt, args.generation,
                         args.trust_runner, args.replay_safe)), "stored samples are read-only")
        stats = Activity()
        for path in args.files:
            doc = read(path)
            if "observed_ms" in doc:
                stats.observe(doc["inspection"], number(doc["observed_ms"]))
            else:
                stats.observe(doc)
        return stats.report()
    require(args.job and args.samples > 0 and args.idle_ms >= 15000,
            "provide inspect files or --job, positive samples and at least 15000 ms idle")
    return live(args)


def main():
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("files", nargs="*", help="inspect JSON documents in observation order")
    parser.add_argument("--billable-ms", type=int, help="externally metered compute time for this job")
    parser.add_argument("--rate-microusd-hour", type=int, help="flat rate in microdollars per hour")
    parser.add_argument("--job", help="inspect this job live on the owner socket")
    parser.add_argument("--samples", type=int, default=2, help="live samples one second apart")
    parser.add_argument("--preempt-for", help="request a yield to this queued job after sampling")
    parser.add_argument("--attempt", help="exact running attempt to yield")
    parser.add_argument("--generation", help="expected generation of this grant")
    parser.add_argument("--idle-ms", type=int, default=60000, help="minimum continuous idle for yield")
    parser.add_argument("--trust-runner", action="store_true", help="trust this runner's activity hints")
    parser.add_argument("--replay-safe", action="store_true", help="confirm replay has no unsafe effects")
    try:
        args = parser.parse_args()
        rate = None if args.rate_microusd_hour is None else number(args.rate_microusd_hour)
        billed = None if args.billable_ms is None else number(args.billable_ms)
        report = run(args)
        report["billable_compute_ms"] = billed
        report["rate_microusd_hour"] = rate
        for source in ("observed_occupancy", "billable_compute"):
            ms = report[source + "_ms"]
            report[source + "_estimate_microusd"] = (
                None if rate is None or ms is None else (ms * rate + 1_800_000) // 3_600_000)
        print(json.dumps(report, sort_keys=True))
    except YieldRefused as error:
        parser.error(str(error))
    except (OSError, subprocess.SubprocessError, ValueError, KeyError, TypeError, IndexError):
        parser.error("invalid samples, options or CLI response, or yield refused. Inspect both jobs before retrying")


if __name__ == "__main__":
    main()
