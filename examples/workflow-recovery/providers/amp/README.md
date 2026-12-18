# Restore a Fabric checkpoint in an Amp Orb

The adapter uses a dedicated [Amp self-hosted provider](https://ampcode.com/docs/orbs/self-hosted).
It starts a local Docker Orb, restores and verifies the Fabric checkpoint before
bootstrapping Amp, runs one caller-supplied Amp turn, and removes its own containers.
Use a provider registered for this experiment and run only one invocation per provider at a time.
The Amp thread is private and remains in the Amp account after the run.

## Run

Required inputs are a Fabric checkpoint archive containing a single top-level
`store/` directory, its SHA-256, the originating Fabric job ID, the native BLAKE3
snapshot ID and the expected workspace fingerprint produced on the source workspace.
Use a trusted archive and Linux checkpoint executable. Build the native helper with
`cargo build --locked -p fabric-store --example workflow_checkpoint` for the Orb
platform. The official image and platform default to x86-64. Other images must provide
`amp`, Node.js, Git, tar, and sha256sum. Set `FABRIC_AMP_IMAGE` and `FABRIC_AMP_PLATFORM`
to select a matching image and Linux executable.

```sh
amp orb provider create fabric-demo
export FABRIC_CHECKPOINT_BIN=/absolute/path/to/linux/workflow_checkpoint
export FABRIC_AMP_STREAM_FILE=/absolute/path/to/new-amp-events.ndjson
node examples/workflow-recovery/providers/amp/orb.mjs \
  fabric-demo "$JOB_ID" "$SNAPSHOT" "$STORE_TGZ" "$ARCHIVE_SHA256" "$WORKSPACE_SHA256" \
  < task.txt
```

The restored workspace is at `/fabric-workspace/repo` inside the Orb. In the
task, ask Amp to work in that directory. Use `FABRIC_AMP_MODEL` to select
an account-supported Amp model, or leave it unset for the Amp default.
`FABRIC_WORKSPACE_FINGERPRINT` may point to an absolute path to the same trusted
helper used at the source. By default it is read beside the Workflow coordinator.
The Amp turn stream goes to stderr or to the new file selected above.

A successful invocation returns one JSON record with the input job and snapshot
IDs, verified archive and workspace hashes, Orb ID, local Docker ID and Orb
workspace path. The hash is computed in the Orb before the assistant turn.
Set `FABRIC_AMP_OUTPUT_DIR` to an existing directory to also capture the final
workspace after the Amp turn. The optional `output` object includes the new
native snapshot ID, workspace fingerprint, archive checksum and local archive path.
The adapter leaves checkpoint acknowledgment and publication to its caller.

## Take the same Orb over on another host

`orb.mjs` restores one checkpoint into one Orb on the host that runs it. When that
host is lost before pause runs, Amp sends spawn with the same `ORB_ID` and the
Orb's disk is gone. `fleet.mjs` is the dispatch program for that case: every
host runs it as the provider's executable, and the newest checkpoint of each
Orb lives in a directory all hosts can reach.

```sh
# Once, from the machine that made the first checkpoint:
export FABRIC_AMP_OFFHOST=/shared/fabric-amp      # every host must see the same directory
node examples/workflow-recovery/providers/amp/fleet.mjs seed \
  "$JOB_ID" "$SNAPSHOT" "$STORE_TGZ" "$ARCHIVE_SHA256" "$WORKSPACE_SHA256"

# On each host (A, B, ...), the same provider name:
export FABRIC_AMP_OFFHOST=/shared/fabric-amp
export FABRIC_AMP_LOCAL=/var/lib/fabric-amp      # this host's own disk
export FABRIC_AMP_HOST=host-a                    # unique per host
export FABRIC_CHECKPOINT_BIN=/absolute/path/to/linux/workflow_checkpoint
node examples/workflow-recovery/providers/amp/fleet.mjs provider fabric-fleet

# Between turns, on the host that holds the Orb:
node examples/workflow-recovery/providers/amp/fleet.mjs checkpoint amp-...
# Any host:
node examples/workflow-recovery/providers/amp/fleet.mjs status amp-...
```

On spawn, a host that holds a live container at the current generation starts
it again. Any other host copies the newest checkpoint (the head, or the seed for
a new Orb) to its own disk, checks its SHA-256, claims the next generation with
an exclusive create, starts a fresh Orb container, restores the Fabric snapshot,
checks the snapshot ID and the Git workspace fingerprint, and only then runs
`amp orb bootstrap`. Each restore is recorded under `orbs/<ORB_ID>/restores/`.

`checkpoint`, and every pause, captures the Orb workspace and makes it the head,
but only while the host still holds the current generation; it checks before
capture and again before the head moves. A host that was frozen or cut off and
comes back after another host took the Orb is refused and its container is
stopped. Run `checkpoint` between Amp turns: the capture does not stop Amp's
writes. A corrupt head archive is refused before any generation is claimed.

Limits: the off-host directory must give atomic rename and exclusive create
(a local disk, NFS, or a mounted bucket that honours them); with plain object
storage the claim and head update need conditional writes instead. The fence
covers the head, not the old host's own disk. Work after the last checkpoint is
lost, as with pause.
