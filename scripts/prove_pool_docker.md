# Verify a Docker pool locally

Use Node 22.13 or newer, Python 3, an accessible local Docker Engine and a locally cached BusyBox image with a repository digest. Build the Capsule checkout at commit `52568dd77d1ff282ff2b5c3687a6568bae11f5c6` from [Capsule PR 375](https://github.com/EfeDurmaz16/capsule/pull/375) with `pnpm install --frozen-lockfile` and `pnpm --filter @capsule-sdk/docker... run build` in the Capsule root. From the Fabric root run

```sh
node scripts/prove_pool_docker.mjs /path/to/capsule/packages/docker/dist/index.js 'busybox@sha256:<cached-manifest-digest>'
```

The script runs the Python controller and Capsule dispatches in separate processes. It persists the original create request, discards the first successful provider reply and replays the request. An independent Docker exec challenge proves that the recovered worker can run commands before the controller records an idle slot. A fixture job returns 42, the controller requests a drain and Capsule verifies deletion. Docker uses pull policy never and network mode none. Inspect the printed temporary directory for both SQLite journals and the immutable request.

The fixture supplies trusted single-host observations and synchronously assigns one job after its probe. Fabric daemon enrollment, distributed leases, HA and autonomous TTL scheduling require separate verification.

## Run the local dispatcher across restarts

Use the same prerequisites and an isolated, private state directory on a local filesystem. A configuration for `scripts/run_pool_docker.mjs` is:

```json
{
  "pool": "example-linux",
  "sdk": "/path/to/capsule/packages/docker/dist/index.js",
  "image": "busybox@sha256:<cached-manifest-digest>",
  "stateDirectory": "/path/to/private/pool-state",
  "snapshot": "/path/to/private/authority-snapshot.json",
  "ttlMs": 120000,
  "pollMs": 1000
}
```

Start it with `node scripts/run_pool_docker.mjs CONFIG.json`. Use `--once` to dispatch a single revision under an existing supervisor. Either mode reopens the same durable journals after a process restart. One dispatcher holds the local state lock. The controller persists the original name, key, and expiry before it calls Capsule. Capsule creates a local worker with networking disabled and won't pull an image. Each poll reports JSON outcomes on stdout.

The snapshot producer must own the Fabric queue observations, publish snapshots atomically, and use monotonically increasing revisions. The snapshot schema is defined by `reconcile_pool.py` and illustrated in `test_pool_dispatcher.mjs`. Only the authority may report a Fabric worker as enrolled in `workers`. The dispatcher's `ready_for_enrollment` is a container identity and successful Docker exec probe. It confers no Fabric identity or permission to take a job.

When the outbox requests a drain, the dispatcher emits `awaiting_cordon` and waits. The authority must stop new claims and verify there are no active claims before acknowledging the drain with `state: "draining"` and `active_claims: 0`. Keep that worker cordoned until provider absence is confirmed. Only then may an authority snapshot add the key to `verified_absent`. Unknown resources occupy their reserved capacity. Review `unresolved` outcomes, including an expired lease that never enrolled. The native Fabric enrollment and cordon publisher are separate from this dispatcher.

Run the default controller checks or opt into the actual Docker proof with an existing image:

```sh
node --test scripts/test_pool_dispatcher.mjs
CAPSULE_DOCKER_ENTRY=/path/to/capsule/packages/docker/dist/index.js \
CAPSULE_DOCKER_IMAGE=busybox@sha256:<cached-manifest-digest> \
node --test scripts/test_pool_dispatcher.mjs
```

The Docker test terminates the controller after the provider accepts create, before the controller records the reply. A new controller must identify the same container, probe it, and preserve it while busy. After the authority cordons it, the dispatcher verifies deletion. The test also checks that an incompatible job creates no worker.
