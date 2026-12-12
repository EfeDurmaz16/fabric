# Let short queues clear before opening paid workers

Use this policy when your regular runners can finish a small burst quickly,
but a sustained queue justifies starting Capsule workers. Start with the
[owner's Capsule pool setup](../examples/trusted-worker-enrollment/capsule-vercel.md).
Use separate identities for each primary and replacement. Running an
actuator can incur charges.

Add this table to the authority's `capsule-pool.toml`, substituting
the three primary node IDs already present in `[routes]`. Restart the
authority after changing the file.

```toml
[overflow]
primaries = ["<primary-a>", "<primary-b>", "<primary-c>"]
disk_bytes = 4294967296
max_active_routes = 2
steady_wait_ms = 3000
burst_at = 3
```

Submit an eligible Codex snapshot through the owner socket with
`overflow = true` in its [fleet entry](fleet-budget.md) instead of a pinned
primary. Set `replay_safe = true` only for work that can safely repeat.
The existing managed create key `capsule-overflow-v1:<id>` also works.
The daemon requires acknowledged recovery, no platform constraint, no
secret references or export exceptions, and sufficient declared disk.
Remote facade keys cannot request a lease.

* **One job waits.** If the writer cannot grant a regular runner, Fabric
  gives the queue three seconds. A regular slot freed during the wait can
  take the job. The timer wakes dispatch even if the journal stays quiet.
* **Three jobs wait together.** When three eligible creates in their grace
  period miss a regular grant in one pass, Fabric ends their wait and
  retries placement in journal order. A queued job never authorizes a
  worker for a different job. No anonymous workers are started.
* **Two routes are occupied.** Another overflow create stays queued even
  if the third route is free. An unconfirmed start, a leased primary or
  replacement, and a pending drain each keep their route occupied. The
  authority rechecks the cap under the lease lock before starting work.
  It reloads intents on restart. Only an unpaid wait can start over.
* **Work finishes.** The existing actuator drains when claims have cleared.
  The slot becomes reusable after confirmed release and durable closure.
  An unanswered stop request does not free it.

`steady_wait_ms` defaults to zero and accepts up to 60000. Omit `burst_at`
to keep the full grace period, or use at least two with a positive wait.
`max_active_routes` defaults to the size of the primary list and must be
between one and that size. It controls **new unpinned overflow admissions**.
Pinned requests and recovery can still start workers, and an externally
prewarmed spare has its own lifecycle. Use dedicated routes and provider
quotas for hard spend limits. This policy does not predict future demand.

Run the journal and local actuator tests without a cloud account:

```sh
cargo test --locked -p fabricd --lib dispatch::overflow_tests
```
