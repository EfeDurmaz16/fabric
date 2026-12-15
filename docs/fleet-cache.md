# Prepare dependencies for independent jobs

Run the [provisioner](../scripts/fleet_cache.py) on a trusted macOS or Linux
worker before granting agents access to fresh workspaces. It installs once
per matching key and gives each job a writable copy of `node_modules`.
This is an opt-in worker setup step. It does not change placement,
[dependency carry](adr/0012-dependency-carry.md) or daemon install records.

## Try it with the Fabric SDK

From the repository root, use Python 3.9+, Node 22+ and Bun 1.3.14.
The first install can download public packages.

```sh
demo=$(mktemp -d)
for job in first second
do
  mkdir "$demo/$job"
  cp sdk/typescript/package.json sdk/typescript/bun.lock "$demo/$job"
  python3 -B scripts/fleet_cache.py "$demo/$job" \
    --scope fabric/sdk:trusted --cache "$demo/shared" || exit 1
  (cd "$demo/$job" && node_modules/.bin/tsc --version &&
    node -e 'console.log(require("zod").z.int().parse(42))') || exit 1
done
```

Expect the same `key` and `tree_sha256`, one install followed by zero, and
`42` in both jobs. `elapsed_ms` includes tool probes, lock wait, any install,
verification and copying. Large local trees can cost more to copy than to
reinstall. Measure the workload before enabling this on a worker.

For an offline npm example run `python3 -B scripts/fleet_cache_test.py -v`
with npm and Node installed. The test builds a local tarball and npm v3
lockfile, races two workspaces, changes one copy and removes access to
the tarball cache. A third job still runs the executable. Without npm,
the npm integration tests skip.

## Operating limits

- Use reviewed single-package projects with one text Bun v1 or npm v3
  lockfile and SHA512-pinned public registry packages. Workspaces, private
  registries, local dependencies, install scripts and project config are
  outside this mode. Use normal setup for graphs with optional dependencies
  or optional peers. Installers can silently skip a missing optional tarball
  even on a supported platform, so the helper rejects these graphs before
  looking up or publishing any entry.
- Keep the worker's absolute tool PATH and cache roots under operator
  control. Use a private local filesystem with file locking and atomic
  renames. Set `--scope` to a stable project and trust domain. The key
  includes this scope, both input digests, host platform, Node version and
  ABI, manager version, install policy and schema. A scope partitions keys.
  Use OS isolation to deny agents access to the worker store and other
  workspaces, including while provisioning. The cache owner can change
  files. Digests detect corruption and provide no authentication.
- Only the manifest and lock enter a temporary install with a fresh home,
  limited environment and disabled lifecycle scripts. A trusted separate
  download directory can be supplied with `--package-cache`. Keep that
  directory specific to the same trust domain. For npm, `--offline`
  requires all tarballs locally on a miss. Bun has no offline mode here.
- A per-key lock serializes producers. The published tree is read-only.
  Copies reject hard links, special files and sensitive filenames.
  Only relative `.bin` links to regular files inside the tree survive.
  Filename checks cannot identify secrets embedded in ordinary source.
  Keep credentials out of inputs and packages.
- The helper refuses existing `node_modules`, changed inputs and digest
  mismatches before publishing the copy. On corruption, stop provisioning,
  quarantine the damaged entry and retry in a clean workspace. Cache
  retention and cleanup of interrupted temporary directories are manual.
