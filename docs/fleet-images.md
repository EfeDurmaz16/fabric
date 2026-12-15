# Build a pinned Fabric worker image

Use `scripts/fleet_image.py` to check local releases and prepare a Docker context
for the [Vercel worker](../scripts/capsule_vercel_worker.md). The script needs
Python 3.9+ on macOS or Linux. It never starts a worker, contacts a registry,
installs tools or pushes an image.

The CLI embeds this recipe. After pinning the inputs below, use the first
command to preview the fingerprint, then the second to write a new directory.

```sh
fabric init --image-spec worker.json --json
fabric init --image-spec worker.json --image-output worker-context
```

This mode requires Python 3 and works before you initialize the local node.
Run `fabric init` separately for a local fleet.

## Pin the inputs

Verify release signatures or published checksums before using the files. Use a
trusted, credential-free base and toolchain. A matching hash proves which bytes
you selected. It cannot prove that those bytes are safe.

1. Keep the Linux Fabric executable and any additional standalone ELF tools in
   a release directory. Record the SHA-256 of each executable in lowercase hex.
2. Unpack the official Linux Codex package into `codex-package/`. Use the
   [layout from Codex 0.172.0](https://github.com/openai/codex/blob/rust-v0.172.0/scripts/codex_package/layout.py).
   The builder reads only `codex-package.json`, the three binaries under
   `bin/`, `codex-path/rg` and `codex-resources/bwrap`. All six are required.
3. Calculate the bundle pin after verifying the archive. This command hashes
   the sorted map of file paths to SHA-256 digests, encoded as compact JSON.

```sh
python3 scripts/fleet_image.py --codex-sha256 /releases/codex-package
```

Save this example as `/releases/worker.json`, replacing the bracketed values.
Paths resolve relative to the JSON file. Omit `bun` if unused. Add more tools
as named entries and ensure the base supplies their shared libraries.

```json
{
  "platform": "linux/amd64",
  "tools": {
    "fabric-worker": {"path": "fabric", "sha256": "<fabric executable hash>"},
    "codex": {"path": "codex-package", "sha256": "<bundle pin>"},
    "bun": {"path": "bun", "sha256": "<bun executable hash>"}
  }
}
```

The platform defaults to `linux/amd64`. For `linux/arm64`, supply matching
binaries and change the Docker build platform too. The default Node 24 Bookworm
base uses the digest in [the Daytona recipe](../scripts/daytona_snapshot.mjs).
An optional `base` field accepts a digest-pinned replacement. Provide a shell,
coreutils, setpriv, Git and Node on the image. The worker runs as UID and GID
1000 in a writable `/vercel/sandbox`. Keep node keys, job state, credentials,
model configuration and operator JSON on the authority.

## Check, build and test

```sh
python3 -B scripts/fleet_image_test.py
python3 scripts/fleet_image.py /releases/worker.json
build_root="$(mktemp -d)"
python3 scripts/fleet_image.py /releases/worker.json --output "$build_root/context"
docker build --platform linux/amd64 --network none --pull=false \
  -t fabric-worker:local "$build_root/context"
docker run --rm --network none --cap-drop ALL --security-opt no-new-privileges \
  fabric-worker:local sh -ec 'test "$(id -u)" = 1000 && test -w . && fabric-worker --version && codex --version'
```

The first invocation checks inputs and prints a JSON report. Adding `--output`
requires a new directory under an existing parent. It writes the checked files,
an allowlist and a [Dockerfile](https://docs.docker.com/reference/dockerfile/).
Build from this directory only. Build steps run without networking. Docker may
still need registry access to resolve the base. The build rechecks every copied
file and runs version probes as the worker user. Test job-specific tools with
your own workload before admitting a new image to a pool.

## Connect the image to the worker

The report's `fingerprint` is a cache key over the platform, recipe (including
the pinned base), schema and all tool digests. Changing a helper invalidates it.
Changing the checkout directory, file timestamps or JSON key order preserves
it. Docker can attach its own metadata during an image build.

Use the **published manifest digest** for the worker's `image` field, in the
form `repository@sha256:<hex>`. Never substitute the recipe fingerprint. Wait
for [Vercel image readiness](https://vercel.com/docs/sandbox/concepts/images).
Set `preinstalledFabric`, `sha256` and `codex.executable` from the report.
Retain the existing `codex.model` and set `linuxBinary` to the absolute path
of the matching local Fabric release. The actuator checks the installed Fabric
binary again during lease setup.
