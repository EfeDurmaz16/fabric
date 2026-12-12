# Preview a fleet and limit Capsule routes

Use `fabric run fleet.toml --plan` before submitting a batch. The preview reads
the file locally. It does not contact the authority or reserve workers. Add
`--json` to see the limits, estimates and intended placement for each goal.
Neither output lists goal text or the operation key.

For example, allow the second job to use Capsule if steady workers cannot take
it. Replace the snapshot placeholder with the ID from `fabric managed import
./project`. The prices below are illustrative.

```toml
version = 1
operation_key = "parser-checks-v1"
base = "<snapshot ID>"
harness = "codex"
goals = ["Check parser errors", "Run the serializer tests"]
max_capsule_goals = 1
max_estimated_capsule_microusd = 50000

[[capsule]]
goal_index = 1
overflow = true
replay_safe = true
estimated_cost_microusd = 35000
```

The preview shows `automatic` for goal 0 and `overflow` for goal 1. With
`overflow = true`, omit `runners` and `primary`. To request a specific Capsule
route instead, **replace** `overflow = true` with `primary = "<node ID>"`.
Both forms require a configured authority, Codex and work that can safely
replay since the last acknowledged checkpoint.
See [Capsule routing](managed-jobs.md#opt-a-fleet-goal-into-a-capsule-route).

Both preview and submission check the entire plan before submitting any job.

* `max_capsule_goals` counts explicit routes, even when a steady worker might
  take the job. Zero disallows all explicit routes. It counts neither retries
  nor machines.
* `max_estimated_capsule_microusd` limits the sum of your estimates for those
  routes. One USD is 1,000,000 microUSD. Include the expected cost of recovery
  in each estimate. An estimate is required for every route under this limit.
  Without the limit, a missing estimate makes the total unknown.
* Both limits are optional. Try lowering the cap to 30000. The CLI refuses the
  whole batch, including goal 0. It never silently changes routing.

These checks only compare numbers in one file. They do not meter actual
charges, constrain other clients, or cap model usage. Use provider controls
for spending limits. Afterward, [reconcile actual usage](observability.md)
with an export from your provider.

Run `fabric run fleet.toml --follow` to submit and watch. Admission still
depends on the authority, snapshot and worker configuration. If submission
stops partway, retry the same file with the same operation key. Editing
estimates alone does not create new jobs or cancel existing ones.
