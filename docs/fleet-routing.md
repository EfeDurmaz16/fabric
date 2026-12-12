# Keep scarce runners available

Suppose only one worker can reach a private service. Mark it scarce and
require its provisioned secret on jobs that need it. At equal expected delay
a flexible job then prefers the general runner, even when the private runner
is cheaper. A job requiring the secret can still use the private runner.
Scarcity expresses preference. Use access requirements for isolation.

## Enable routing

Get runner IDs with `fabric node ls` or `fabric node id` for the authority.
Replace both placeholders in the authority's owner controlled
`$FABRIC_HOME/authority.toml` (default `~/.fabric/authority.toml`) and
restart `fabric serve`. Merge existing tables instead of duplicating them.

```toml
[runner_slots]
"GENERAL_ID" = 4
"PRIVATE_ID" = 4

[routing]
strict_price = true

[routing.runners."GENERAL_ID"]
wait_ms = 20
startup_ms = 30
estimated_cost_microusd = 90

[routing.runners."PRIVATE_ID"]
wait_ms = 40
startup_ms = 10
estimated_cost_microusd = 10
scarce = true
```

Prices are operator estimates per comparable job in millionths of a US
dollar. Zero means free. An omitted price is unknown. Strict mode excludes
unknown prices, including missing profiles and pins, and blocks unpriced
on demand pool starts. In permissive mode (the default), known prices win
ties over unknown prices. Missing delays default to zero and scarcity to
false. Profile every worker for comparable estimates. No provider rates are
fetched. A routing preference cannot enforce a spending limit.

## Inspect a decision

Run `fabric managed placement-plan JOB_ID --json` on the authority. This
previews initial placement without starting a worker. Compare
`placement_plan.recommended` with the recorded placement's `chosen`.
In each eligible candidate's rank, `routing` shows the two delays, scarcity,
estimated cost (decimal string or null) and sampled occupied slots and limit
when configured. Look for `unknown_price` in exclusions.

After eligibility checks, a healthy current placement keeps priority.
For a new placement the first difference wins in this order.

1. Prefer workers below their configured slot limit over full workers.
2. Minimize wait plus startup plus any [locality](managed-jobs.md#trade-snapshot-transfer-time-against-runner-load)
   estimate for transfer and load.
3. Preserve scarce workers, then minimize estimated cost.
4. Prefer active workers with headroom, then lower occupied slot fraction.
5. Prefer warm bundles, warm workspaces, lower load and finally stable node ID.

The snapshot does not reserve capacity. A full fleet can have a top ranked
worker while dispatch still waits for an atomic grant. Occupancy and load
can change after preview. Cold overflow candidates use the declared delay,
scarcity and price, retaining configured order on ties. Remove the routing
table and its profiles to restore the default placement order.
