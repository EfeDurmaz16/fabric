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
runs, unknown slot or private finish, or no deadline defer to bounded wait.
With enough evidence, burst only when that alone meets the deadline.
An absent or false `cloud_approved` always keeps the job local. To model a
[budget](fleet-budget.md), supply `max_estimated_capsule_microusd` for the
remaining allowance. A missing or excessive `estimated_cost_microusd`
then blocks cloud. Keep costs unknown without evidence.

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

Use both `comparable: true` and `cloud_approved: true` only for matched,
approved inputs. Include 3 to 1024 positive durations per route. For a
time saving alone, omit `deadline_ms`. The daemon enforces its own grace
before evaluating data. The offline `steady_wait_ms` never overrides it.

From the installed preview directory, with the private absolute
`FABRIC_HOME` of this authority and the paths to your inputs, run

```sh
python3 -B fleet_forecast.py /private/path/case.json --publish-for /private/path/plan.json --goal 2
```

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
