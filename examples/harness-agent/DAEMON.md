# HarnessAgent placement through the Rust daemon

[Run trusted checks in batches](ABLATION.md) with a resident ACP handler, shared leases and optional duration estimates.

The `@fabric-jobs/client/daemon-harness` resolver asks the running Fabric authority to place each session. It returns a session only after checking the assigned runner, primary task, generation and active grant against the journal. The library is experimental and supports preallocated capacity only.

```ts
import { daemonFabric } from '@fabric-jobs/client/daemon-harness';

const resolve = daemonFabric({
  client,
  runners: [
    { node: nodes.local, provider: localPool },
    { node: nodes.vercel, provider: vercelPool },
    { node: nodes.daytona, provider: daytonaPool },
  ],
  requirements: id => trustedPolicy(id),
});
broker.bind((name, key, signal) => resolve.claim(nodes[name], key, signal));
const agent = new HarnessAgent({ harness: codex, world, model, getSandboxSession: resolve });
```

Supply a trusted FabricClient and one Capsule pool per registered node. Configure the corresponding slot limits on the authority. The broker must accept each runner on its own trusted channel. The [example](daemon.mjs) uses private Unix sockets on one machine. It does not trust a runner ID from the prompt.

1. The host submits a managed job with an empty source, an opaque random key and the `fabric-lease` ACP program. The resolver can express unrestricted placement and single-node pins. It rejects a proper subset of multiple runners.
2. The Rust authority grants a slot. The selected ACP process sends only the lookup key back to the broker. The matching provider opens the session after the host validates the grant. Credentials stay on the host.
3. Once all session users finish, await `resolve.release(id)` for success or `resolve.fail(id)` for a failed check. Retry cleanup on ambiguity. Always await `resolve.close()` before shutting down the broker. The sample also checks the final attempt status in the journal.

The daemon persists managed jobs. Provider handles, broker bindings, the ID mapping and the recovery checkpoint live in the Node host. A host restart cannot currently reattach them. Use a single trusted namespace and only externally capped, already provisioned resources. Unknown node assignments fail closed. The broker does not revoke external tokens or side effects.

## Reproduce

Follow [setup](PLACEMENT.md#reproduce-without-a-model) with Capsule at commit `a1f549fe040c0796a710aa90c9effe6df0b55ec3` instead of the earlier revision. Build this Fabric checkout's TypeScript SDK. From this directory with the setup exports and the Fabric 0.3.0 binary available, run the following.

```sh
node --test daemon.test.mjs
node placement.mjs --offline daemon > /tmp/local-comparison.jsonl
node daemon-report.mjs /tmp/local-comparison.jsonl
```

The test opens two session handles using HarnessAgent v2's Codex adapter and a local verification function. It makes no inference request. The benchmark runs the fixed programs directly through the resolver. Offline mode substitutes local Node processes for cloud execution.

A **paid** invocation of `node placement.mjs --live daemon` with scoped Vercel OIDC and Daytona credentials creates one disposable sandbox at each provider. Both have a ten minute lifetime and blocked outbound traffic. Keep stdout as JSONL and pass the result to `daemon-report.mjs`. Every invocation creates another pair.

## Scope

Three local Fabric daemons communicate over loopback TCP with TLS. The authority also serves the two local slots. The two other daemons are one-slot proxies for actual commands on Vercel and Daytona. The cloud VMs do not host the daemons. Only the local runner can take the twelve private checks.

The order is FIFO, Rust, Rust, FIFO. Both policies execute the same 30 programs on the same four warm slots. FIFO takes the oldest eligible job. It does not pay for the daemon journal, RPCs, or an ACP process per grant. The comparison measures end-to-end integration overhead and cannot isolate a ranking algorithm. Each Rust arm verifies 30 distinct grants and terminal receipts. The loss phase uses separate managed jobs for the old and new attempts under a single host-side recovery call.

- `elapsedMs` ends at the last verified program output. `settledMs` includes releasing sessions and checking final journal receipts. Provisioning and cluster startup are separate.
- `submitAckP50Ms` measures the median time from the SDK submit call to its acknowledgment. `submitToCallbackP50Ms` includes queueing, dispatch and ACP startup. These intervals overlap.
- Slot occupancy divides the sum of host execution intervals by four times the batch duration. It includes transport and process waits. It does not measure CPU usage.
- Per-arm p50 and p95 are completion times from batch start across the 30 jobs. The report averages two batches per policy, without claiming repeatable tail estimates or cost savings.

## Measured on 17 December 2026

[Raw JSONL](daemon-live.jsonl) from `80f3247f`. Run `node daemon-report.mjs daemon-live.jsonl` to check the inputs, slot limits, grants, cleanup and timings.

| Arm | Local / Vercel / Daytona | p50 | p95 | Last private | Last output | With final checks |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| FIFO 1 | 24 / 2 / 4 | 367 ms | 642 ms | 573 ms | 967 ms | 968 ms |
| Rust 1 | 21 / 3 / 6 | 1002 ms | 1863 ms | 1579 ms | 2054 ms | 2113 ms |
| Rust 2 | 21 / 4 / 5 | 1112 ms | 1834 ms | 1673 ms | 2236 ms | 2294 ms |
| FIFO 2 | 24 / 2 / 4 | 410 ms | 722 ms | 646 ms | 848 ms | 849 ms |

All 120 outputs passed, including 60 unique daemon grants across the two batches. Slot occupancy averaged 79.8% in FIFO and 45.6% through the daemon. The Rust arm took 2.36 times as long. Mean time until the first validation began was 209 ms for Rust and under 1 ms for FIFO. Median submission acknowledgment was 149 and 107 ms for the two Rust batches. Median time to the ACP callback was 821 and 876 ms, including queueing.

The final result came from the one Vercel slot in every batch. Its timeline accounts for the entire gap without summing overlapping measurements.

| Mean interval on the Vercel slot | FIFO | Rust | Additional time |
| --- | ---: | ---: | ---: |
| Before first command | 1.94 ms | 256.29 ms | 254.35 ms |
| Commands including transport | 905.79 ms | 1585.72 ms | 679.93 ms |
| Gaps between commands | 0.02 ms | 303.06 ms | 303.04 ms |

The daemon sent three or four checks to Vercel versus two in FIFO. The command mix changed too. The gap does not measure pure network or scheduler CPU. Test persistent runners with one lease for multiple checks, then account for observed provider duration before spilling short work onto remote slots.

The local cluster took 182 ms to initialize. Creation took 596 ms on Vercel and 2308 ms on Daytona in parallel. During a separate loss check, the first attempt’s in-flight command exited with status 143. Vercel deletion took 1826 ms. The Daytona callback started 76 ms after confirmation. End-to-end verification took 4022 ms. Two saved checks were retained and one repeated. The old save failed, the old result lost, and the journal recorded a failed lease and a successful replacement. Both sandbox lookups returned 404. No model calls were made.
