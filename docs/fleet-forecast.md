# Would starting a worker change when both jobs finish?

Replay one private job and one independent job eligible for either route.
The default Python 3.9+ command works offline. It never submits jobs,
starts workers or changes the [overflow policy](warm-capacity.md).
The separate publish mode below can affect already approved work.

Save this synthetic scenario as `case.json` and run
`python3 scripts/fleet_forecast.py case.json` from the checkout.

```json
{
  "schema": 1, "private_remaining_ms": 50000, "trusted_slot_ms": 5000,
  "deadline_ms": 55000, "steady_wait_ms": 5000,
  "cloud_approved": true, "comparable": true,
  "local_ms": [14000, 15000, 14000],
  "cloud_ms": [28000, 26000, 27000]
}
```

Change only `trusted_slot_ms` to 50000 and replay.

| Next slot | Wait for local | Burst immediately | Bounded wait | Forecast |
| --- | ---: | ---: | ---: | --- |
| 5 s | 50 s | 50 s | 50 s | Local meets the target |
| 50 s | 65 s | 50 s | 50 s | Only cloud meets the target |

Both rows tie the existing grace policy on predicted finish. Neither proves
a speedup. Bounded wait assumes one eligible job, a local grant up to and
including the grace boundary, otherwise a cloud start at that boundary.

## Inputs and limits

Use nonnegative integer milliseconds from the same decision instant. The
private job continues while its sibling waits. Compare its remaining time
with the sibling's finish and take the later of the two, before joint checks.
Use local durations from grant to end and cloud durations from requesting
capacity to end, including setup and transfer once. Use matched workloads,
models and resource limits before setting `comparable`. Never include secrets.

The trial uses the nearest rank p95 with at least three samples per route
(the maximum for three). This is a heuristic. Missing history, unmatched
runs, unknown slot or private finish defer to bounded wait. With a deadline,
only burst when that alone meets it and the required time saving is met.
Without a deadline, offline replay defers to bounded wait unless you
explicitly request a minimum saving or a price per second saved.
An absent or false `cloud_approved` always keeps the job local. To model a
[budget](fleet-budget.md), supply `max_estimated_capsule_microusd` for the
remaining allowance. A missing or excessive `estimated_cost_microusd`
then blocks cloud. Keep costs unknown without evidence.

## Derive samples from completed runs

Use a dedicated private directory with one [verified run](fleet-usage.md)
per child directory. Set both levels to mode 0700. Keep these inputs
outside the project. Use a trusted, stable snapshot owned by the operator
with regular files, no links and no group or other write access. The tool
reads each run on every invocation. It never watches the directory.

Each run needs its own `usage.json`, including the actual `served_model`
for every attempt, and one `placement.json` like this.

```json
{
  "schema": 1, "batch": "historical-batch", "job": "historical-job",
  "route": "cloud", "requested_ms": 1797000000020,
  "resources": "2cpu-4g-v1", "model_route": "team-east"
}
```

Record the actual route for the selected job across all retries. Use
`local` for steady capacity and omit `requested_ms`. For `cloud`, capture
the first capacity request on the authority clock, from job creation
through first grant. A grant alone cannot supply this timestamp. Exclude
mixed-route runs. Set `resources` to a stable label for the tested limits,
tools and worker configuration. Use a nonsecret label for the shared model
quota in `model_route`. Change these labels when the conditions change.

For example, use a history scenario like this in `history-case.json`.

```json
{
  "schema": 1, "model": "demo", "observed_at_ms": 1797001000000,
  "valid_for_ms": 15000, "private_remaining_ms": 50000,
  "trusted_slot_ms": 50000, "steady_wait_ms": 5000, "deadline_ms": 55000,
  "cloud_approved": true, "max_estimated_capsule_microusd": 10000,
  "max_microusd_per_second_saved": 500,
  "profile": {
    "head": "commit", "script_digest": "owner-check", "goal_index": 2,
    "goals": ["private task", "public task"], "files": ["a", "b"],
    "scope": {"goals": [["a"], ["b"]]},
    "resources": "2cpu-4g-v1", "model_route": "team-east"
  },
  "quota": []
}
```

```sh
python3 -B scripts/fleet_forecast.py history-case.json --history "$HISTORY"
```

Use one-based goal numbers here and with `--goal`. The script matches all
profile fields and the model. It checks the ordered files, goals, scope
and selected goal again against the routed preview during publication.
The operator must check the current commit, check digest, resources and
quota label because the preview lacks those fields. Keep failed runs in
a separate record. Estimates describe completed, verified runs only.

The tool derives `local_ms`, `cloud_ms`, `comparable` and
`estimated_cost_microusd`. Omit those four inputs. Each sample runs from
first grant or capacity request through the final end, including retries.
The tool rejects reused jobs. Require 3 to 1024 comparable runs per route.
The price is the maximum observed cloud provider charge for the selected
job across those runs, summing all its attempts within each run. Supply a
matching provider bill and a complete allocation inventory with measured
lifetimes and confirmed cleanup. An unknown price blocks a positive forecast.
This estimate excludes model fees and steady hardware costs.

## Limit the price of an earlier finish

Optionally set `max_microusd_per_second_saved` to a positive integer in
either mode. A worker estimate of 1200 microUSD at 500 microUSD per second
requires the pair to finish at least 2400 ms earlier. The calculation
rounds up to whole milliseconds and preserves any higher `min_savings_ms`.
The published price ceiling is also limited to the estimate so a higher
live route price requires a new observation. A cheaper route cannot relax
the existing budget, approval or deadline requirements.

## Respect a shared model quota

Supply a current list of normalized HTTP 429 events in `quota`. For
manual samples also set `model`, `model_route` and `observed_at_ms` on
the scenario. The script does not poll a provider or read raw headers.
Convert Retry-After to milliseconds from the event on the authority clock.
For example, a five-second retry delay is represented by this event.

```json
{
  "model": "demo", "model_route": "team-east", "status": 429,
  "observed_at_ms": 1797000999000, "retry_after_ms": 5000
}
```

At the example observation the retry window has 4000 ms left. The latest
expiry for the same model and route wins. Missing delay keeps the route
blocked until the source clears that event. An omitted list disables
this check. Keep outstanding events in every new observation. With a
matching throttle, replay with an approved route reports `defer` and
withholds finish estimates.

Publishing a matching throttle checks freshness, the routed preview and
goal eligibility, then atomically replaces the prior forecast with a denial.
This step skips history reads and price checks so missing samples or an
unreconciled bill cannot preserve a previous permit. In the denial record,
`comparable: false`, zero minimum savings and empty samples prevent a start.
The required numeric fields contain zero placeholders. Do not use them as
measurements. Publish a fresh observation after recovery. An invalid target,
stale observation or failed write leaves any prior observation in force
until expiry. This gate cannot pause ordinary workers or revoke a start
already granted.

## Compare a recorded run

```sh
python3 scripts/fleet_forecast.py case.json --observed private.json public.json \
  --decision-ms 1797000000000 --usage usage.json
```

Supply two complete, unfiltered [timing files](observability.md) from one
authority, the actual decision timestamp on its clock and optionally the
normalized attempt usage export. `observed.pair_end_ms` measures elapsed
time to the later recorded end. Costs include retries and stay null when
incomplete. Check the provider bill difference separately. Timing alone
cannot establish success, comparable routes, paid worker time, the outcome
of another placement or when a verified combined patch was ready.

## Use a forecast on the authority

Set `FABRIC_FORECAST=1` during [route setup](fleet-readiness.md) to require
an observation for automatic starts. A custom pool can instead set
`forecast_file = "forecast.json"` in `[overflow]`. Without this setting,
the usual grace and capacity rules still apply. Fixed routes are separate.

Save the **routed** preview from [the CLI](fleet-console.md#let-a-selected-job-use-spare-capacity)
with `--json` as `plan.json` in a private directory outside your project.
Have the operator supply an observation in `case.json`. Use the replay
fields above plus the following. Do not publish synthetic samples.

| Field | Value |
| --- | --- |
| `observed_at_ms` | Authority Unix time in milliseconds when the queue was observed |
| `valid_for_ms` | Lifetime from observation, 1 to 60000 ms |
| `model` | Exact preview model |
| `estimated_cost_microusd`, `max_estimated_capsule_microusd` | Estimated worker cost and allowed estimate in millionths of a US dollar |
| `min_savings_ms` | Minimum improvement in pair finish time, defaults to 1 ms |

With manual samples use both `comparable: true` and `cloud_approved: true`
only for matched, approved inputs. Include 3 to 1024 positive durations per route. For a
time saving alone, omit `deadline_ms`. The daemon enforces its own grace
before evaluating data. The offline `steady_wait_ms` never overrides it.

From the installed preview directory, with the private absolute
`FABRIC_HOME` of this authority and the paths to your inputs, run

```sh
python3 -B fleet_forecast.py /private/path/case.json --publish-for /private/path/plan.json --goal 2
```

For measured samples, use the history scenario instead and add
`--history "$HISTORY"` to this command. Use a single publisher and refresh
the queue observation before its validity window closes.

Keep the three adjacent
Python files together in the trusted installation. Publishing atomically
replaces the private observation for **one** eligible goal. It does not
submit or approve a job. Refreshing it while approved jobs are waiting can
permit a paid start. The daemon checks the batch, goal, model, price and
expiry again before reserving a start. Stale, missing or mismatched data
leaves ordinary capacity available. Never refresh an old measurement by
changing its timestamp.

The daemon compares p95 durations after accounting for time already spent
waiting, including the private sibling in both finishes. A deadline, if
given, requires cloud alone to meet it. The cloud duration must fit the
lease. The higher of route and forecast estimates must fit the cap.
This gate relies on operator estimates, not a provider billing guarantee.
Use [verified run comparisons](fleet-usage.md) to measure the outcome.
