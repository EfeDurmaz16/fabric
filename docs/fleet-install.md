# Install the fleet preview

One download includes the CLI, dashboard, a matching Linux x86_64 guest,
the pinned Capsule bridge and its Sandbox SDK. No checkout or package
manager is needed. Local jobs need Git and a signed-in Codex. Cloud jobs
also require Node 22.19 or newer and a separate approval.

## Choose a build

Open [Fleet preview](https://github.com/EfeDurmaz16/fabric/actions/workflows/fleet-preview.yml)
and choose a successful **main** run at a commit you trust. Download its
artifact for your host and unzip it in an empty directory. The run page
shows the commit. Ignore intermediate artifacts named `native-pair-*`, `fleet-runtime` and `fleet-test-fixtures`. These temporary Actions builds
are unsigned and have no release attestation. The checksum detects damage
during transfer. Do not install artifacts from an untrusted PR.

| Host | Artifact |
| --- | --- |
| Apple silicon | `fabric-fleet-aarch64-apple-darwin` |
| Intel Mac | `fabric-fleet-x86_64-apple-darwin` |
| Linux x86_64, glibc 2.35 or later | `fabric-fleet-x86_64-unknown-linux-gnu` |

From the unzipped directory, replace the placeholder with the full
40-character commit ID from the trusted run. The installer checks the
archive against the digest embedded at build time, checks both revisions
and the Linux executable digest, then prints a new private directory.
It does not edit your shell configuration or start any services.

```sh
dest=$(sh install-fleet.sh REPLACE_WITH_COMMIT_ID) && export PATH="$dest:$PATH"
```

To check the installed pair without signing in, run the following with
Node 22.19 or newer. The [workspace check](fluid-sprint.md#verify-both-builds-without-a-cloud-account)
uses temporary local drives and does not start the daemon.

```sh
node "$dest/fleet-workspace-smoke.mjs"
```


Run `command -v fabric` to check that your shell finds this installation.
Add that directory to your PATH to keep using it. Keep all files together.
The installer and checksum share the artifact's trust boundary. Never run
either from an untrusted source. On macOS, see
[Gatekeeper](start/install.md#download-a-release) for browser downloads.
Check both executables if macOS blocks them.

## Open a project

Start in the root of a trusted Git project with at least one commit. Use
a fresh Fabric home when trying a preview alongside an existing node. Keep
the printed path for future terminals. Signing in to Codex is separate.

```sh
export FABRIC_HOME="$(mktemp -d "$HOME/.fleet.XXXXXXXX")"
echo "$FABRIC_HOME"
codex login status
fabric init
fabric doctor
fabric dashboard
```

Open the private link once in a local browser. Keep the terminal open.
The tab can run jobs and apply changes to this project. Never share the
link or forward the port. Ctrl+C stops the dashboard. The node keeps running.
To reconnect, reuse the installation directory and the same `FABRIC_HOME`.

[Plan and review local jobs](fleet-console.md) first. A preview can incur
model charges. To [prepare a Capsule route](fleet-readiness.md), use a new
home separate from the node above. The bundle includes no credentials.

## Reproduce the install test

For the full test use the Fleet preview workflow. Linux produces the guest
and builds the pinned Capsule runtime once. Each consumer runner assembles
its own host pair with that runtime, rejects mismatched commits and a
modified archive, imports the SDK offline and exercises the installed
dashboard. It uploads the final artifact only after the tests pass.

For a local preview without the cloud runtime, use a clean Fabric checkout
with the pinned CLI toolchain, Rust 1.100.1 for the dashboard, Bun 1.3.14,
Python 3 and Git.

```sh
out=$(mktemp -d)
DASHBOARD_TOOLCHAIN=1.100.1 scripts/package-fleet.sh "$out"
FLEET_LOCAL_ONLY=1 scripts/test-fleet-install.sh "$out"/*.tar.gz "$(git rev-parse HEAD)"
```

The local test checks the commit ID and launches
`fabric dashboard` from a fresh Git project with an isolated home. It
signs into the local HTTP API and runs two jobs. It verifies each edit
separately, rejects a failing pair without touching the project, then
applies the pair after a passing check. It runs once without cloud settings
and again with a fixture route for automatic placement previews. The jobs
stay local. Scripted Codex replaces inference. This test does not contact a
provider, verify a Codex account or exercise a live browser.
