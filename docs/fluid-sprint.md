# Fluid sprint

One ordered list covers the Fabric and Capsule changes. Each row has a stable ID. Dependencies express the order for integration and validation. Independent code and fixture work can run in parallel. F means Fabric and C means Capsule. A row describes an acceptance criterion, not evidence that a provider was contacted.

| ID | Owner | Work | Depends on | Acceptance check |
| --- | --- | --- | --- | --- |
| 33 | C | Renewable credentials | None | Parallel requests share one refresh. Failure never falls back to a personal token. |
| 16 | F | Image fingerprint | None | Change a tool or its hash and get a different identity or a refusal. |
| 22 | F | Live runner metrics | None | Observe CPU, memory and I/O without treating missing data as idle. |
| 24 | F | Cost attribution | None | Sum every attempt, including retries. Keep unknown amounts unknown. |
| 8 | F | Portable workspaces | None | Save and restore an immutable revision after a process restart. |
| 27 | F | Rust profiling | None | Separate allocations, CPU filtering and full placement time. |
| 34 | C | Vercel OIDC exchange | 33 | Exchange an external assertion with the selected team and policy. Refuse invalid responses. |
| 35 | C | Renewal | 34 | Renew during a lease, including later lifecycle requests. |
| 36 | FC | Separate model access | 35 | Never use an exchanged infrastructure token for inference. |
| 37 | F | Attempt identity | 36 | Bind authority, job, attempt, generation, destination and approved scopes. |
| 39 | F | OIDC issuer | 37 | Verify a signed token against discovery keys. Reject wrong audience and expiry. |
| 40 | F | Audit and revoke | 39 | Revoke an active grant, restart and reject it. Detect modified audit entries. |
| 38 | C | Cloud federation | 33,35 | Exercise AWS, GCP and Azure exchanges against controlled transports. |
| 9 | F | Workspace forks | 8 | Independent changes preserve the common parent. |
| 14 | F | Versioned acceptance | 9 | Reject an obsolete base and never silently replace a newer head. |
| 10 | C | Local and Vercel drives | 8,9,35 | Read a fixed snapshot and write an independent fork. Enforce region and ownership. |
| 11 | F | Incremental sync | 8 | On repeat transfer send only missing content. Detect corrupt input. |
| 31 | F | Compression and transfer | 11 | Compare cold and warm transfers, changed bytes, CPU and correctness. |
| 12 | F | Portable context | 8,14 | Hand off reviewed context pinned to the acknowledged input without exporting credentials. |
| 13 | F | Dependency reuse | 16 | Avoid a second installation on identical trusted inputs. Invalidate changed locks. |
| 15 | F | Worker image builder | 16,13 | Prepare repeatable build inputs containing verified tools without operator secrets. |
| 4 | F | Local admission | 22 | Reject new work when capacity falls, even with a stale router view. |
| 3 | F | Adaptive concurrency | 4 | Use measured pressure and stay within the hard limits. |
| 1 | F | Resident capacity index | 4 | Avoid repeated irrelevant probes. Retain live authorization and pin checks. |
| 2 | F | Concurrent dispatch | 4 | Release jobs on healthy peers while another is blocked, preserving ordering and cancellation. |
| 21 | F | Agent activity | 2 | Surface first useful activity without including prompts, output or credentials. |
| 5 | F | Model quota | 24 | Do not buy capacity through the same throttled model route during a known cooldown. |
| 6 | F | Learned durations | 5,24 | Estimate from comparable completed runs only. Refuse insufficient evidence. |
| 7 | F | Critical path | 1,2 | Prefer ready work that unlocks a longer dependency chain. Retain pins and approvals. |
| 20 | F | Cost decisions | 6,24 | Skip an unaffordable route or one with too little predicted benefit. |
| 23 | F | Decision explanations | 7,20 | Report why an eligible route or ready task was selected or deferred. |
| 18 | C | Safe reuse | 35,16 | Prevent reuse across execution or tenant boundaries. |
| 17 | C | Predictive prewarm | 18,6 | Use observed demand and a hard cap. Do not provision speculatively by default. |
| 19 | C | Scale down | 17 | Drain idle capacity without evicting a live checkout. |
| 25 | F | Savings report | 24,20 | Compare like-for-like verified batches. Withhold unsupported savings. |
| 28 | F | Bitsets and SIMD | 27 | Compare every eligibility mask with the scalar baseline. |
| 29 | F | Zig comparison | 28 | Use identical inputs and verify outputs before reporting timings. |
| 30 | F | Metal comparison | 28 | Measure encoding and synchronization separately from GPU execution. |
| 32 | F | Scale study | 28,29,30 | Measure 100, 1000 and 10000 jobs and distinguish simulated scoring from running agents. |
| 26 | F | Regression CI | 25,32 | Run offline regression checks and retain interpretable measurements. |

## Measurement boundary

A local allocation benchmark does not include network discovery, approval, launch, model time or verification. A scripted job is not a model call. A provider contract test uses controlled responses unless a report explicitly records a live run. Do not infer a bill from a time saving or claim savings across unequal model routes.

The comparison unit is the approved batch through the passing combined check. Keep the starting tree, model, reasoning effort, harness version, access path, goals and verification fixed. Record cold preparation, usable capacity, queue time, the first meaningful activity, verified completion and cleanup separately.

### What changed in the scheduler

Local macOS arm64 tests compared `d6af48eb` and `e137e3f5` using unoptimized Rust test builds.
The placement test paired a silent loopback TCP listener with an eligible local runner.
Each of three independent authorities placed ten distinct jobs in sequence, then waited
5.2 seconds and placed one more job. The timer covers only `Node::place_job`.

| Placement measurement | Before | After |
| --- | ---: | ---: |
| First decision, median of 3 | 5,002 ms | 5,002 ms |
| Next nine decisions per authority, median of 27 | 5,002 ms | 21.6 ms |
| Sum of ten decision times, median of 3 | 50.02 s | 5.20 s |
| Decision after the hint expired, median of 3 | 5,003 ms | 5,002 ms |

The first timeout still costs five seconds. During the hint window, Fabric skipped
all 27 repeat connections. A separate control with a simulated peer answering after
300 ms still took about 322 ms per placement. A slow response is different from silence.

For dispatch, the real journal held ten grants. Each simulated worker acknowledged
a launch after a requested 10 ms delay. Each row uses 30 paired runs after two warmups,
alternating which revision ran first. Times cover `launch_grants` through the last reply.

| Jobs per peer | Before p50 / p95 | After p50 / p95 |
| --- | ---: | ---: |
| 10 | 123.6 / 126.4 ms | 123.6 / 127.2 ms |
| 5 + 5 | 123.8 / 129.0 ms | 62.8 / 65.7 ms |
| 4 + 3 + 3 | 123.3 / 126.3 ms | 50.3 / 52.9 ms |

Fabric overlaps sends to distinct peers and preserves order on each peer.
Neither test includes a cloud sandbox, model response or completed agent task.

## Verify both builds without a cloud account

From the Fabric checkout, set `CAPSULE_DIR` to the trusted Capsule checkout at
[the pinned revision](https://github.com/EfeDurmaz16/capsule/tree/6c95e51a8f434219d1447bd18f819998999398d8).
Build its bridge with Node 24 and pnpm 10.32.1. The following check starts
no agents, creates no account and removes its temporary workspace.

```sh
(cd "$CAPSULE_DIR" && pnpm install --frozen-lockfile && pnpm --filter '@capsule-sdk/bridge-worker...' build)
cargo build --locked -p fabric --bin fabric
node scripts/fleet-workspace-smoke.mjs target/debug/fabric "$CAPSULE_DIR/packages/bridge-worker/dist/index.js"
```

The check saves a source drive in Fabric, forks two local Capsule drives,
writes different edits and removes all three drives. It reads both versions
back, accepts one and verifies that a stale second acceptance cannot change it.
This exercises local storage and the version guard. No remote filesystem or
live model is involved.

## What runs where

Start with the [two local forks](workspaces.md#try-two-alternatives). Save two different edits. Accept one, then attempt to accept the other against its original base. The second command must refuse the stale update. No model, daemon, cloud account or Git repository is required for this exercise.

| IDs | Entry point and evidence | Boundary |
| --- | --- | --- |
| 1, 2, 3, 4, 22 | [Runner admission and placement](managed-jobs.md#adapt-admission-on-the-worker). Test with `cargo test -p fabricd --lib dispatch::` and the filters `placement::` and `runner::` in separate runs. | The index survives requests in one daemon, expires in five seconds and cannot authorize a launch. Pressure based admission is opt in. Parallel sends are bounded to eight distinct peers. |
| 5, 6, 20, 24, 25 | [Derive forecasts](fleet-forecast.md) from [verified run directories](fleet-usage.md). Reproduce with `python3 -m unittest discover -s scripts -p 'test_fleet_*.py'`. | The operator supplies history, billing records and quota observations. Only explicitly published forecasts govern paid overflow. No savings are claimed for unverified runs. |
| 7, 23 | [Rank ready goals](fleet-schedule.md) with Python 3.11 or later. Inspect dependency explanations and review the selected manifests before submitting. | Offline planner. Capacity and dependency edges come from the operator. Do not submit both the source and the generated manifests. |
| 8, 9, 14 | [Workspace CLI](workspaces.md) and `cargo test -p fabric --test workspace`. | Separate local storage. Managed jobs require an explicit import. |
| 10, 17, 18, 19 | [Capsule controller and drives](https://github.com/EfeDurmaz16/capsule/pull/396). | SDK features. The daemon does not automatically attach drives or buy speculative capacity. |
| 11, 31 | [Transfer measurements](delta-transfer.md) and `cargo test -p fabric-sync`. | The smaller chunk profile is for new standalone sync stores. Revalidating cached bytes consumes CPU. |
| 12, 13, 15, 16 | [Context handoff](fleet-context.md), [dependency preparation](fleet-cache.md) and [image builder](fleet-images.md). | Separate, operator controlled steps. No transcript, active process or login migration. No registry push. |
| 21 | [Follow the first agent event](fleet-console.md). | The local CLI shows the first managed Codex milestone. Set `FABRIC_ACTIVITY_STREAM=1` on a runner and pipe its private log to `fleet_events.py --follow` to receive up to 128 ordered metadata events for an exact grant. No raw content is forwarded. |
| 26, 27, 28, 29, 30, 32 | [Reproduce the CPU, Zig and Metal experiments](fluid-lab.md). CI checks CPU results and latency at three sizes. | The lab scores synthetic candidates. No thousands of agents or external services are started. Zig and Metal are optional local experiments. |
| 33, 34, 35, 36, 38 | [Check the Vercel route](fleet-readiness.md) with the pinned [Capsule worker](https://github.com/EfeDurmaz16/capsule/pull/396). | A separate model key is mandatory for exchanged access. Other cloud exchanges are SDK adapters. Live IAM policy and billing require separate verification. |
| 37, 39, 40 | [Issue and revoke an attempt grant](fleet-identity.md). Run `node --test scripts/fleet_identity.test.mjs` with FABRIC_IDENTITY_BIN pointing to the built CLI. | Local signer, discovery files and verifier. The operator controls hosting, key protection and delivery. This does not revoke credentials already exchanged with a cloud. |
