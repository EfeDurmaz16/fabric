# Verified local Pi handoff

Build Fabric with `cargo build --locked -p fabric` and use Node 22.23.2 or compatible on a Unix host. Set FABRIC_BIN to its absolute path if the binary is outside target/debug.

```sh
cd examples/pi-durable/bridge
node --test stop.test.mjs
node reject.mjs
node smoke.mjs --timer
node smoke.mjs
```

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

Only use this example with its trusted, fixed same-user workers. Local files and process IDs do not isolate hostile code running under the same UID. No remote machine death, network partition, process memory transfer, broker crash or exactly-once external effect is established. A real remote actuator must verify the exact provider session independently. Do not sign on a socket close, missing heartbeat or guest self-report.

## Local measurements

12 December 2026, Node 22.23.2, debug Fabric binary, one host, milliseconds, nearest-rank percentiles. Run five alternating pairs of `node smoke.mjs --timer` and `node smoke.mjs`, then fifteen more verified runs. For each run subtract times.kill from the indicated timestamp. The verified series includes the first five pairs.

| Mode | Runs | Grant p50 / p95 | Broker resume p50 / p95 |
| --- | ---: | ---: | ---: |
| Timer | 5 | 21490 / 23479 | 21701 / 23644 |
| Verified, paired subset | 5 | 54 / 70 | 246 / 343 |
| Verified, full series | 20 | 59 / 75 | 239 / 338 |

In the timer control the median time to unavailable was 11374 ms. From unavailable to grant the median was 10116 ms. In the verified series those medians were 26 and 34 ms. The remaining median grant-to-callback time was 174 ms. The five-sample p95 is the maximum. These small local samples do not predict cloud latency.

An earlier Cloudflare to Daytona run with a live Pi model measured 23595 ms from runner kill to broker acceptance and 49398 ms from submission to observed completion (one observation, previous bridge). The local smoke test does not reproduce that cloud job or measure model latency.
