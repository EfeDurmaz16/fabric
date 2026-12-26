# Install Fabric with the dashboard and Capsule

One download includes the CLI, dashboard, a matching Linux x86_64 guest,
the pinned Capsule bridge and its Sandbox SDK. No checkout or package
manager is needed. Local jobs need Git and a signed-in Codex. Cloud jobs
also require Node 22.19 or newer and a separate approval.

## Install a release

Pick the ZIP for your host from [GitHub Releases](https://github.com/EfeDurmaz16/fabric/releases).
For the dashboard alone, releases after 0.5.0 need no bundle: the [normal
install](start/install.md) includes it. The 0.5.0 CLI archives and Homebrew
formula do not.

| Host | ZIP |
| --- | --- |
| Apple silicon | `fabric-fleet-aarch64-apple-darwin.zip` |
| Intel Mac | `fabric-fleet-x86_64-apple-darwin.zip` |
| Linux x86_64, glibc 2.35 or later | `fabric-fleet-x86_64-unknown-linux-gnu.zip` |

Run this in an empty directory with the GitHub CLI. The commands select
your host and verify provenance before extracting anything. The installer
checks the archive digest, both Fabric revisions and the Linux executable
digest.

```sh
install_fabric() (
  repo=EfeDurmaz16/fabric
  tag=v0.5.0
  case "$(uname -s)-$(uname -m)" in
    Darwin-arm64)   host=aarch64-apple-darwin ;;
    Darwin-x86_64)  host=x86_64-apple-darwin ;;
    Linux-x86_64)   host=x86_64-unknown-linux-gnu ;;
    *) echo "Unsupported host" >&2; exit 1 ;;
  esac
  file=fabric-fleet-$host.zip
  gh release download "$tag" -R "$repo" -p "$file" >&2 || exit 1
  revision=$(gh api "repos/$repo/commits/$tag" --jq '.sha') || exit 1
  gh attestation verify "$file" -R "$repo" \
    --signer-workflow "$repo/.github/workflows/release.yml" \
    --source-ref "refs/tags/$tag" --source-digest "$revision" >&2 || exit 1
  unzip -q "$file" || exit 1
  sh install-fleet.sh "$revision"
)
dest=$(install_fabric) && export PATH="$dest:$PATH"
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

[Plan and review local jobs](fleet-console.md) first. Agent jobs can incur
model charges. To [prepare a Capsule route](fleet-readiness.md), use a new
home separate from the node above. The bundle includes no credentials.

## Try an unreleased build

Choose a trusted main run in [Fleet preview](https://github.com/EfeDurmaz16/fabric/actions/workflows/fleet-preview.yml).
Download the matching artifact named like the ZIP above without the
`.zip` suffix and unzip it in an empty directory. Run
`dest=$(sh install-fleet.sh REPLACE_WITH_COMMIT_ID) && export PATH="$dest:$PATH"`
with the full commit SHA from that run. These temporary artifacts lack
release attestations. Do not install artifacts from an untrusted PR.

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
