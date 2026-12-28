# Follow an agent across workers

Start with a [two job batch](start/first-fleet.md). On the submitting node
run `fabric ps "$BATCH" --json`. During execution, look at
`outcomes[].activity`. The dashboard reads this same projection every
three seconds while its tab is visible. Use [Rex](agent-rex.md) to reconnect
a terminal watcher without starting another job.

| Observation | Source | Limit |
| --- | --- | --- |
| Agent and tool activity | Codex structured events or [ACP](agent-acp.md) updates | A completed Codex message marks an observation, not a token stream. The native collector samples the first 128 relevant events. |
| Plan counts and child tree | ACP plan and subagent events | Up to 32 children. Digests replace session IDs. No plan text, prompts or tool arguments. |
| Pending permission | [Private owner decision](agent-permission.md) | Default deny. The dashboard removes the request nonce. |
| Explicit wait or idle | [Worker admission](agent-scheduling.md) and trusted wrapper signals | No inference from silence. Hard reservations stay in force. |
| Time and cost estimates | [Owner inspection sampler](fleet-activity.md) | Sampled intervals and externally metered time are separate. |

## Delivery

The runner sends its latest observation with the heartbeat for one running
grant. The authority verifies the reporting node, job, attempt and generation
and only then considers the event and any pending decision. A sequence gap
means some changes were not seen. This is a replaceable snapshot, not an
event log. The ordinary v5 heartbeat remains available for older peers.
An owner inspection drops old hints after seven seconds. A live pending
permission may renew until the runner dismisses it. Repeated ordinary
heartbeats cannot keep a past model wait alive.

A status hint cannot complete a job, authorize a tool, transfer ownership
or accept an output. For a managed ACP turn, a successful process exit
also requires a successful protocol outcome. Review [the actual
changes](fleet-diff.md) before accepting them.

## Test boundaries

The two daemon tests use a scripted ACP peer and real control sockets.
The long idle test uses a scripted Codex wrapper with real checkpoint,
queue admission, process hold and session restore. Run it explicitly with
Python 3 available. A native Codex process does not declare a safe idle
point on its own.

```sh
cargo test -p fabric --test e2e awareness::
cargo test -p fabric --test e2e managed_acp_turn
cargo test -p fabric --test e2e e2e_quiet_wrapper -- --ignored
python3 -B scripts/test_fleet_activity.py
```
