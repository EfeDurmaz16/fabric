# Vercel worker startup and recovery

The Fabric authority invokes `capsule_vercel_worker.mjs` for a Capsule lease. Keep the operator configuration and the lease state outside the worker image.

## Compute and inference credentials

Set credentials on the authority process. Keep them out of worker JSON, command arguments, images and bootstrap uploads. Select exactly one compute source.

| Compute source | Authority input | Direct Codex inference |
| --- | --- | --- |
| [CI federation](https://vercel.com/docs/cli/oidc) | Absolute `CAPSULE_VERCEL_OIDC_TOKEN_FILE`, optional `CAPSULE_VERCEL_OIDC_POLICY_ID` | Requires a separate [AI Gateway key](https://vercel.com/docs/ai-gateway/authentication-and-byok) in `AI_GATEWAY_API_KEY` |
| [Project OIDC](https://vercel.com/docs/oidc/reference) | `VERCEL_OIDC_TOKEN` | Set `AI_GATEWAY_API_KEY` for separate billing credentials. Omitting the key retains the legacy project-token route. |

For CI, scope the Vercel CLI policy to the selected project, workload, issuer, audience and required Sandbox permissions. The workload issuer must atomically replace the owner-only regular file with a fresh compact ID token before expiry. The actuator rejects symlinks, extra hard links, expired assertions and changes of issuer or audience during rotation. Set `CAPSULE_VERCEL_OIDC_AUDIENCE` to pin the expected string even on the first read. Otherwise the first CI audience is pinned for the process. Vercel authenticates the assertion and checks policy at exchange. Local checks alone do not authorize a workload.

Use a Capsule bridge exporting `createVercelOidcProvider`, `vercelConnector` and `vercelWorkerPool`. The pool and SDK handles share a renewable provider. A failed exchange cannot switch to a static token. Keep rotating the assertion through release and the independent absence check. A project JWT instead must match the configured team, project, environment and audience (default `https://vercel.com/<owner>`) and outlive the lease by more than a minute.

The direct gateway accepts a single key of 16 to 512 letters, digits, underscores or hyphens. Missing or malformed required credentials block creation locally. Key validity and budget still depend on the gateway. The firewall injects the model credential only on the allowed model routes. Restarting a lease cannot silently switch the credential mode. A direct drain needs only compute access. Compute-only workers need no model key. For a private gateway, keep the pinned per-worker bearer file described below available through drain. Its upstream credential stays with the gateway process.

## Preinstall the worker binaries

Build an image for the Linux architecture used by the pool. Install the pinned Fabric release at `/usr/local/bin/fabric-worker` and the matching Codex release with its Linux helpers. Use a non-root user with a writable `/vercel/sandbox`. Pin the image digest in the worker JSON and set `preinstalledFabric` to the Fabric binary's absolute path. Set `codex.executable` to the absolute Codex executable path. Keep the verified local Fabric release referenced by `linuxBinary` and `sha256` so the actuator can cross-check the image binary.

The actuator still configures the firewall and uploads only the files that are specific to the lease. Never put a node key, project credentials, or a job checkpoint in the image.

## Wake on a Vercel stop event

Set `verified_provider_stop = true` in the authority's Capsule pool and set `stopInbox` in the worker JSON to an absolute path for a directory owned by the actuator user with mode `0700`. Subscribe the operator's HTTPS endpoint to `sandbox.session.stopped` for the worker project. Route only `POST /sandbox-stop` to the following loopback receiver.

```sh
node scripts/capsule_vercel_stop_webhook.mjs INBOX PORT TEAM_ID PROJECT_ID SECRET_FILE
```

Store the webhook signing secret in a file with mode `0600`. The receiver verifies the signature and scopes the hint to the exact team, project, sandbox name, and sandbox session. The worker still verifies the Capsule lease and independent Vercel absence before it reports a provider stop. Polling remains available if the event fails to arrive. Rotate old inbox entries after their leases are gone.

## Optional stop verification cadence

With `verified_provider_stop = true`, set `FABRIC_CAPSULE_STOP_CADENCE=1` in the authority's environment to enable an opt-in stop verification watch. An established relay closing, a matching signed webhook, or a provider read that shows the exact session stopping can wake the watch. A watch admits at most 22 observations under its local per-account budget. An observation can make two provider requests and has at most 1,200 ms across them, subject to the remaining watch and lease times. After two consecutive observation deadlines it makes one immediate ordinary verification read, then returns to the original polling interval if the worker is still pending. Healthy workers and exhausted watches retain that interval.

The watch does not certify a stop on relay closure, webhook delivery, or a pending provider state. The actuator still requires Capsule's owned lease release and a fresh independent provider 404 before reporting exit 42. A stop observation can only speed up when these existing checks run. The process emits `stop_cadence_begin`, `stop_cadence_read` and `stop_cadence_end` measurements without credentials.

## Route to a paired spare

In `capsule-pool.toml`, list an existing route's replacement node ID in `prewarmed_replacements` before the `[routes]` table. Provision and pair that worker separately before the failure. The authority checks the old lease release and the spare's capacity, then grants from the acknowledged checkpoint. Ordinary jobs cannot select the reserved spare. On failover, the authority reuses the spare's session or dials its paired address within the placement probe deadline. For an inbound only worker with no dialable address, the route waits for it to reconnect. The optional model fence before provider stop still requires a connected spare. The operator owns spare provisioning, replacement and cleanup.

See the [live two-job recovery timings](../docs/evidence/vercel-worker-recovery/README.md) for cold and prewarmed worker measurements.

## Experimental model admission before stop

Keep `verified_provider_stop = true`. Set `model_gate = true` for a strict
control arm that routes model requests through the gate while still requiring
provider stop. Enable `prestop_model_fence = true` only for a dedicated
isolated test pool with an already paired spare and a replayable Codex job.
Set `FABRIC_CAPSULE_MODEL_GATE_RELAY_WAKE=1` to let the managed actuator
request the idle fence when its SDK relay closes. The authority verifies
that the exact primary Fabric session is disconnected and that the lease
has a matching restricted-egress attestation before it considers the fence.

Run the gateway next to the authority, using the owner-only
`model-gate.sock`. Only its HTTPS model routes belong on the public ingress.
Worker configuration uses `codex.gatewayOrigin` for that origin and a
different `workers.<node>.codexGatewayBearerFile` for each VM. Use a pinned
image with Codex preinstalled. The worker starts with deny-all egress and is
then allowed to use only the configured model gateway and its Fabric relay
when that relay is required. The gateway receives worker capabilities and
holds the upstream credential on the authority host.

An idle fence closes model admission and rejects old Fabric writes in the
same journal commit. A reserved request with an uncertain outcome blocks
the early path. Provider release remains independent of that decision and
continues to control the charge for the old VM. A completed model call that
is replayed from an earlier checkpoint can still incur a second charge.
