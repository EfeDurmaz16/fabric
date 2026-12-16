# Account for managed agent activity

Watch one job on its authority. These reads call `fabric managed inspect
JOB --json` once per sample, with a one-second pause between calls.
By default the script only observes. With the [fleet bundle](fleet-install.md),
replace `scripts/fleet_activity.py` below with `"$dest/fleet_activity.py"`.

```sh
python3 scripts/fleet_activity.py --job "$JOB" --samples 65
python3 scripts/fleet_activity.py first.json second.json third.json
```

For offline use, pass one saved inspection per file, in order. Keep those
files private because they can contain goals and notes. To include observer
timing, wrap **each** inspection in an object with `observed_ms` from one
monotonic clock and `inspection` containing the CLI document. Plain files
have no observer clock. Stored observations cannot trigger a yield.

## Read the two clocks separately

| Field | Meaning |
| --- | --- |
| `attempts[].runner_ms` | Milliseconds between the first and last observed runner events on this grant. Consecutive events assign the interval to the earlier state. A skipped sequence, missing sample or known polling gap of at least seven seconds makes the interval unknown. Repeated events add zero. |
| `observer_ms` | Elapsed time between timed inspections. Samples under seven seconds apart on the same grant count for unchanged events or consecutive eligible idle updates. Transitions, expired hints and gaps go to unknown. |
| `observed_occupancy_ms` | Observed intervals under seven seconds with the same running grant at both ends, including unknown activity. |
| `observed_idle_streak_ms` | Current uninterrupted observer time satisfying the local eligibility checks below. |

For example, if the runner reports model wait at 100 ms and a tool at
350 ms on successive events, the runner estimate adds 250 ms of model
wait. The observer assigns the polling interval to unknown. Never add
these clocks. Neither extrapolates beyond its samples. A positive background
count takes the whole interval once under `background`. A listed child
blocks a yield even when its session is idle.
A quiet log alone cannot establish idle time. Unobserved attempts have
no rows, and a single event establishes no runner duration.

## Estimate a flat rate

```sh
python3 scripts/fleet_activity.py first.json second.json \
  --rate-microusd-hour 360000 --billable-ms 20000
```

At this illustrative rate, an independently metered 20 seconds for the
same job and window gives `billable_compute_estimate_microusd` of 2000.
The script separately prices observed occupancy when observer timing
exists. Each estimate rounds to the nearest microdollar. Missing inputs
leave the estimate null. Omit `--billable-ms` without attributable metering.
The script never infers paid lifetime, savings or CPU usage from an agent
state. `provider_microusd` stays null. Use [fleet usage](fleet-usage.md)
to reconcile allocations, model charges and actual bills.

## Yield an idle slot to queued work

Only use this with a trusted runner and a job you have verified is safe to
interrupt and replay even if work resumes during the final inspection.
Check [the runner and queue requirements](managed-jobs.md#yield-one-slot-to-a-queued-job)
first. Use the exact running attempt and generation from the owner inspection.

```sh
python3 scripts/fleet_activity.py --job "$JOB" --samples 65 \
  --attempt "$ATTEMPT" --generation "$GENERATION" \
  --preempt-for "$URGENT" --trust-runner --replay-safe
```

The final continuous idle window must reach 60 seconds by default
(`--idle-ms` minimum 15000). Allow enough samples. Only an explicit
`idle` state on the sole open primary with no background work, children,
pending permission, provider operations, blockers or residuals qualifies.
An idle update can advance by one sequence number with a nondecreasing
timestamp. Skipped updates, missing hints and polling gaps of seven seconds
or more reset the window. Waiting for input, permission,
authentication, a dependency or the model never qualifies. A changed grant
aborts the request.

The script checks once more and requests `managed preempt` at most once.
This final read must match the exact grant and event, even for idle updates.
Activity can change after this read. The authority fences the attempt and
checks the queued beneficiary. The runner must verify the cut before
terminating the source. The job continues when capacity returns. This
temporary yield requires a real queued job on a single-slot runner and
excludes leased Capsule workers. There is no indefinite park, cancellation
or provider shutdown here.

A `requested` or `unchanged` reply confirms only the request. Inspect both
jobs for the actual outcome, including after a lost reply. Retrying the
same job, attempt and beneficiary uses the same authority operation.
