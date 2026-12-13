# Two live Daytona sandboxes

To reproduce the **30 silent interruptions**, start at [setup](#run-with-a-test-account)
and choose the adaptive command. Each alternative experiment below creates
its own pair of billable workers.

The initial deletion experiment uses two sandboxes. One `fabric run` submits a job to A. Capsule owns two private, ephemeral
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

Follow the [local setup through Add Capsule](README.md#add-capsule).
Use the two PR branches together. The instructions target Fabric
`98c655ec` and Capsule `68793763`. Historical revisions below identify
earlier experiments. They may lack the current flags.

The simplest build uses a Linux amd64 host with Debian 12, Git, Node 24,
rustup and build tools. The pinned snapshot uses Debian 12. A Linux binary
linked against a newer glibc can fail at startup. From the Fabric root:

```sh
umask 077
OUT=$(mktemp -d /tmp/fab.XXXXXX)
FLEET="$OUT/fleet"
CAPSULE=$(cd ../capsule && pwd -P)
mkdir -p "$FLEET/linux"
cargo build --locked --release -p fabric --bin fabric
cp "${CARGO_TARGET_DIR:-target}/release/fabric" "$FLEET/fabric"
cp "$FLEET/fabric" "$FLEET/linux/fabric"
sha256sum < "$FLEET/linux/fabric" | cut -d' ' -f1 > "$FLEET/linux/fabric.sha256"
```

On macOS, use a native CLI in `$FLEET/fabric` and supply the Linux amd64
executable and its bare SHA256 from the same revision under `$FLEET/linux`.
Keep the private run directory short for Unix sockets.

Set `DAYTONA_API_KEY` locally for a test account with sandbox creation and
deletion, snapshot write access, EU capacity for two simultaneous workers
and support for blocking outbound traffic. Never put the key in a manifest
or guest. The adaptive test requires explicit network policy confirmation.

The first command creates a persistent EU snapshot. Keep its receipt for
subsequent runs. Check your account limits and storage charges. Run it once.

```sh
node scripts/daytona_snapshot.mjs "$CAPSULE" "$FLEET/linux/fabric" \
  "$(cat "$FLEET/linux/fabric.sha256")" > "$OUT/snapshot.json"
```

Verify the receipt before continuing. The builder checks the Linux executable
digest and architecture locally. It copies just that binary and the relay into
a pinned Node image, checks both hashes during build and reads back the
snapshot state. Each guest repeats the checks before running Fabric. Node keys
are generated separately after boot.

### Run the adaptive test only

This command uses two billable workers with ten minute lifetimes. The driver
checks an eight minute budget between rounds. Use a fresh output directory.
Inspect deletion and lease checks before retrying a failed run.

```sh
node examples/daytona-fleet/live.mjs --live-two-adaptive "$CAPSULE" "$FLEET/fabric" \
  "$OUT/snapshot.json" "$OUT/adaptive"
node examples/daytona-fleet/loss-report.mjs "$OUT/adaptive/events.jsonl"
```

Check `samples`, `stale_refusals`, `control` and `partition.fault_to_running_ms`.
Read the [measured results](#adaptive-timeout-and-healthy-traffic).
Stop here. The snapshot persists after worker cleanup. Remove it in the
Daytona dashboard if you no longer need it. Keep run state private.

### Optional deletion experiment

The next command creates two additional billable workers. Each has a ten minute maximum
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

## Planned handoff with a warm checkpoint

Use matching Fabric builds with the prefetch change (a4e5ba29) and Capsule
with strict network policy readback (cb43696). Build a fresh snapshot for the
new binary. This alternative command also provisions two billable sandboxes.

```sh
node examples/daytona-fleet/live.mjs --live-two-fenced "$CAPSULE" "$FLEET/fabric" \
  "$OUT/snapshot.json" "$OUT/fenced"
```

The authority sets `prefetch_checkpoints = true` in `capsule-pool.toml`.
B explicitly trusts that paired authority by its canonical node ID in the private
file `$FABRIC_HOME/checkpoint-prefetch-from` (0600). The daemon offers an
acknowledged cut to the idle spare on the job's recovery route. This fills
the content store without giving B permission to execute. A failed or skipped
prefetch leaves the normal fetch path available. The test requires a confirmed
cache hit for this exact cut, so a miss fails the experiment.

This experiment uses a credential free fixture with no external side effects.
Capsule requests blocked outbound networking and checks the provider response.
Before retiring A, the driver checks its running state and network policy again.
A pending synthetic model request must block the fence. Once idle, the gate
retires exactly A's grant. The test checks admission again, triggers a late
completion from A and requires a Superseded refusal. The driver initiates
deletion only after observing B running with A still alive. Never assert the
gateway marker for a real workload unless every model request goes through the
gate and any other external writes are independently fenced.

### Single EU trial on 13 December 2026

| Interval | Duration |
| --- | ---: |
| Checkpoint request to acknowledgement | 567 ms |
| Background prefetch of acknowledged cut | 516 ms |
| Fence request to fence response | 10 ms |
| Fence response to new grant | 65 ms |
| New grant to running on B | 96 ms |
| **Fence request to running on B** | **171 ms** |
| A release to verified absence, after B started | 2,433 ms |

The first two rows happen before the measured handoff. From initial checkpoint
request to B running, the trial took 2,580 ms, including driver polling, a
post-cut mutation, a deliberate 751 ms pause to exercise the stale report
before the next heartbeat, network policy readback and the pending request
test. B checked the local checkpoint in 282 microseconds and restored the
workspace in 3,294 microseconds without a demand fetch. Both sandbox IDs
returned 404 and both lease queries returned no records.

The earlier trial measured a release through verified deletion. This one
measures a planned grant change with the data already available. The images
also differ. Neither measures unexpected failure detection, cold provisioning,
inference or a percentile.

## Unannounced loss with a warm checkpoint

Use the same builds, restricted account, snapshot and isolation conditions as
the planned handoff. This command creates two billable private workers. Keep
the output directory private. The report can be recomputed without credentials.

```sh
node examples/daytona-fleet/live.mjs --live-two-loss "$CAPSULE" "$FLEET/fabric" \
  "$OUT/snapshot.json" "$OUT/loss"
node examples/daytona-fleet/loss-report.mjs "$OUT/loss/events.jsonl"
```

The first 30 trials reuse the same two sandboxes. Each gets fresh daemons,
identities, job, state directories and random 256 KiB input. After the
acknowledged cut reaches B, the injector sends SIGKILL to the verified
Fabric daemon on A. The final trial deletes sandbox A through Capsule.
The authority receives no advance notice of either fault. No watcher
reports a verified provider stop to the scheduler in this mode.

The bridge signals guest EOF or PTY closure. The operator requests a
disconnected fence over private IPC. Rust independently checks that A has
no remaining session, B is ready and the exact grant has no active model
request. The driver checks that the restricted call is refused before the
fault and that A cannot start another model request afterward. It requires
a successful second generation using the acknowledged cut, a cache hit,
the original file digest and no file written after the checkpoint.

The clock starts immediately before issuing the fault request on the
operator machine, including network delivery, and stops at the authority's
first running record for B. The last trial includes the lease ownership
check before deletion. Both timestamps use the same machine. Detection
here includes fault delivery and notification, not just time inside Fabric.
The report uses nearest rank on complete process trials only. The full
sandbox loss is a separate observation. The fixture does not measure a
silent network partition, cold workers, an unfinished prefetch or inference.
The disconnect handler is wired by this driver. Running an arbitrary
Fabric job without the bridge and gate does not opt it into early takeover.

### Live EU measurements on 13 December 2026

| Interval | Process p50 | Process p95 | Sandbox deletion, one trial |
| --- | ---: | ---: | ---: |
| Fault request to transport signal | 78 ms | 86 ms | 684 ms |
| Signal to fence response | 11 ms | 15 ms | 13 ms |
| Fence response to grant | 67 ms | 75 ms | 66 ms |
| Grant to B running | 89 ms | 122 ms | 87 ms |
| **Fault request to B running** | **248 ms** | **278 ms** | **850 ms** |

All 30 daemon crashes recovered in less than a second. The slowest took
380 ms. Percentiles use the 15th and 29th ordered samples of each interval
separately. Do not sum the percentile columns. Background prefetch took
503 ms at p50 and 648 ms at p95 before the crashes. The median restore on B
took 2.173 ms. The replacement readiness probe alone took 65.616 ms at p50.

Full sandbox deletion was verified after 3,508 ms. The authority observed B
running 2,658 ms earlier. One sample cannot establish a sandbox deletion
percentile. A separate initial pair had a fixture child blocking checkpoint
capture before any crash. That setup was discarded, the fixture switched to
a single process and both pairs were confirmed absent by ID and lease.

## Silent partition and delayed completion

Use the local authority with refusal logging (f0ee2162 or later) and the
same prefetch capable Linux image as the disconnect experiment. This command
creates two billable private Daytona sandboxes and uses them for 30 trials.

```sh
node examples/daytona-fleet/live.mjs --live-two-partition "$CAPSULE" "$FLEET/fabric" \
  "$OUT/snapshot.json" "$OUT/partition"
node examples/daytona-fleet/loss-report.mjs "$OUT/partition/events.jsonl"
```

1. Start with fresh identities, a new job and 256 KiB of random data. Wait
   for B to prefetch the exact acknowledged checkpoint. Confirm that an
   outstanding model reservation blocks retirement and that the original
   session is still connected.
2. A local relay stalls the encrypted stream both ways, buffering at most
   1 MiB per direction. No FIN, reset or transport failure is sent. The
   Daytona management channel stays available for injecting and inspecting
   the workload. Only Fabric traffic is affected.
3. A separate monitor probes A with authenticated Fabric pings. Healthy
   probes start 125 ms apart. Each missed probe gets 180 ms before the
   next starts. The first stall is offset across rounds. Three unanswered
   probes trigger an operator request to retire the isolated grant.
   The authority checks ownership, idle model gate and available spare.
   Timing starts at the stall and ends at B's first running record.
4. After B starts, check that A is alive and have A produce a conflicting
   local result. Keep the link stalled until B succeeds. Release buffered
   bytes on the original connection. All three outstanding probes must
   return, the authority must reject A's completion as superseded and the
   recorded winner and B's output digest must remain unchanged.

The monitor is part of this experiment. Normal Fabric heartbeat deadlines
are unchanged. Short probe deadlines can also expire during congestion or
scheduler stalls. This measures a warm takeover on an isolated workload.
The test does not fence arbitrary third party writes or measure false
positives on a production network. The harness is a deterministic program,
with synthetic gate requests and no inference.

### EU results, 13 December 2026

All 30 trials completed in under a second from the start of the stall to B
running. Each trial used fresh identities, state and a different 256 KiB file.
All 30 delayed success reports were refused as superseded. In every trial
the successful generation and digest were unchanged after healing.

| Interval | p50 | p95 | Max |
| --- | ---: | ---: | ---: |
| Stall to three outstanding probes | 529 ms | 591 ms | 593 ms |
| Detection to fence response | 13 ms | 20 ms | 48 ms |
| Fence response to new grant | 67 ms | 70 ms | 71 ms |
| Grant to B running | 89 ms | 206 ms | 258 ms |
| **Stall to B running** | **710 ms** | **799 ms** | **926 ms** |
| Resume traffic to refusal logged | 6 ms | 8 ms | 9 ms |

Nearest rank is calculated separately per interval. The last row is a
subsequent safety check. The stream stayed stalled for a median 2,932 ms.
Background prefetch took 498 ms at p50 and 544 ms at p95 before injection.
These are measurements on one warm pair, not a service level guarantee.

## Adaptive timeout and healthy traffic

This optional experiment starts two billable EU sandboxes. It reuses the
existing snapshot and changes only the example monitor. The original
partition command and Fabric daemon keep their existing defaults.

```sh
node examples/daytona-fleet/live.mjs --live-two-adaptive "$CAPSULE" "$FLEET/fabric" \
  "$OUT/snapshot.json" "$OUT/adaptive"
node examples/daytona-fleet/loss-report.mjs "$OUT/adaptive/events.jsonl"
```

Each of 30 trials begins with ten healthy probes spaced about 125 ms apart.
The monitor learns from up to 32 recent successful probe durations on this
pair, including relay and CLI time. It starts at 180 ms. After eight samples,
the deadline is p95 plus the greater of 15 ms and twice the gap between
p95 and p50, bounded to 110 through 350 ms. It freezes for each injected
stall. Delayed replies from injected stalls never train the estimator.

Both policies are scored on the same healthy traffic without revoking
authority. A valid reply resets suspicion even if overdue. An alert requires
three unanswered deadlines since the last reply. Recovery timings below
compare separate sequential experiments on different pairs, each with a
warm spare and a prefetched checkpoint. No model inference was used.

### EU results, 13 December 2026

All 30 trials resumed within a second. The authority rejected all 30 delayed
results after reconnection and retained the winning digest.

| Interval | p50 | p95 | Max |
| --- | ---: | ---: | ---: |
| Adaptive probe deadline at fault | 112 ms | 186 ms | 186 ms |
| Stall to detection | 377 ms | 561 ms | 592 ms |
| Detection to B running | 169 ms | 196 ms | 211 ms |
| **Stall to B running** | **538 ms** | **725 ms** | **759 ms** |

Three of 300 healthy probes missed their adaptive deadlines. None missed
180 ms. Neither policy alerted in the 30 healthy windows. The slowest probe
took 155 ms overall with a reported RTT of 62 ms. Background prefetch took
496 ms at p50 and 515 ms at p95. Both sandboxes were removed and verified
absent by ID and lease. This short control cannot establish a long term
false alarm rate.
