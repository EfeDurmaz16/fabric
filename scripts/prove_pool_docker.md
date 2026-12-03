# Verify a Docker pool locally

Use Node 22.13 or newer, Python 3, an accessible local Docker Engine and a locally cached BusyBox image with a repository digest. Build the Capsule checkout at commit `52568dd77d1ff282ff2b5c3687a6568bae11f5c6` from [Capsule PR 375](https://github.com/EfeDurmaz16/capsule/pull/375) with `pnpm install --frozen-lockfile` and `pnpm --filter @capsule-sdk/docker... run build` in the Capsule root. From the Fabric root run

```sh
node scripts/prove_pool_docker.mjs /path/to/capsule/packages/docker/dist/index.js 'busybox@sha256:<cached-manifest-digest>'
```

The script runs the Python controller and Capsule dispatches in separate processes. It persists the original create request, discards the first successful provider reply and replays the request. An independent Docker exec challenge proves that the recovered worker can run commands before the controller records an idle slot. A fixture job returns 42, the controller requests a drain and Capsule verifies deletion. Docker uses pull policy never and network mode none. Inspect the printed temporary directory for both SQLite journals and the immutable request.

The fixture supplies trusted single-host observations and synchronously assigns one job after its probe. Fabric daemon enrollment, distributed leases, HA and autonomous TTL scheduling require separate verification.
