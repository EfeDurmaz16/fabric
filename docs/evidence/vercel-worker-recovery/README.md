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
