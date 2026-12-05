# Enroll a preapproved worker on one trusted host

This local trial uses two existing owner sockets, one on the Fabric authority
and one on a worker. The operator approves both public Node IDs in advance.
The worker must already have access to its own harness if it will execute real
model calls. The bootstrap does not read, copy or exchange harness credentials.

Start both daemons on distinct loopback addresses with private state directories.
Get the public Node IDs directly from their owner sockets.

```sh
FABRIC_HOME="$AUTHORITY_HOME" fabric --json node id
FABRIC_HOME="$WORKER_HOME" fabric --json node id
```

To admit a job before the worker completes enrollment, configure one
`runner_slots` entry on the authority for the approved worker ID before the
authority starts, using its owner-controlled `authority.toml`. Stage the
one-way route with `FABRIC_HOME="$AUTHORITY_HOME" fabric node add "$WORKER_ID"
"$WORKER_ADDRESS"`. Leave the authority unpaired on the worker. Submit a job
pinned to the worker using the public facade. While the initial create is
pending, disconnect the submitter. Within the configured pinned-probe retry
window, invoke the bootstrap on the authority host:

```sh
python3 scripts/enroll_trusted_worker.py --fabric "$(command -v fabric)" \
  --authority-home "$AUTHORITY_HOME" --authority-id "$AUTHORITY_ID" \
  --worker-home "$WORKER_HOME" --worker-id "$WORKER_ID"
```

The bootstrap checks each owner socket against its pin, installs the
reciprocal trust entry and returns an identity only after an authenticated
Fabric ping. Retry the same command after a partial failure. A rebuilt
worker with a different key is rejected before either peer book is changed.
Existing configured pinned-probe retry, single runner slot and scheduler
rules still apply. Use the owner authority or a separate scoped observer to
inspect the already-accepted job and check the assigned and observed worker.

Run the deterministic test with:

```sh
cargo test --locked -p fabric --test e2e \
  e2e_enrols_a_preapproved_worker_and_places_a_queued_job_after_submitter_exit
```

The test uses real local Fabric nodes and a Codex fixture. It rejects a wrong
replacement identity, repeats the valid bootstrap without a duplicate peer,
and checks that exactly one queued attempt completes after the submitting
daemon stops and its token is revoked. Live paid model execution, provider
provisioning, lease-scoped dynamic runner slots, remote enrollment and
automated worker retirement are separate gates.
