# Install the fleet preview

The preview includes the Fabric CLI and its matching dashboard. Both run
without a Fabric or Capsule checkout. You need Git and a signed-in Codex
for local jobs. You can skip Capsule and Vercel setup. Keep the pair
together in a directory only you can write.

## Choose a build

Open [Fleet preview](https://github.com/EfeDurmaz16/fabric/actions/workflows/fleet-preview.yml)
and choose a successful **main** run at a commit you trust. Download its
artifact for your host and unzip it in an empty directory. The run page
shows the commit. Ignore the test fixtures. These temporary Actions builds
are unsigned and have no release attestation. The checksum detects damage
during transfer. Do not install artifacts from an untrusted PR.

| Host | Artifact |
| --- | --- |
| Apple silicon | `fabric-fleet-aarch64-apple-darwin` |
| Intel Mac | `fabric-fleet-x86_64-apple-darwin` |
| Linux x86_64, glibc 2.35 or later | `fabric-fleet-x86_64-unknown-linux-gnu` |

From the directory containing the archive and checksum, set `name` from
the table and `revision` to the full 40-character commit ID from the run.
The following creates a new directory for each install.

```sh
name=fabric-fleet-aarch64-apple-darwin
revision=REPLACE_WITH_COMMIT_ID
mkdir -p "$HOME/.local" &&
  dest=$(mktemp -d "$HOME/.local/fleet.XXXXXXXX") &&
  shasum -a 256 -c "$name.tar.gz.sha256" &&
  tar -xzf "$name.tar.gz" -C "$dest" &&
  test "$(cat "$dest/$name/REVISION")" = "$revision" &&
  export PATH="$dest/$name:$PATH" &&
  command -v fabric
```

Continue only if the printed path points inside the new directory. Add
that directory to your shell's PATH to keep using this preview. The CLI
version alone cannot distinguish different preview commits. On macOS,
see [Gatekeeper](start/install.md#download-a-release) for browser downloads.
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
home separate from the node above. The shipped scripts do not include
cloud credentials or the Capsule SDK.

## Reproduce the install test

From a clean Fabric checkout with the pinned CLI toolchain, Rust 1.100.1
for the dashboard and Bun 1.3.14, run the following with Python 3 and Git.

```sh
out=$(mktemp -d)
DASHBOARD_TOOLCHAIN=1.100.1 scripts/package-fleet.sh "$out"
scripts/test-fleet-install.sh "$out"/*.tar.gz "$(git rev-parse HEAD)"
```

The workflow repeats the install on a separate runner with only the
archive, checksum and test fixtures. It checks the commit ID and launches
`fabric dashboard` from a fresh Git project with an isolated home. It
signs into the local HTTP API and runs two jobs. It verifies each edit
separately, rejects a failing pair without touching the project, then
applies the pair after a passing check. It runs once without cloud settings
and again with a fixture route for automatic placement previews. The jobs
stay local. Scripted Codex replaces inference. This test does not contact a
provider, verify a Codex account or exercise a live browser.
