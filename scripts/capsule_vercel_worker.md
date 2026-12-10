# Vercel worker startup and recovery

The Fabric authority invokes `capsule_vercel_worker.mjs` for a Capsule lease. Keep the operator configuration and the lease state outside the worker image.

## Preinstall the worker binaries

Build an image for the Linux architecture used by the pool. Install the pinned Fabric release at `/usr/local/bin/fabric-worker` and the matching Codex release with its Linux helpers. Use a non-root user with a writable `/vercel/sandbox`. Pin the image digest in the worker JSON and set `preinstalledFabric` to the Fabric binary's absolute path. Set `codex.executable` to the absolute Codex executable path. Keep the verified local Fabric release referenced by `linuxBinary` and `sha256` so the actuator can cross-check the image binary.

The actuator still configures the firewall and uploads only the files that are specific to the lease. Never put a node key, project credentials, or a job checkpoint in the image.

## Wake on a Vercel stop event

Set `verified_provider_stop = true` in the authority's Capsule pool and set `stopInbox` in the worker JSON to an absolute path for a directory owned by the actuator user with mode `0700`. Subscribe the operator's HTTPS endpoint to `sandbox.session.stopped` for the worker project. Route only `POST /sandbox-stop` to the following loopback receiver.

```sh
node scripts/capsule_vercel_stop_webhook.mjs INBOX PORT TEAM_ID PROJECT_ID SECRET_FILE
```

Store the webhook signing secret in a file with mode `0600`. The receiver verifies the signature and scopes the hint to the exact team, project, sandbox name, and sandbox session. The worker still verifies the Capsule lease and independent Vercel absence before it reports a provider stop. Polling remains available if the event fails to arrive. Rotate old inbox entries after their leases are gone.

## Route to a connected spare

In `capsule-pool.toml`, list an existing route's replacement node ID in `prewarmed_replacements` before the `[routes]` table. Provision and pair that worker separately before the failure. The authority checks the old lease release and the spare's capacity, then grants from the acknowledged checkpoint. Ordinary jobs cannot select the reserved spare. If the spare is offline the route waits for it. The operator owns spare provisioning, replacement and cleanup.

See the [live two-job recovery timings](../docs/evidence/vercel-worker-recovery/README.md) for cold and prewarmed worker measurements.
