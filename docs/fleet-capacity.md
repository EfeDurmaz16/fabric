# How many warm slots should I try?

Use a completed batch from one authority and one interchangeable worker pool.
Choose jobs that were immediately eligible for placement. Exclude intentionally
parked work and jobs waiting for approval or a particular machine. The timing
records cannot distinguish these delays from a shortage of workers.

Collect one [timing document](observability.md) per job, without filtering by
attempt. For example, given the JSON response from a successful fleet submission
in `batch.json`, run these commands from the Fabric checkout with Python 3.9+
and jq. Use a new directory for each batch.

```sh
set -eu
mkdir timings
jq -r '.jobs[]' batch.json > timings/jobs.txt
i=0
while IFS= read -r job; do
  i=$((i + 1))
  fabric inspect "$job" --timings --json > "timings/$i.json"
done < timings/jobs.txt
python3 scripts/fleet_capacity.py --startup-ms 3000 --wait-ms 500 --max-warm 4 timings/*.json
```

Replace 3000 with your measured p95 from requesting a new slot to being able to
grant it. The time from grant to running includes other work and cannot supply
that number. Here the first grant should arrive within 500 ms of job creation,
and the operator allows at most four **additional** warm slots. The script
works offline. It never changes configuration, creates workers or contacts a
provider.

## Interpret the suggestion

At each distinct arrival time, count jobs arriving in the next 2500 ms
(3000 minus 500), including the start and excluding the end, that actually
waited more than 500 ms for their first grant. A new slot requested at the
start could meet the deadline for a job arriving exactly 2500 ms later.
Retries do not count as new jobs. Missing first grants, duplicate jobs and
backwards timestamps invalidate the report.

`suggested_extra_warm_slots` caps the nearest rank p95 of those counts at
`--max-warm`. The peak is reported separately. A startup time within the
target produces a zero suggestion. A single burst is a single observation,
not evidence of future traffic. The estimate assumes similar future arrivals,
one ready slot per late job and no slot reuse inside the window. Overlapping
windows are correlated. Use the result to choose a trial size, then compare
queue time, idle time and [actual charges](observability.md#reconcile-attempt-usage)
with the original batch. This does not predict savings or guarantee a deadline.
