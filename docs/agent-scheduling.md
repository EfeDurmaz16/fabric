# Admit work while agents wait

On a dedicated worker, you can limit how many attempts are busy at launch
time while leaving room for other work during explicit agent waits. This
experimental policy is local to one daemon. It applies across authorities
and leaves node selection, grants and reservations unchanged.

## Enable on a worker

Configure the worker's own node ID in `runner_slots` and `runner_resources`,
including a default workload profile, as described in
[worker admission](managed-jobs.md#adapt-admission-on-the-worker). Set the
following variables in the worker daemon's environment and restart it.

```sh
export FABRIC_RUNNER_ADAPTIVE=1
export FABRIC_RUNNER_ACTIVE_SLOTS=2
```

Set `FABRIC_RUNNER_ACTIVE_SLOTS` below the local slot count, in the
range 1 to 65535. An absent setting preserves ordinary adaptive admission.
The worker warns and ignores invalid values. A value at or above the slot
count has no effect. To disable only the activity rule, unset
`FABRIC_RUNNER_ACTIVE_SLOTS` and restart the worker.

## How the next launch is decided

Every live attempt still occupies one hard slot and its full CPU, memory,
GPU and disk reservations. After those checks, the worker computes
`min(host limit, active slots + waiting attempts)`. It accepts a launch
only if the current attempt count is below that number.

For example, with four hard slots, two active slots, two existing attempts
and sufficient reservations for a third, the outcomes are as follows.

| Current observations | Host limit | Effective limit | Third launch |
| --- | ---: | ---: | --- |
| Tool running, other activity unknown | 4 | 2 | Deferred |
| Tool running, other agent waiting for permission | 4 | 3 | Accepted |
| Tool running, other agent waiting with background work | 4 | 2 | Deferred |
| Both agents waiting, high CPU | 1 | 1 | Deferred |

A wait counts only for the exact live job, attempt and grant generation.
An observation expires after seven seconds unless the worker still holds
a live permission request. A counted wait must have no reported
background work or children, and must explicitly identify a wait for the
model, permission, input, authentication or a dependency. A harness that
never reports such a wait always consumes an active slot. Idle, generic
action requests, expired observations and silence also consume an active
slot. The worker never infers a model wait from elapsed time or network
traffic.

An ACP agent awaiting a permission decision is an example of an explicit
wait. Codex tool completion only records that the tool finished. It gives
the worker no evidence that the agent is now waiting for a model.

Agents can resume together and exceed the active budget while running.
The worker leaves running attempts alone and rechecks the budget on the
next launch. A deferral returns `AtCapacity` before writing a launch
record. The dispatcher follows the existing
[same-grant retry rules](managed-jobs.md#protect-a-worker-shared-by-several-authorities).
The `runner adaptive admission` log includes `host_limit`, `host_reason`
and `effective`. A reason of `active_slots` means the activity rule lowered
the host limit. This decision uses reported activity and cannot enforce
process isolation or guarantee a throughput gain.

## Report a wait from a trusted Codex wrapper

Set `FABRIC_ACTIVITY_HINTS=1` on the runner only when its Codex executable
is a trusted wrapper. The wrapper must preserve the normal Codex JSON
stream and session behavior. It can emit these extra single line records on
stdout, each no longer than 256 bytes.

```jsonl
{"type":"fabric.activity","state":"waiting_for_model","quiescent":false,"background":0}
{"type":"fabric.activity","state":"running","quiescent":false,"background":0}
{"type":"fabric.activity","state":"idle","quiescent":true,"background":0}
```

Only report model wait after observing a real request in flight. Report
running when output starts. Report idle only after independently verifying
that the session can be checkpointed with no active tools, pending calls,
children or background work. Refresh a sustained state every four seconds.
The receiver drops hints after seven seconds. The structured Codex collector
has a bounded observation window. Do not use this feature to automate an
untrusted wrapper. See [the explicit yield policy](fleet-activity.md)
before enabling any interruption. Standard Codex needs no wrapper for
ordinary tool and message reporting.
