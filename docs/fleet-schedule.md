# Which goal should get the next free slot?

Use an unsubmitted [version 1 fleet manifest](fleet-budget.md) and a trusted
operator's snapshot of dependencies and capacity. Python 3.11+ and the
matching Fabric CLI are required. The scheduler invokes only the local
`fabric run FILE --plan --json` preview. No daemon or provider is needed.

**Choose scheduled submission before starting the fleet.** Scheduled jobs
have a separate replay namespace. Submitting the parent too can duplicate
work and charges. Direct previews with `--approve`, scoped files or a shared
start allowance cannot be split by this tool.

## Prepare a wave

From the checkout, put the manifest and reports in a trusted private
directory outside the project. Replace the example path.

```sh
export FABRIC_BIN="$PWD/target/debug/fabric"
work=/private/path/to/fleet
umask 077
python3 scripts/fleet_schedule.py "$work/fleet.toml" > "$work/state.json"
```

The template binds the exact manifest bytes. Keep its hash, slot keys and
goal order. All goals start held and all slots start at zero. In a three
goal example with automatic placement, set `free_slots.automatic` to 1
and replace the `goals` array with the following.

```json
[
  {"after": [], "estimate_ms": 8000, "state": "approved"},
  {"after": [], "estimate_ms": 3000, "state": "approved"},
  {"after": [1], "estimate_ms": 9000, "state": "approved"}
]
```

Use zero-based manifest positions. Only mark work `approved` after checking
its goal, data, route, replay safety and estimated costs. A goal waits for
all its predecessors to be `done`. Use `running` for admitted or in-flight
work, `failed` for a failed attempt needing review and `held` to withhold
permission. Provide a positive integer duration for each goal in milliseconds,
using remaining time for in-flight work. Dependencies gate start order only.
All jobs read the original snapshot. No patch or checkpoint flows along edges.

```sh
python3 scripts/fleet_schedule.py "$work/fleet.toml" "$work/state.json"
```

Goal 1 gets the slot. Its estimated path through goal 2 is 12 seconds,
longer than goal 0's 8 seconds. Follow `next_goal` to inspect the path.
The score adds the longest permitted successor path once, excluding failed
or held branches and their dependents. Equal scores favor lower positions.
This greedy ranking ignores future queueing and cannot predict makespan.

Check `reason`, `waiting_for`, `rank` and `slots_before`. Each pinned node or
fixed Capsule primary has its own slot count. Automatic and overflow jobs
share the automatic allowance. Supply disjoint free capacity, after accounting
for occupied slots. A full pool cannot block a separate pool. These inputs
do not reserve capacity or override authority checks.

## Export and review

Copy `review_sha256` from the reviewed result to `REVIEW`. Export recomputes
the schedule, checks the digest and verifies each selected route against
Fabric before writing to a fresh directory.

```sh
python3 scripts/fleet_schedule.py "$work/fleet.toml" "$work/state.json" \
  --review "$REVIEW" --emit "$work/wave-1"
"$FABRIC_BIN" run "$work/wave-1/goal-1.toml" --plan --json
```

Only use a successful export. Each file contains private text. Check the
file against the reported SHA-256 and review its contents before running
`"$FABRIC_BIN" run "$work/wave-1/goal-1.toml" --json` to **submit**.
This can incur charges. Follow `dispatch_order`, recording each returned
job ID against the original index. Every exported file uses index 0
internally and retains its original pin or automatic route, replay consent
and cost settings. The full parent must pass aggregate budget checks even
if only one goal is ready. Estimates never enforce actual billing or starts.

The review digest detects changes between preview and export. The operator
owns authorization and state accuracy. Keep one operator per fleet, refresh
the snapshot after each wave and verify success before marking work done.
Retry uncertain submissions with the same child file. Child keys derive
from the parent operation key and original index, independent of wave and
rank. Keep the parent unchanged for the entire run.
