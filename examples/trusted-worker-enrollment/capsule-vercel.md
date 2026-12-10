# Burst to a Capsule Vercel worker

Configure an authority with a preapproved primary and replacement worker identity for each burst route. Use a separate steady runner for ordinary jobs. Give each burst identity one runner slot in the authority's existing `authority.toml` and pair it with its reserved loopback port. Keep the authority and its checkpoint store outside the Vercel worker VMs.

In the authority state directory, create an owner-controlled `capsule-pool.toml`:

```toml
command = ["/absolute/path/to/node", "/absolute/path/to/scripts/capsule_vercel_worker.mjs", "/absolute/path/to/vercel-workers.json"]
ttl_ms = 600000
checkpoint_before_expiry_ms = 60000
verified_provider_stop = true

[routes]
"<primary-node-id>" = "<replacement-node-id>"
```

The adapter prints its operator configuration with `node scripts/capsule_vercel_worker.mjs --help`. Build Capsule's bridge worker and use the built bridge entry and its pinned Vercel Sandbox SDK. The adapter takes the project's Vercel OIDC token from the authority process environment. Keep the JSON configuration, worker identity files and lease state private. Configure project-local identities and use a pinned Linux Fabric binary and digest. The runner must have an approved harness and model route. The provisioner uses a separate VM per lease and forwards authenticated Fabric TCP/TLS via a loopback bridge over Vercel command streams.

Import the source snapshot, then submit two jobs in one call from the owner socket:

```sh
fabric managed branch --base "$SNAPSHOT" --operation-key "$RUN" \
  --pin-a "$STEADY_NODE" --goal-a "$GOAL_A" \
  --pin-b "$BURST_PRIMARY" --goal-b "$GOAL_B" \
  --harness codex --recovery-b restart_from_acknowledged
```

The authority requests a Capsule lease while branch B waits for its configured worker. Its existing placement protocol authenticates the runner before dispatching work. Once there is an authority-acknowledged checkpoint, the automatic recovery policy can fence an unavailable attempt and place the same job on the reserved replacement. The authority uses only previously acknowledged checkpoint bytes. Use `fabric managed checkpoint JOB` to create an explicit recovery point while work is running. Inspect the job to track attempts and the continuation fidelity. The route supports one worker replacement per job. A subsequent loss uses the ordinary recovery rules and does not create a third worker.

The optional `checkpoint_before_expiry_ms` requests one checkpoint on a running primary during the final minute in this example. Set the lead time above zero and below the TTL, allowing time to capture, transfer and verify the workspace. Omit it to keep manual checkpoints. The clock starts at the original lease request, including VM startup. A pool reload reuses the same checkpoint key. A pending checkpoint, handoff or cancellation takes precedence.

The agent resumes after capture. Recovery uses the latest checkpoint the authority has acknowledged when it makes the recovery decision. If verification runs past the loss, changes since the previous acknowledged checkpoint may be lost. Without any acknowledgement the harness waits for intervention. Inspect the job for acknowledgement before relying on a recovery point.

The actuator emits `provisionMs` when it observes the Vercel VM. Its
`ready` event also includes `setupMs` for guest preparation, plus phase
durations for artifact upload, Codex installation, network policy, and runner
startup when those steps run. Upload and installation may overlap. Use the
setup total for elapsed time. Use the journal grant and first running
observation to bound checkpoint preparation and harness launch together.

Enable `verified_provider_stop` only for the shipped Vercel worker actuator
or an owner-trusted actuator that implements this contract. Exit 42 is
reserved for a verified removal of the exact lease. The Vercel actuator
uses Capsule's ownership check, verifies HTTP 404 for the sandbox, and
persists that receipt before exiting. The authority fences that attempt
and immediately evaluates the existing acknowledged-checkpoint recovery
policy. A timeout, a network error, or a sandbox still stopping does not
qualify. A verified stop without an eligible recovery stays blocked.

The runtime holds the stable request timestamp, operation key and TTL on disk. Capsule checks provider ownership before any release. A lost response leaves the reservation occupied until reconciling the same operation proves its status. When the authority has no remaining claim for a lease, it requests drain by closing the actuator's stdin. Subsequent jobs can reuse the slot after the actuator confirms absence. The provider TTL bounds VM life if the authority or actuator stops permanently.

Use new, dedicated identities when configuring a route. Remote facade clients cannot opt into this route. The owner socket is the administrative boundary for submitting this workflow.

## Let an unpinned job use spare Capsule routes

This is optional and can incur provider charges. Add a dedicated list of primary
identities to the same file. Every entry must already be a key in `[routes]`.
Declare a conservative minimum disk size common to these Codex workers. Keep
the identities paired and reserve a single slot per identity as above.

```toml
[overflow]
primaries = ["<primary-node-id>"]
disk_bytes = 4294967296
```

Restart the authority, then submit from its owner socket. The operation key
prefix opts this job into paid capacity. Keep the full key on retry.

```sh
fabric managed create --snapshot "$SNAPSHOT" --goal "$GOAL" --harness codex \
  --operation-key "capsule-overflow-v1:$RUN" --recovery restart_from_acknowledged
```

The authority first tries ordinary runners. If none qualify or all qualifying
runners are at their grant limit, it reserves the first free configured primary.
The list bounds the number of initial overflow leases. A busy pool leaves the
job queued and checks again for steady capacity. Once a lease is reserved,
the authority waits for that identity and checks its live placement facts.
The configured disk size only limits which jobs may request a VM.

Only unpinned Codex jobs from snapshots with acknowledged recovery, no
platform constraint, no secret references and no export exceptions qualify.
Ordinary keys and remote facade requests never opt into overflow. The operator
must approve the snapshot for these workers. A granted job can recover on its
paired replacement only after verified release of the primary. An expired
request does not get a fresh TTL. Keep routes configured until all their
leases drain. Cordoned primaries stay out of the provisioning list.

A missing heartbeat or a superseded grant still occupies the slot. After the
actuator confirms that the VM stopped, the authority records the exact job,
attempt, grant operation and runner in journal version 8 before closing the
lease. That stop survives an authority restart. It frees no other grant and
cannot restore the old worker's write access. The route is available again
once both leases close. Older releases without matching evidence stay charged.
