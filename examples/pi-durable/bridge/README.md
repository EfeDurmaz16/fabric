# Local Fabric grant handoff

Tested with Node 22.23.2 and Fabric b48dbd2f307f147641ac4535b4beb29c2f0cfacd. Build Fabric with `cargo build --locked -p fabric` and set FABRIC_BIN to its absolute path if the binary is outside target/debug.

```sh
cd examples/pi-durable/bridge
node smoke.mjs
node reject.mjs
```

These controls run local TCP/TLS daemons on loopback, without external model calls or cloud resources. The smoke command prints a real Fabric scheduling run with a synthetic receipt. The callback broker is a trusted process on the same host as the three nodes. Each daemon uses a fresh home, state directory and key. The first and second ACP runners receive different ephemeral HMAC keys via Fabric's task secret mechanism. Cloud credentials are never sent to a runner. The authority and broker survive the simulated crash.

```js
import { runFabric } from "./fabric/run.mjs";
const proof = await runFabric({
  async start(_, { signal }) {
    return await checkpointAndConfirmSourceGone(signal);
  },
  async resume(receipt, { signal }) {
    return await restoreAndFinish(receipt, signal);
  }
});
```

The application is responsible for validating provider ownership, state and confirmed source termination. It must throw if any prerequisite is uncertain. Return only non-secret JSON objects up to 64 KiB, with immutable identifiers or a small synthetic checkpoint. The receipt is stored in the Fabric job, so it must never contain credentials. Each callback should bound its network operations and honor the abort signal. Timeout is cooperative at 180 seconds. A still running start callback blocks reassignment. There is no automatic callback replay.

1. The authority places an empty managed job on runner A. The broker checks the current grant and verifies the signed request before invoking start.
2. A writes receipt.json in the job, without provider credentials. The host requests a managed checkpoint and waits for acknowledgement.
3. The host pairs runner B and kills A's daemon with SIGKILL. A's ACP process is told to kill itself. Fabric marks the attempt unavailable and supersedes the grant under restart_from_acknowledged.
4. B loads the file restored by Fabric and signs it with its own key. The broker validates the current generation, task, checkpoint, new runner, former grant status, audit history and receipt digest before calling resume with the restored JSON. It checks the grant again before marking completion and then tears down the daemons.

The first synthetic test measured 20.828 s from the kill request to broker acceptance of B. Fabric uses a two-second heartbeat and two ten-second windows for silence and unavailability. See [constants](https://github.com/EfeDurmaz16/fabric/blob/b48dbd2f307f147641ac4535b4beb29c2f0cfacd/crates/fabric-core/src/managed/model.rs#L30-L33) and [authority tick](https://github.com/EfeDurmaz16/fabric/blob/b48dbd2f307f147641ac4535b4beb29c2f0cfacd/crates/fabricd/src/authority.rs#L840-L845). The loss timer was not shortened. Provider sandbox deletion does not attest the death of a separate Fabric runner VM.

This local proof depends on the host broker and same-user private temporary files for callback IPC. Only the receipt transfers through the managed checkpoint. It excludes physical machine failure, recovery of the authority or broker, network partitions and exactly-once external effects.
