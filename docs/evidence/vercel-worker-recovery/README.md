# Vercel worker recovery with a prewarmed spare

One `fabric run` submitted two real Codex jobs. Capsule provisioned their Vercel Sandboxes. With job A still running, the test operator waited for Fabric to acknowledge job B's checkpoint and stopped B's sandbox. Fabric recovered B without another scheduling command.

| Configuration | Disconnect to launch | Disconnect to running | Verified stop to launch |
| --- | ---: | ---: | ---: |
| npm at startup, stop polling | 23.546 s | 24.510 s | 16.953 s |
| Pinned worker image, stop polling | 13.020 s | 14.014 s | 8.132 s |
| Pinned worker image, signed stop event | 12.659 s | 13.507 s | 8.046 s |
| Signed stop event, prewarmed worker | 3.688 s | 4.718 s | 0.704 s |

Disconnect is the old worker's TCP session close as observed by the authority. Launch means the runner accepted the launch request. Running is the corresponding journal observation. Each row is an individual live sample.

- The pinned image contains Fabric's Linux v0.1.0 executable and the complete Codex CLI 0.172.0 Linux bundle. New workers skip npm installation. Replacement setup fell from 12.502 s to 2.957 s in the polling trials.
- A signed stop event wakes the actuator responsible for that sandbox session. The actuator verifies Capsule lease ownership and Vercel absence. In the cold webhook trial the event, replacement start and restored workspace marker were verified. The independent code check timed out in that trial.
- Both jobs completed in the image-only and prewarmed trials. A completed in its original VM. B's original attempt was superseded and its replacement started from exactly the acknowledged checkpoint. The test read the original VM's untracked boot marker on a VM with a different boot ID and independently verified B's code change. Rust authority tests separately verify rejection of a late result or heartbeat from the superseded attempt.
- The spare was paired before either job was submitted. No new VM was created after the fault. An operator provisions and maintains the spare independently. Heartbeat thresholds were kept unchanged.

## Where the remaining time went

In the prewarmed run, the provider reported the session stop about 250 ms after the connection closed. Webhook delivery took 855 ms. Another 1,879 ms elapsed between the webhook receipt and the authority recording the verified stop. That interval includes provider observation, release verification and detection of the actuator's exit. The run did not time them separately. The launch took 704 ms after the verified stop, followed by 1,030 ms until the runner reported running.

The next experiment should record timestamps for the provider check, the release receipt, the actuator exit and the authority seeing it. Wake dispatch on completion of that exact actuator child instead of waiting for the existing retry tick. Keep the periodic retry for reconciliation and preserve the exact lease check and durable fencing. Measure the launch and running endpoints separately again. [Vercel lifecycle events](https://vercel.com/docs/sandbox/lifecycle-webhooks)

[Operator configuration](../../../scripts/capsule_vercel_worker.md) · [Verified provider stops](https://github.com/EfeDurmaz16/fabric/commit/b99423ef4376dcc8e0e026b0968f64dde6578ed0) · [Pinned images and stop hints](https://github.com/EfeDurmaz16/fabric/commit/17730d4b13129c44cd4be1c0df86dea04f9ba739) · [Reserved connected workers](https://github.com/EfeDurmaz16/fabric/commit/8cdca27b4f6cf012c9b74d0e04845058a0e36a3d)

## Actuator exit wakeup

Fabric now waits asynchronously for actuator exit while holding its stdin separately for drain. It still records a verified provider stop and fences the retired grant before placing the replacement.

| Trial | Exit observation to dispatch collection | Verified stop to running | Disconnect to running |
| --- | ---: | ---: | ---: |
| Original two-job fixture | 0.517 ms | 1.695 s | 3.810 s |
| Two-job fixture with explicit shell instructions | 0.515 ms | 1.737 s | 4.195 s |

Both trials verified the exact acknowledged checkpoint on the connected spare. The first timed out waiting for the independent code check. The second verified both files with independent code tests. B's replacement succeeded. A was canceled by the harness after its terminal event missed the deadline. The repeat used the same worker image and a different local Rust toolchain. The subsecond target for verified stop to running remains open. The late-result authority regression asserts that a success report from the old attempt receives `Superseded`.

[Actuator exit change](https://github.com/EfeDurmaz16/fabric/commit/15d581c3f508ee76e5b07e2853222f58a27031ec)

## Replacement runner phase timings

A third live two-job run used the same pinned Codex image and a connected spare. The test uploaded an instrumented x86-64 Fabric release build to each sandbox during worker setup, before either job started. The build disabled LTO and used 16 codegen units. Job A was still running when the operator stopped job B's sandbox. The spare loaded the exact acknowledged checkpoint, and the restored untracked marker matched B's original Linux boot ID on a different boot. Both jobs passed their independent code checks and reached succeeded. The original attempt for B was superseded. All three live sandboxes were released and the temporary webhook was removed.

| Authority interval | Time |
| --- | ---: |
| Disconnect to running | 5,031.181 ms |
| Verified stop to launch accepted | 622.097 ms |
| Launch accepted to journal running | 1,058.503 ms |
| Verified stop to journal running | 1,680.600 ms |

| Replacement runner phase | Time |
| --- | ---: |
| Checkpoint presence check | 1.502 ms |
| Checkpoint fetch | 1,021.405 ms |
| Workspace materialization | 22.175 ms |
| Total workspace preparation | 1,045.159 ms |
| Harness spawn | 0.975 ms |
| Executor adoption and harness release | 4.964 ms |
| Started report round trip | 266.165 ms |

Runner durations come from its monotonic clock and are matched by job, attempt and generation. Workspace preparation includes the presence check, fetch and materialization. The report round trip ends after the authority acknowledges the running observation. It overlaps the authority interval and must not be added to it. Running marks process release and the journal accepting the observation. It excludes the first model response.

Checkpoint fetch accounts for 96% of the observed launch to running interval. It includes CAS network exchange, validation and publication. This sample does not separate those components or establish a latency distribution. The next comparison is an empty spare CAS versus an authorized spare with the same acknowledged checkpoint already verified in its CAS. Keep the current grant and fencing semantics in both arms. A cache hit needs to use the exact checkpoint selected by the authority. Record bytes transferred after the stop and verify that an old attempt still cannot commit a result.

[Runner instrumentation](https://github.com/EfeDurmaz16/fabric/commit/7f439e7a)

## Subsecond recovery campaign

An instrumented SDK relay control measured 3,741 ms from disconnect to journal running and 1,250 ms from the strict stop record to running. The replacement fetched its checkpoint in 766 ms, including 203 ms for the manifest list, 183 ms for the manifest object and 379 ms for the workspace data. Manifest decode and CAS publication took less than 1 ms together. The comparison uses individual live observations.

An experimental worker-initiated WSS link carried the same authenticated Fabric TLS session and was used only for the already-paired spare. The primary workers kept the SDK relay. Nine warm ping samples had medians of 140 ms over WSS and 211 ms over the SDK relay. The live WSS replacement fetched its checkpoint in 439 ms, including 149 ms receiving and verifying 1,749 uncompressed bytes and 3 ms persisting the data objects. The strict 404-backed stop record to running dropped below one second in that sample, at 891 ms. Both native Codex jobs completed with independently checked edits.

A second test prototype combined an exact provider terminal fence, an authorized checkpoint already in the spare's CAS, a reusable exact placement advert and the same reverse WSS link. The new fence requires the authenticated terminal state of the pinned nonpersistent session. The old runner claim remains occupied until Capsule cleanup and an independent provider 404.

| Live boundary | Matched strict control | Combined experimental run |
| --- | ---: | ---: |
| Stop request to journal running | 5,947.787 ms | 1,804.810 ms |
| Disconnect to journal running | 5,011.798 ms | **944.614 ms** |
| Durable execution gate to journal running | 1,537.517 ms | **188.658 ms** |

These runs used the same revised two-job fixture, pinned image and Codex version. Both jobs succeeded and passed independent code tests. B restored the exact acknowledged checkpoint on the prepaired spare and its old attempt was superseded. No sandbox was opened after the fault. The combined run confirmed independent 404 for the old sandbox 2,167.658 ms after its durable terminal fence. All three test sandboxes and the temporary webhook were removed.

Provider evidence remained variable. A separate valid warm-cache run reached running 448 ms after its exact terminal fence, yet took 9,425 ms from disconnect to running while the provider read remained pending. This campaign demonstrates that the two one-second thresholds can be reached together under the tested conditions. A service-level target requires a repeated distribution across failure modes.

[Transfer timing instrumentation](https://github.com/EfeDurmaz16/fabric/commit/c36142b9) · [Bounded relay batching](https://github.com/EfeDurmaz16/fabric/commit/b15d52ea)

Follow-up SDK relay trials with bounded staggered stop reads reached running after 4,527 ms and 1,032 ms from disconnect, with both code outputs and cleanup verified. In the second trial, four parallel shadow reads of the exact provider session returned HTTP 200 and `stopping` with the project's OIDC credential. The shadow reads had no authority to grant a replacement. The regular scoped observation supplied the terminal proof.

Two repeat WSS setups failed before any job started. A diagnostic repeat stopped before provisioning when the authenticated WebSocket upgrade to the temporary tunnel failed. Establishing and monitoring a stable reverse relay is a separate requirement for repeatable results.

## Repeated stop verification comparison

Forty-four Vercel trials compared the same two real Codex jobs with natural warm checkpoint prefetch, a prepaired spare, and the SDK relay. Both arms used the same binaries, bridge and instrumentation. The active stop cadence was the only setting that differed. Trial order was interleaved by pair. Twenty control and twenty-one adaptive trials completed with both code edits, exact checkpoint and distinct boot evidence, and the expected superseded and successful attempts. Three trials ended before a measured fault.

| Authority interval | Control p50 | Control p95 | Adaptive p50 | Adaptive p95 |
| --- | ---: | ---: | ---: | ---: |
| Disconnect to running | 1,254.280 ms | 9,148.182 ms | 1,179.988 ms | 1,573.754 ms |
| Verified terminal session to running | 262.950 ms | 553.109 ms | 243.576 ms | 486.143 ms |
| Disconnect to verified terminal session | 955.454 ms | 8,729.149 ms | 930.488 ms | 1,345.627 ms |

The p95 is empirical nearest rank, with 20 control and 21 adaptive measurements. Worst disconnect to running was 10,969 ms in control and 2,981 ms with cadence. In the 19 complete pairs, the median adaptive-minus-control difference was −111 ms and the adaptive trial finished first in 12. The median verification GET count was three on each arm. Three adaptive trials ran continuation reads, with 153–303 ms measured gaps. The sample includes cases that settled before the continuation activated.

Two control tails still saw scoped pending status on reads started more than seven seconds after disconnect. Their 3 s polling gaps and late webhook delivery are visible separately in the timing records. A bounded cadence removes the scheduled gap while the watch is active. The provider must still publish a usable exact state before recovery can proceed. The measured p95 depends on the distribution of those provider delays.

The branch's separate strict-mode live smoke used the tracked actuator with cadence opted in. It recorded two pending observations separated by 152 ms, then obtained independent Vercel absence and exited with status 42. Both code outputs passed, the acknowledged checkpoint matched, and the three sandboxes and temporary subscription were removed. Disconnect to running was 3,244.396 ms, including 420.262 ms after the strict stop fence. This smoke is outside the percentile comparison. Across both suites, all 132 allocated test sandboxes were independently confirmed absent.

[Opt-in actuator implementation](https://github.com/EfeDurmaz16/fabric/commit/0fbf4566) · [Vercel webhook timing](https://vercel.com/docs/sandbox/lifecycle-webhooks#handle-duplicate-and-delayed-events)
