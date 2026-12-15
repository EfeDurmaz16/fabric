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
