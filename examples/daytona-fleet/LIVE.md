# Two live Daytona sandboxes

One `fabric run` submits a job to A. Capsule owns two private, ephemeral
sandboxes from the same custom snapshot. B is already running and paired.
A writes 256 KiB of randomness. The test requests a checkpoint and waits for
the authority to acknowledge the exact attempt. A then writes a second file
outside the cut. The operator deletes A through Capsule.

The test actuator signals a verified stop only after Capsule checks ownership
and the sandbox endpoint confirms absence. The Fabric scheduler supersedes
A and launches the same job on B. No second submit or manual recovery command
is issued. B must start at the acknowledged checkpoint, reproduce the original
SHA256 digest and reject any workspace containing the later file.

## Run with a test account

Use a new private directory outside any tracked checkout. The CLI and Linux
worker must be matching trusted builds. This example uses the worker pool in
the local Capsule branch at `33ef838` and the Fabric fleet archive at revision
`984481226b37fbf1271e6ab28622234315ee0868`. Build the two Capsule packages
as in [local setup](README.md). The commands below assume a Unix machine,
Node 22.23 or later, the Fabric repository root, and the following variables:

* `CAPSULE` is the path to the Capsule checkout.
* `FLEET` is the extracted fleet archive containing fabric and linux/fabric.
* `DAYTONA_API_KEY` must be set locally. Use an isolated account with
  sandbox creation and deletion permissions. Building the snapshot requires
  snapshot write access. Never put the key in a manifest or guest.

The first command creates a persistent EU snapshot. Keep its receipt for
subsequent runs. Check your account limits and storage charges. Run it once.

```sh
OUT=$(mktemp -d)
node scripts/daytona_snapshot.mjs "$CAPSULE" "$FLEET/linux/fabric" \
  "$(cat "$FLEET/linux/fabric.sha256")" > "$OUT/snapshot.json"
```

Verify the receipt before continuing. The builder checks the Linux executable
digest and architecture locally. It copies just that binary and the relay into
a pinned Node image, checks both hashes during build and reads back the
snapshot state. Each guest repeats the checks before running Fabric. Node keys
are generated separately after boot.

The next command creates two billable workers. Each has a ten minute maximum
lifetime and five minute idle stop. Use a fresh output directory for each
experiment. Never reuse or publish the private state inside the run directory.

```sh
node examples/daytona-fleet/live.mjs --live-two "$CAPSULE" "$FLEET/fabric" \
  "$OUT/snapshot.json" "$OUT/run"
```

The driver uses [Daytona PTY sessions](https://www.daytona.io/docs/en/typescript-sdk/process/)
to carry the authenticated Fabric connection. The deterministic test program
is uploaded separately to each worker and never calls an LLM. The coordinator
runs on the operator's machine. This experiment does not implement unattended
provider failure detection. The operator initiates deletion and supplies the
verified stop signal for that exact job.

## Observed on 13 December 2026

| Measurement | Value |
| --- | ---: |
| One time snapshot build and readback | 31.424 s |
| Capsule lease to verified start, A / B | 1,804 / 1,579 ms |
| Lease to worker listener ready, A / B | 3,031 / 2,867 ms |
| First dial plus ping, A / B | 502 / 495 ms |
| Fabric ping RTT, A / B | 62 / 64 ms |
| Checkpoint request to acknowledgement | 536 ms |
| Begin release to verified absence of A | 2,440 ms |
| Verified absence to new grant | 92 ms |
| Grant to running on B | 500 ms |
| **Verified absence to running** | **592 ms** |
| **Begin release to running** | **3,032 ms** |

The 500 ms grant interval includes a 419.614 ms checkpoint fetch and a
1.054 ms filesystem restore. The fetch includes 63.778 ms listing manifests,
61.881 ms fetching a manifest and 292.889 ms fetching data. Guest phase
durations and authority timestamps use separate clocks. Nested durations
must not be added twice. The test intentionally waits two seconds before
returning success on B. This single warm run cannot establish percentiles
or a speedup over a different image.

Both exact IDs returned 404. The first B label query still returned one
record, causing the original cleanup assertion to exit 1 after recovery
passed. Two later independent checks found zero matching records for A and B.
The driver now retries a stale exact match with reads only and fails on an
unexpected ID. This change was tested locally and against the deleted IDs
without provisioning additional workers.
