# Releases

A release is a git tag `v<version>` on a commit on `main`; the `plan` job refuses a tag anywhere else, and the tap checks again before it takes a formula. The tag starts `.github/workflows/release.yml`, which builds, checks and publishes everything below. Nothing is published by hand, and nothing in the workflow uses a secret other than the repository's own `GITHUB_TOKEN`.

## What a release contains

| Asset | What it is |
|---|---|
| `fabric-aarch64-apple-darwin.tar.gz` | macOS on Apple silicon |
| `fabric-x86_64-apple-darwin.tar.gz` | macOS on Intel |
| `fabric-x86_64-unknown-linux-gnu.tar.gz` | Linux on x86_64, built on Ubuntu 22.04, so it needs glibc 2.35 or newer |
| `fabric-sync-<target>.tar.gz` | The same three targets for `fabric-sync` ([sync alone](guides/sync-alone.md)) |
| `fabric-fleet-<target>.zip` | [CLI, dashboard and Capsule](fleet-install.md) plus installer and inner archive checksum for each host |
| `*.tar.gz.sha256`, `sha256.sum` | Individual tarball digests and a combined list including the three ZIPs |
| `fabric.cdx.xml`, `fabric-sync.cdx.xml` | A CycloneDX SBOM of each shipped crate's dependency tree, made by `cargo-cyclonedx` from `Cargo.lock` |
| `fabric-node.rb` | The Homebrew formula: a url and a sha256 for each archive. It is not `fabric.rb` because homebrew-core has a `fabric` formula (the Python SSH tool), and two formulae with one name cannot both be installed; the binary is still `fabric` |
| `fabric-sync.rb` | The Homebrew formula of `fabric-sync`, named for its binary |
| `source.tar.gz` | The source at the tag |

Each standalone binary archive holds one binary, `fabric` or `fabric-sync`, with `README.md` and `LICENSE`. The test doubles that `crates/fabric` also builds are not shipped.

Linux is gnu, not musl: musl's allocator is measurably slower for a daemon that hashes and copies snapshots, and the time budget is measured on gnu.

## What is signed and what is attested

Nothing is signed. There is no Apple Developer ID, so the macOS binaries are not code signed or notarized; on Apple silicon they carry only the ad hoc signature the linker adds, which lets them run but says nothing about who built them. Gatekeeper and the one command that clears a browser's quarantine are in the [installation guide](start/install.md#download-a-release).

What is attested is provenance. Each archive a tag builds gets a GitHub artifact attestation; pull request builds are not attested, so nothing unpublished verifies as a release. The attestation is a SLSA build provenance statement, signed through Sigstore with a short-lived certificate for this repository's `release.yml` run, and logged in the public Rekor transparency log. It ties the archive's sha256 to the commit, the tag and the workflow that built it. Check one with the GitHub CLI:

```sh
gh attestation verify fabric-aarch64-apple-darwin.tar.gz -R EfeDurmaz16/fabric \
  --signer-workflow EfeDurmaz16/fabric/.github/workflows/release.yml \
  --source-ref refs/tags/v0.3.0
```

The attestation proves where the archive was built. The two crate SBOMs cover the standalone binaries only. The fleet ZIP also contains the dashboard, a Linux guest and the pinned Capsule runtime.

## How a release is cut

1. Check `version` in `[workspace.package]` in `Cargo.toml`. Bump the workspace version in a PR, refresh `Cargo.lock` and update the versioned examples in `docs/cli-contract.md`, `docs/start/install.md` and this guide. Merge the PR after its checks pass, including the `Release` workflow that builds and tests every archive.
2. Fetch `main` and tag the exact commit on `origin/main` that was approved for release. Replace `MERGE_COMMIT_SHA` with that commit's SHA:

   ```sh
   git fetch origin main
   git tag v0.3.0 MERGE_COMMIT_SHA
   git push origin refs/tags/v0.3.0
   ```

3. The workflow runs `plan`, builds the archives of both apps on one runner per target (`macos-15`, `macos-15-intel`, `ubuntu-22.04`) and attests them, builds the formulae, the checksums and the SBOMs, then runs `release-smoke.yml`: each archive is downloaded to a clean runner that did not build it and `scripts/release-smoke.sh` runs the checksum, `--version`, the CLI contract, then for `fabric` the commands against a node it starts and for `fabric-sync` a push and a pull through a directory, and on macOS the quarantine behaviour. In parallel, `fleet-preview.yml` builds and tests the fleet installer on each target. The `fleet-archives` job packages the three tested bundles and attests the ZIPs on tags. Only when every smoke passes does `host` create the GitHub Release with every asset. A version with a suffix, such as `v0.3.0-rc.1`, is published as a prerelease.
4. Once the release is published, the GitHub archives are ready to install. Homebrew also needs the [tap setup](https://github.com/EfeDurmaz16/fabric/tree/main/packaging/homebrew-tap). After setup, the tap workflow checks the release checksums and attestations before updating the tap. A separate job installs both formulae on a clean Mac. The workflow runs hourly and can be run manually.

## Changing the pipeline

`dist-workspace.toml` is the configuration. `release.yml` is what [cargo-dist](https://axodotdev.github.io/cargo-dist/) 0.34.0 generates from it, with `scripts/release-workflow.patch` applied: the hand edits dist cannot express. The patch installs dist and `cargo-cyclonedx` with `scripts/install-release-tool.sh`, which downloads a pinned version and checks its sha256 before anything runs, instead of piping an installer to a shell. After editing the configuration, run `scripts/release-workflow.sh`; never edit `release.yml` alone, because the `plan` job runs `scripts/release-workflow.sh --check` and fails when the file is not dist's output plus the patch. To move to a new dist version, change `cargo-dist-version` and the pins in `scripts/install-release-tool.sh` together. `dist plan` shows what a tag would publish, and `dist build --artifacts=local --target=<host target>` followed by `scripts/release-smoke.sh target/distrib <host target> fabric` (and `fabric-sync`) runs the build and the smoke on your machine.

The tap's files are in `packaging/homebrew-tap`; its README says how the formula gets there and why the tap pulls instead of the release pushing. The release pipeline reads each name from these places, so renaming one is one commit across them:

- `name` and the `[[bin]]` in `crates/fabric/Cargo.toml` or `crates/fabric-sync/Cargo.toml`, and its `[package.metadata.dist.binaries]` table, which lists the one shipped binary per target so the test doubles stay out of the archive. The archive names follow the crate name, and `release-smoke.yml` passes every `app_name` of the plan to the smoke script, which picks the `fabric-sync` checks by that name.
- `formula` in the same crate's `[package.metadata.dist]`, then `scripts/release-workflow.sh`.
- `FORMULAS` at the top of the tap's `update-formula.yml`.
- `scripts/docs/names.env`, which the docs site reads.
- The install commands in `README.md`, `docs/start/install.md` and the tap's `TAP.md`.

The binary's own names, such as `FABRIC_HOME`, are in the code and change with it, not with the pipeline.

## SDK registry releases

The `SDK release` workflow prepares both client packages and tests them together
against the HTTPS gateway. Start it from the Actions tab, select one registry
and enter that SDK's exact manifest version. Leave `publish` unchecked to build
only. Download the run's `sdk-packages` artifact to inspect the npm tarball in
`npm/` and the Python wheel and sdist in `pypi/`.

Before enabling publication, restrict the GitHub environments `npm` and
`pypi` to the main branch and configure the required release reviewers.
For each registry, grant the matching environment and workflow filename
`sdk-release.yml` in `EfeDurmaz16/fabric` permission to publish:

- **npm.** Verify control of the `@fabric-jobs` scope. npm requires a package to
  exist before it can trust a workflow. For the first version, the scope owner
  can run an artifact-only build on main and publish that exact tarball with
  interactive 2FA using `npm publish ./npm/fabric-jobs-client-<version>.tgz --access public --ignore-scripts`.
  For a prerelease, add `--tag next`. This manual bootstrap has no CI provenance. Configure the GitHub Actions
  trusted publisher on the resulting package for subsequent releases.
  [npm trust prerequisites](https://docs.npmjs.com/cli/commands/npm-trust/)
- **PyPI.** Configure a pending trusted publisher for `fabric-jobs` under
  the publishing account before the first release. Its first successful use
  creates the project. [PyPI first publication](https://docs.pypi.org/trusted-publishers/creating-a-project-through-oidc/)

When the registry is configured, dispatch from main with `publish` checked.
The selected upload job uses its environment's OIDC identity and the archives
tested in that run. npm prereleases receive the `next` tag and stable versions
receive `latest`. Each dispatch targets one registry, so the other can be
released independently. If an upload is interrupted, compare the registry
digests with the downloaded artifacts before retrying. Preserve an existing
version and its contents. For a partial PyPI upload, recover the missing file
from the same verified artifacts.

Verify the released version in a fresh Node project with
`npm install @fabric-jobs/client@<version>` or a fresh virtual environment with
`python -m pip install fabric-jobs==<version>`. Use the installed client to
inspect a job at a compatible gateway. See the
[first-job walkthrough](https://github.com/EfeDurmaz16/fabric/blob/3c7c776d/examples/first-https-job/README.md)
for an operator setup.
