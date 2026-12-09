# Burst to a Capsule Vercel worker

Configure an authority with a preapproved primary and replacement worker identity for each burst route. Use a separate steady runner for ordinary jobs. Give each burst identity one runner slot in the authority's existing `authority.toml` and pair it with its reserved loopback port. Keep the authority and its checkpoint store outside the Vercel worker VMs.

In the authority state directory, create an owner-controlled `capsule-pool.toml`:

```toml
command = ["/absolute/path/to/node", "/absolute/path/to/scripts/capsule_vercel_worker.mjs", "/absolute/path/to/vercel-workers.json"]
ttl_ms = 600000
checkpoint_before_expiry_ms = 60000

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

The runtime holds the stable request timestamp, operation key and TTL on disk. Capsule checks provider ownership before any release. A lost response leaves the reservation occupied until reconciling the same operation proves its status. When the authority has no remaining claim for a lease, it requests drain by closing the actuator's stdin. Subsequent jobs can reuse the slot after the actuator confirms absence. The provider TTL bounds VM life if the authority or actuator stops permanently.

Use new, dedicated identities when configuring a route. Remote facade clients cannot opt into this route. The owner socket is the administrative boundary for submitting this workflow.
