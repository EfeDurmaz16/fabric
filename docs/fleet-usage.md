# Compare two verified fleet runs

Compare time from approved submission to a passing [combined check](fleet-console.md#check-the-edits-together).
The tool runs offline and consumes CLI output. It never requests capacity,
approves work, runs a check or applies a patch.

```sh
python3 scripts/fleet_usage.py --compare "$BASELINE" "$CANDIDATE"
```

## Capture a pair

Use two new private directories outside the project. Keep these files local.
They include goals, file names, IDs and patches. Use a clean authority for each
run. Reapproving the same plan on one authority reconnects to the same jobs.

Hold the Git commit, included files, ordered goals, file scopes, explicit
model, harness version, reasoning effort, model access path, installed tools
and owner check constant. Change one variable, such
as the number of runner slots. Use only a trusted project and trusted edits.
The owner check runs as your local user. Run a small local trial before
approving a paid experiment.

Save stdout with `--json` for these commands. The filenames are relative to
each run directory. Capture the wall timer on a single client.

| File | Capture |
| --- | --- |
| `plan.json` | Final preview from `fabric run` with an explicit model, including any routing change |
| `submitted.json` | `fabric run --approve "$DIGEST"` without follow |
| `verified.json` | After `fabric ps "$BATCH" --watch`, inspect the diff and preview the selection. Use `fabric accept "$BATCH" --job "$A" --job "$B" --verify "$PREVIEW_DIGEST"` with **all** submitted jobs in order. Save the successful verification before applying anything. |
| `elapsed.json` | Client measurement below |
| `timing-1.json`, `timing-2.json`, ... | `fabric inspect "$JOB" --timings` in submitted order, with no attempt filter |
| `usage.json` | Optional matching billing and allocation export |

In a Python driver, start the timer immediately before invoking approval.
Stop immediately after successful verification. Keep the same review
procedure for both runs. The timer includes review pauses and polling.
It excludes planning, application and any later cleanup.

```python
import json
import time

start = time.monotonic_ns()
# Submit, wait, review and verify as above. Parse submitted.json as submitted.
elapsed_ms = (time.monotonic_ns() - start) // 1_000_000
(run_dir / "elapsed.json").write_text(json.dumps({
    "batch": submitted["batch"], "jobs": submitted["jobs"], "elapsed_ms": elapsed_ms,
}), encoding="utf8")
```

## Attach actual usage

Start with the [normalized usage export](observability.md) for every
attempt, including retries. Add `batch` from the submission. If the provider
has a complete inventory of paid allocations, include `workers`. Each paid
VM start has one unique allocation ID and the ID of the job that triggered
it. Count each allocation once even if several attempts shared it. Include
replacements and failed starts that incurred charges. Include the exact
`served_model` reported by the runner or inference provider for each attempt.
Leave it out when unknown. Copying the plan into the export would defeat
the comparison. Here is a single attempt with illustrative charges.

```json
{
  "schema": 1,
  "batch": "batch-id",
  "provider_bill_microusd": 90,
  "rows": [
    {
      "job": "job-id", "attempt": "attempt-id", "generation": 1,
      "served_model": "provider/model", "provider_microusd": 90,
      "model_microusd": 15, "cleanup": "confirmed"
    }
  ],
  "workers": [
    {"job": "job-id", "allocation": "provider-session-id", "vm_ms": 7500, "cleanup": "confirmed"}
  ]
}
```

Use provider measured lifetime in milliseconds, including setup and idle
time. Use `confirmed` for verified termination, `pending` or `failed` for
outstanding cleanup. Omit unknown durations. Only supply `workers: []` for
confirmed zero paid starts. Omit the field if allocations are unknown.
A reservation or a grant alone cannot establish a paid start. Keep shared
pool costs unassigned unless reliable attribution exists.

## Inspect the cost of one run

From the checkout, pass every unfiltered timing file in the run.

```sh
python3 scripts/fleet_usage.py "$BASELINE"/timing-*.json --usage "$BASELINE/usage.json" --check-bill
```

`attempts` joins each grant to its usage row by job, attempt and generation.
`job_totals` groups the counters by job and shows how many attempts have
both charges in `priced_attempts`. `totals` covers the fleet. Each
`total_microusd` adds provider and model charges in millionths of a US
dollar. `retry_microusd` is the portion already included for every generation
after the first, including continuations. A single grant has zero retry cost.
An ungranted job or a missing meter leaves affected totals null. A gap in
generations is an error. A filter hiding the last attempt can go undetected.

The bill check compares provider charges only. A mismatch remains visible
as a signed difference. The report never distributes a residual across jobs.

## Interpret the result

- `approval_to_verified_ms` comes from the client. `authority_span_ms` runs
  from earliest job creation to last attempt end, without adding overlapping
  execution times. `retries` counts grants after the first for each job.
- `vm_ms` sums VM lifetimes. Divide by 1000 for VM seconds. A missing
  lifetime or unconfirmed cleanup makes the final total unknown.
- `total_microusd` is the provider and model sum from complete rows.
  A supplied, mismatched provider bill invalidates this sum. Local hardware
  and developer time are excluded. Missing data and its deltas stay null.
- Negative `candidate_minus_baseline` values mean a decrease. `same_patch`
  compares the patch digests. Inspect different edits even if both passed.
  The tool checks the supplied records for consistency. It cannot attest
  the timer, the model actually served or completeness of provider data.

### Read the savings report

`savings` subtracts the candidate from the baseline. Positive values mean
less time, fewer starts or less spending. Negative values show regressions.
For example, reducing provider charges from 90 to 60 while model charges
rise from 15 to 25 saves 20 microdollars in total.

An explicit model mismatch in either plan, routing override or served
model record rejects the comparison, including a switch on a retry. The
report sets `savings.eligible` to false and all savings amounts to null
when the patches differ or either run lacks any of the following evidence.
`savings.reasons` identifies the gaps. Raw observations remain available.

- A matching served model and both charges for every attempt.
- A provider bill that matches all assigned provider charges.
- A complete allocation inventory with lifetimes and confirmed cleanup.
  Pending or failed attempt cleanup also blocks the report.

Alternate order across repeated trials and report failures separately.
A pair of passing runs alone cannot establish production savings.
