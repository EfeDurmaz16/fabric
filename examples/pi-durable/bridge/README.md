# Recover a Pi Durable task after losing its sandbox

What if a coding agent writes a file, then loses its sandbox before the tool returns? Can it finish the repair somewhere else without repeating the write?

**All 24 main trials passed.** Each repair started in a Cloudflare Container and finished in a fresh sandbox on **Daytona, Modal or Vercel**. Each run left one journal entry. We replayed every patch in a clean directory and all three tests passed again.

[Cloud results](#cloud-results) · [Run the local example](#run-the-local-example) · [How the bridge works](#how-the-bridge-works) · [Safety limits](#safety-limits)

## What moved?

| Component | Role during recovery |
| --- | --- |
| Pi Durable | Resumed the same conversation and submission. Its SQLite database stayed in a Cloudflare Durable Object. |
| Fabric | Verified that the original runner stopped, revoked its authority and granted control to a replacement. Four daemons ran on one host. |
| Capsule | Restored five checkpoint files in the destination sandbox and checked the file hashes. |
| Workers AI | GLM-4.7-Flash chose from a fixed set of edits through Pi tools. |

### One repair, step by step

1. Introduce two controlled faults in [is-number](https://github.com/jonschlinkert/is-number/tree/98e8ff1da1a89f93d1397a24d7413ed15421c139) or [escape-html](https://github.com/component/escape-html/tree/b42947eefa79efff01b3fe988c4c7e7b051ec8d8). One of three tests passes.
2. Apply the first fix, append one journal entry and save a checkpoint. Interrupt the Pi session inside the tool, remove the source sandbox and kill the original Fabric runner.
3. Restore the workspace on another provider. Check the hashes, the single journal entry and the expected two passing tests.
4. Finish the second fix. Verify the original upstream file byte for byte, then independently apply the patch and rerun all three tests.

## Cloud results

**A ready sandbox reduced median time to a verified workspace by 79%**, from 6.15 s to 1.27 s. This clock starts at runner termination, after checkpointing and source removal. It stops before the second fix.

| Destination from Cloudflare | Cold | Prewarmed | Completed |
| --- | ---: | ---: | ---: |
| Daytona | 3.81 s | 0.70 s | 8/8 |
| Modal | 6.15 s | 1.27 s | 8/8 |
| Vercel | 12.22 s | 2.31 s | 8/8 |

**Trade-off.** Prewarming moved work before submission. The median interval from provisioning through cleanup grew from 14.71 s to 17.95 s. We did not measure billing. Including setup, median time to completion fell from 19.94 s to 13.86 s. Model response times also varied.

[Per-run timings in milliseconds](cloud-trials.csv) · 12 December 2026 · 2 modules × 3 providers × 2 capacity modes × 2 repetitions. Four observations per cell. The 24 main runs exclude three pilots. One pilot produced no valid repair decision, so the tool blocked the write. Including pilots, 26 of 27 jobs succeeded.

The cloud experiment used Pi Durable 1.10.0, [Fabric](https://github.com/EfeDurmaz16/fabric/tree/b626fa82efe74a04637ec6be2a37f4e44924a1ea/examples/pi-durable/bridge) with additional grant checks, and [Capsule](https://github.com/EfeDurmaz16/capsule/commit/49fd1838abafb0e2c477f112dffb10485509f6bf). The cloud driver is separate from this example. The broker and Pi database survived. These trials do not establish recovery from a full provider outage.

## Run the local example

The local scripts exercise Fabric with a synthetic checkpoint receipt and an in-memory target. They need no cloud credentials or model access. They do not reproduce the cloud timings.

Use Node 22.23.2 or compatible on Unix. From the repository root:

```sh
cargo build --locked -p fabric
cd examples/pi-durable/bridge
node --test stop.test.mjs pool.test.mjs reserve.test.mjs
node pool-smoke.mjs
node reject.mjs
node smoke.mjs --timer
node smoke.mjs
```

Set `FABRIC_BIN` to the absolute binary path if it is outside `target/debug`. Compare the last two commands to see how waiting for a timeout differs from verifying process exit.

## How the bridge works

- [run.mjs](run.mjs) connects the checkpoint and resume callbacks to Fabric.
- [stop.mjs](stop.mjs) handles the lease-specific proof of process exit.
- [pool.mjs](pool.mjs) reserves a private sandbox for one job, checks the replacement grant and confirms cleanup.

<details>
<summary>Checkpoint and resume callbacks</summary>

The smoke test runs four real Fabric daemons on loopback TCP/TLS with a synthetic receipt. No model or provider account is needed. A trusted broker creates private temporary directories for the authority, a fixture checker and two distinct runners. The first managed branch verifies the shared fixture. The second uses an explicit Capsule route, an already connected replacement and restart_from_acknowledged. Each runner has a fresh local HMAC key outside the snapshot. The authority receives only the public half of the broker's ephemeral Ed25519 key.

```js
import { runFabric } from "./run.mjs";
const proof = await runFabric({
  async start(_, { signal }) {
    const receipt = await checkpointAndConfirmSourceGone(signal);
    if (receipt.sourceGone !== true) throw Error("Unconfirmed stop");
    return receipt;
  },
  async resume(receipt, { signal }) {
    return await restoreAndFinish(receipt, signal);
  }
});
```

The caller must independently verify provider ownership, source termination and an external checkpoint before returning a non-secret JSON object of at most 64 KiB with sourceGone set to true. This field expresses the caller's assertion. A script cannot infer provider deletion from a local process exit. The callback timeout is cooperative at 180 seconds. A still running start callback blocks resume. There is no automatic callback replay.

1. The broker validates the grant and authenticated request. It waits for checkpoint acknowledgement for this job, verifies the primary node, job and creation operation against the lease, checks the spare's session and confirms the fixed ACP process is alive.
2. After SIGKILL the broker waits for the exact child to exit and the authenticated ACP PID to disappear. The fixed ACP worker spawns no other processes. Only then does the broker sign the exact lease tuple including request time and TTL. The actuator verifies the signature and active lease before emitting Fabric's verified stop exit code. The timer control waits for ordinary drain instead. Fabric's heartbeat and both ten-second windows are unchanged.
3. The authority records the loss, supersedes the original grant and places the task on the connected spare. The broker checks generation, task, placement, superseded status, job audit, HMAC and receipt digest before resume. It checks the grant again before completion and removes the temporary directory.

Compare times.kill to times.unavailable, times.granted and times.resume in milliseconds on one host. The last interval includes the restored worker callback and broker checks. Setup, checkpointing and spare preparation occur before kill. The timer control changes only verified stop handling.

</details>

<details>
<summary>Optional single-use sandbox pool</summary>

The trusted host can reserve one empty sandbox per Fabric job. Omit `target` to keep the original callbacks. The following sketch uses application-supplied provider and checkpoint functions.

```js
await runFabric({
  target: {
    provider: "modal",
    warm: true,
    reserve: approvedPolicy,
    ttlMs: 90_000,
    async create({ scope, provider, job, runner }) {
      const sandbox = await createPrivateSandbox({ scope, provider, job, runner });
      return {
        env: sandbox.env,
        cleanup: async () => ({ removed: await sandbox.destroyAndConfirm() }),
      };
    },
  },
  start: async (_, { signal, assertCurrent }) =>
    checkpointAndConfirmSourceGone(signal, assertCurrent),
  async resume(receipt, { target, signal, assertCurrent }) {
    assertCurrent();
    await restoreVerifiedCheckpoint(target.env, receipt, signal, assertCurrent);
    assertCurrent();
    return finishTask(target.env, signal, assertCurrent);
  },
});
```

By default, the broker creates the target on demand after the source has stopped.
The operator must set `warm: true` **and** supply a supported `reserve` to open
a spare before the source callback. Callers that previously supplied only
`warm: true` now get the demand path. Omit `target` entirely for no provisioning.
The fallback `create` callback can incur charges when invoked on demand.

A claim requires the restored receipt, confirmed source stop and current
generation 2 on the designated replacement. The broker rechecks the authority
after provisioning and on every `target.env` access. Host code must also call
`assertCurrent()` before each write and never retain a raw environment.

**Experimental reserve policy.** Feed [the offline sizing report](../../../docs/fleet-capacity.md)
for the same provider and worker pool into a trusted host adapter. The report
uses actual queue delays and an operator measured startup p95. This example
does not estimate a bill or equip a cloud provider with missing capabilities.

```js
import { reconcileReserve } from "./reserve.mjs";

const approvedPolicy = {
  path: "/private/operator/fleet.sqlite", // persistent, operator owned
  provider: "modal", // illustrative, no built in adapter
  report, // parsed JSON from fleet_capacity.py
  trust: binding => inventory.authorized(binding), // synchronous, boolean
  quoteMicrousd: 30000, maxMicrousd: 50000, // per spare, all amounts illustrative
  leaseMs: 180000,
  enforcesExpiry: true,
  open: intent => adapter.reserve(intent),
  drain: intent => adapter.fenceAndDrain(intent),
  remove: intent => adapter.destroyAndConfirm(intent),
};
await reconcileReserve(approvedPolicy);
```

Use one database per pool across all brokers on the same host. Keep the
database in a private directory outside any workspace. Run reconciliation
on startup and periodically. No new warm create can replace an unresolved
intent. The unique slot covers pending, claimed and draining resources.
Retries for a recorded job are refused. A missing recommendation, nonpositive
slot suggestion, incompatible provider, untrusted route, missing estimate,
over budget estimate or occupied slot keeps a new job on demand.

The host must enforce the following contract before enabling this policy.

* `open` binds a private sandbox to the exact job, scope, runner, provider and
  idempotency ID. Enforce `maxMicrousd` and hard `expiresAt` independently of
  the broker. Return `{id, expiresAt, env}`. Apply provider request timeouts.
  Only the nonsecret intent is persisted. The idle pool timer ends on claim,
  but the provider expiry must survive the broker and span the entire task.
* `drain` must fence even a late create, stop new work and return
  `{id, drained: true}` only after all claims finish or are revoked.
  `remove` returns `{id, removed: true, retainedBytes}` after confirming
  compute deletion. Unknown retained storage is reported as `null`.
  Both operations verify the binding and are idempotent even if create failed.
* Recovery retires an expired or draining intent by its original ID. It
  never recreates an ambiguous sandbox or resumes a crashed broker's grant.
  An expired timestamp alone cannot release the slot. Unconfirmed cleanup
  blocks further warm starts until reconciliation succeeds.

The [tests](reserve.test.mjs) exercise two bursts, idle expiry, a child
process exiting after intent persistence, lost replies and uncertain drain.
Provider callbacks are local test doubles. No hosted provider is certified.

Compare `times.prepared - times.preparing` for provisioning, `times.claimed - times.claim` for assignment including checks, and `times.removed - times.completed` for cleanup. Include prewarming when reporting end-to-end cost. `node pool-smoke.mjs` runs the real local authority and runners with an in-memory target fixture. It checks both modes, stale access, unconfirmed source stop, failed restore and uncertain deletion.

</details>

<details>
<summary>Local timing results and methodology</summary>

12 December 2026, Node 22.23.2, debug Fabric binary, one host, milliseconds, nearest-rank percentiles. Run five alternating pairs of `node smoke.mjs --timer` and `node smoke.mjs`, then fifteen more verified runs. For each run subtract times.kill from the indicated timestamp. The verified series includes the first five pairs.

| Mode | Runs | Grant p50 / p95 | Broker resume p50 / p95 |
| --- | ---: | ---: | ---: |
| Timer | 5 | 21490 / 23479 | 21701 / 23644 |
| Verified, paired subset | 5 | 54 / 70 | 246 / 343 |
| Verified, full series | 20 | 59 / 75 | 239 / 338 |

In the timer control the median time to unavailable was 11374 ms. From unavailable to grant the median was 10116 ms. In the verified series those medians were 26 and 34 ms. The remaining median grant-to-callback time was 174 ms. The five-sample p95 is the maximum. These small local samples do not predict cloud latency.

An earlier Cloudflare to Daytona run with a live Pi model measured 23595 ms from runner kill to broker acceptance and 49398 ms from submission to observed completion (one observation, previous bridge). The local smoke test does not reproduce that cloud job or measure model latency.

</details>

## Safety limits

Only use this example with its trusted, fixed same-user workers. Local files and process IDs do not isolate hostile code running under the same UID. No remote machine death, network partition, process memory transfer, broker crash or exactly-once external effect is established. A real remote actuator must verify the exact provider session independently. Do not sign on a socket close, missing heartbeat or guest self-report.
