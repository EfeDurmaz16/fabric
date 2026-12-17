# Place HarnessAgent sessions and recover a validation job

Give the AI SDK a resolver. The host decides which tenants and IDs are authorized, how to create a compatible sandbox session, and when to release it. This example assumes one trusted owner. Never share a resolver across tenants.

```ts
import { HarnessAgent } from '@ai-sdk/harness/agent';
import { codex } from '@ai-sdk/harness-codex';
import { createVercelNetworkSandboxSession } from '@ai-sdk/sandbox-vercel';
import { vercel } from '@capsule-sdk/ai/fleet';
import { fabric } from '@fabric-jobs/client/harness';

const resolve = fabric({
  providers: [vercel({
    capacity: 1, costMicros: 50_000,
    create: ({ sandboxId, abortSignal }) =>
      createVercelNetworkSandboxSession({ sandboxId, abortSignal, timeout: 300_000 }),
  })],
  maxConcurrency: 1, budget: { usd: 1 },
});
const agent = new HarnessAgent({
  harness: codex, model: 'openai/gpt-5.4-nano', auth: 'ai-gateway',
  getSandboxSession: resolve,
});
```

- Add local or Daytona pools with compatible session callbacks. Factory names describe capacity. They do not provision a machine by themselves. A native command client needs a session adapter before it can serve an agent.
- The resolver runs in one Node process. It batches same-tick requests, ranks the most constrained first, and selects an eligible slot by estimated allocation cost, then observed lease duration. Use a trusted synchronous `requirements(id)` function to require capability labels. Reject unknown IDs. Revoking a label cannot revoke a session already delivered.
- A stable sandbox ID pins a slot. Once all users finish, await `resolve.release(sandboxId)` to destroy it. Await `resolve.close()` in a finally block on shutdown. After a failed or cancelled provider call, explicitly release that ID or close the resolver. Configure Capsule reconciliation for uncertain creation. Retry failed cleanup. A caller must release finished sessions even if other jobs are waiting. Lookup cancellation does not cancel other callers.
- `costMicros` is an estimate per allocation, in millionths of a dollar. Reservations are cumulative, including ambiguous failures. A provider callback must reconcile ambiguous provisioning before attempting another create. Use provider timeouts and billing controls independently. `maxWaitMs` optionally delays spill to a slower host, default zero.
- The SDK test exercises the official Codex adapter's session lookup with two handles and a local verification function. It does not generate tokens. The original `live.mjs` generation example can opt into this resolver with `CAPSULE_PROVIDERS`, plus `VERCEL_SESSION_COST_MICROS` and `FABRIC_BUDGET_USD` in remote mode. Running that example can incur model charges.

## Reproduce without a model

Use Node 24, Bun and pnpm 10.32.1. Run from this directory with a built Fabric 0.3.0 binary for the broader example tests.

```sh
cap="$(mktemp -d)/capsule"
git clone --filter=blob:none https://github.com/EfeDurmaz16/capsule.git "$cap"
git -C "$cap" fetch origin refs/pull/399/head
git -C "$cap" checkout --detach e755bb824d69275630e1a0ee08fb23d379e84ce0
(cd "$cap" && pnpm install --frozen-lockfile && pnpm --filter '@capsule-sdk/ai...' --filter '@capsule-sdk/daytona...' build)
(cd ../../sdk/typescript && bun install --frozen-lockfile && bun run build)
export CAPSULE_AI="$cap/packages/ai/dist/index.js"
export CAPSULE_PROVIDERS="$cap/packages/ai/dist/fleet.js"
export CAPSULE_DAYTONA="$cap/packages/daytona/dist/index.js"
export FABRIC_BIN="$(command -v fabric)"
npm ci --ignore-scripts
npm test
node placement.mjs --offline
node placement-replay.mjs
```

Offline mode simulates the remote slots by launching local processes. Replay uses the recorded host medians and a virtual clock. Neither uses a model or a cloud account.

**Paid compute only.** With scoped VERCEL_OIDC_TOKEN and DAYTONA_API_KEY already available, run `node placement.mjs --live > result.jsonl`. This creates one ephemeral sandbox per provider with outbound traffic blocked and a ten minute lifetime. A timer starts cleanup at 500 seconds. The final test deliberately stops the new Vercel sandbox. Inspect both absence records. Each new invocation provisions another pair. Pass `fabric` after the mode flag to run Fabric first.

## Single live pair

[Raw records](placement-live.jsonl) include starts, completions and cleanup. Both arms used the same 30 Node programs checking a usage report on synthetic histories. Twelve cases require a private slot by policy. No customer data, model, developer edits or Rust daemon participated in the timed comparison. The same warm VMs backed logical leases in both arms. Never run untrusted programs through these shared leases.

| Policy | Verified | Local / Vercel / Daytona | Last private check | p50 | p95 | Last check |
| --- | ---: | --- | ---: | ---: | ---: | ---: |
| First compatible FIFO | 30 | 22 / 2 / 6 | 1199 ms | 815 ms | 1298 ms | 1402 ms |
| Fabric, 100 ms wait limit | 30 | 25 / 2 / 3 | 285 ms | 327 ms | 705 ms | 848 ms |

Each policy reached peak occupancy of 2 / 1 / 1. Times start at batch submission, excluding provisioning and version probes. Percentiles use nearest ranks across 30 checks, not repeated batches. The Vercel and Daytona creation calls ran concurrently and took 590 and 2949 ms respectively. The same VMs were shared, so these timings do not establish a bill reduction.

FIFO ran first. The median local execution was 92 ms there and 49 ms in the second arm. The observed 39.6% reduction in wall time cannot be attributed to scheduling alone. To check sensitivity, replay the actual scheduling functions with constant per-host times, rounded to milliseconds. All tasks on a host take the same time in this model.

| Service profile (local / Vercel / Daytona) | Last private check, FIFO / Fabric | Total, FIFO / Fabric |
| --- | --- | --- |
| FIFO medians (92 / 605 / 201) | 1012 / 552 ms | 1210 / 1210 ms |
| Fabric medians (49 / 371 / 237) | 588 / 294 ms | 742 / 842 ms |
| Pooled (66 / 448 / 213) | 726 / 396 ms | 896 / 896 ms |

The private checks finish earlier across profiles. The optional wait can delay completion by 100 ms. This sensitivity check omits variance, correlations and per-job differences. Alternate order across independent pairs before drawing a general speed conclusion.

## Loss and integration cost

A separate three-check unit saved two completed outputs as a SHA-256 checked prefix in coordinator memory. The third check also computes a checksum. After the Vercel start event, deletion interrupted it with exit 143. Removal took 1924 ms. After confirmed absence the host called `confirmLoss()` and switched eligibility to Daytona. The replacement callback started 0.55 ms later on the existing lease pool. Verification finished 4238 ms after starting removal. Only the third check ran again. A stale save threw and the obsolete return could not win. Both providers returned 404 on cleanup.

`runRecoverable` requires explicit replay safety, accepts at most 1 MiB, and permits one fresh attempt. The host confirms loss and supplies the replacement policy. The checkpoint does not survive coordinator exit and cannot fence external side effects. No agent conversation or entire filesystem was moved. FIFO was not timed during this separate failure exercise.

The recorded revision df42ff96 counted 28 nonblank, noncomment lines for [FIFO](fifo.mjs) and 20 for [Fabric](adaptive.mjs), including imports. Subsequent error handling adds a line in the Fabric arm. Both use the same Capsule pools, physical host operations, correctness checks and reporting. The count excludes this shared code, SDK internals and the separate recovery exercise. It measures caller code, not engineering time.
