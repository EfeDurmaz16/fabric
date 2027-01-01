# Releases

A release is a git tag `v<version>` on a commit on `main`; the `plan` job refuses a tag anywhere else, and the tap checks again before it takes a formula. The tag starts `.github/workflows/release.yml`, which builds, checks and publishes everything below. Nothing is published by hand, and nothing in the workflow uses a secret other than the repository's own `GITHUB_TOKEN`.

## What a release contains

| Asset | What it is |
|---|---|
| `fabric-aarch64-apple-darwin.tar.gz` | macOS on Apple silicon |
| `fabric-x86_64-apple-darwin.tar.gz` | macOS on Intel |
| `fabric-aarch64-unknown-linux-gnu.tar.gz` | Linux on arm64, built on Ubuntu 22.04, so it needs glibc 2.35 or newer. In releases after 0.5.0 |
| `fabric-x86_64-unknown-linux-gnu.tar.gz` | Linux on x86_64, built the same way |
| `fabric-sync-<target>.tar.gz` | The same targets for `fabric-sync` ([sync alone](guides/sync-alone.md)) |
| `fabric-fleet-<target>.zip` | [CLI, dashboard and Capsule](fleet-install.md) plus installer and inner archive checksum for macOS and Linux x86_64 |
| `*.tar.gz.sha256`, `sha256.sum` | Individual tarball digests and a combined list including the three ZIPs |
| `fabric.cdx.xml`, `fabric-sync.cdx.xml` | A CycloneDX SBOM of each shipped crate's dependency tree, made by `cargo-cyclonedx` from `Cargo.lock` |
| `fabric-node.rb` | The Homebrew formula: a url and a sha256 for each archive. It is not `fabric.rb` because homebrew-core has a `fabric` formula (the Python SSH tool), and two formulae with one name cannot both be installed; the binary is still `fabric` |
| `fabric-sync.rb` | The Homebrew formula of `fabric-sync`, named for its binary |
| `source.tar.gz` | The source at the tag |

Each standalone archive holds its binary, `fabric` or `fabric-sync`, with `README.md` and `LICENSE`. In releases after 0.5.0 a `fabric` archive also holds `fabric-dashboard`, the server `fabric dashboard` starts, and the licenses of its fonts. `install.sh` and the Homebrew formula put the two binaries side by side. The test doubles that `crates/fabric` also builds are not shipped.

Linux is gnu, not musl: musl's allocator is measurably slower for a daemon that hashes and copies snapshots, and the time budget is measured on gnu.

## What is signed and what is attested

Nothing is signed. There is no Apple Developer ID, so the macOS binaries are not code signed or notarized; on Apple silicon they carry only the ad hoc signature the linker adds, which lets them run but says nothing about who built them. Gatekeeper and the one command that clears a browser's quarantine are in the [installation guide](start/install.md#download-a-release).

What is attested is provenance. Each archive a tag builds gets a GitHub artifact attestation; pull request builds are not attested, so nothing unpublished verifies as a release. The attestation is a SLSA build provenance statement, signed through Sigstore with a short-lived certificate for this repository's `release.yml` run, and logged in the public Rekor transparency log. It ties the archive's sha256 to the commit, the tag and the workflow that built it. Check one with the GitHub CLI:

```sh
gh attestation verify fabric-aarch64-apple-darwin.tar.gz -R EfeDurmaz16/fabric \
  --signer-workflow EfeDurmaz16/fabric/.github/workflows/release.yml \
  --source-ref refs/tags/v0.6.0
```

The attestation proves where the archive was built. The two crate SBOMs cover `fabric` and `fabric-sync` only, not the dashboard, whose dependencies are in `dashboard/Cargo.lock` and `dashboard/bun.lock`. The fleet ZIP also contains a Linux guest and the pinned Capsule runtime.

## What an update trusts

`fabric update` replaces the files `install.sh` recorded, and only after these checks on the archive of the newest release that is not a prerelease:

1. **HTTPS.** Every request goes through `curl` with `--proto =https`, which covers redirects, and without the user's curl settings.
2. **SHA-256.** The archive must match the `digest` the GitHub API gives for the asset. GitHub computes it when the file is uploaded. A release without one is refused.
3. **Provenance, when the GitHub CLI is on the `PATH`.** The command fetches the archive's attestation from the public API and has `gh attestation verify --bundle` check it: this repository, `release.yml` as the signer, the release's own tag as the source and a GitHub-hosted runner. This needs no `gh auth login`. A failed or missing attestation stops the update, and there is no option to skip it.
4. **The program itself.** The new `fabric` must run here and print the version of its tag, and the archive must hold both programs.

The limits:

- Without the GitHub CLI, the digest and the archive come from the same GitHub account. It proves that the download is what the release holds, not who built it. Someone who can replace the assets of a release passes. The output says which checks ran.
- With it, someone would have to get a changed workflow or source to run on a tag of this repository. Someone who can push tags can do that.
- `gh` fetches Sigstore's trust root itself and is trusted to do the check.
- The first install trusts `install.sh` and the digests pinned in it.
- The API's answer decides which release is the newest. A wrong answer can hide a newer release. It cannot install an older one, because only a higher version is installed.

Verified on 2026-12-27 with `gh` 2.107.0, without a login: the attestation of 0.5.0 passes for a file it covers with `--source-ref refs/tags/v0.5.0`, and fails for the same file with another tag and for another file. The API gives a `digest` for every asset of 0.5.0. An update from one published release to the next has not run yet, since 0.5.0 has no `fabric update`; tests run it against a release made on the spot. After the first release that has the command is followed by another, run it once for real.

## How a release is cut

1. Check `version` in `[workspace.package]` in `Cargo.toml`. Bump the workspace version in a PR, refresh `Cargo.lock` and update the versioned examples in `docs/cli-contract.md`, `docs/start/install.md` and this guide. Merge the PR after its checks pass, including the `Release` workflow that builds and tests every archive.
2. Fetch `main` and tag the exact commit on `origin/main` that was approved for release. Replace `MERGE_COMMIT_SHA` with that commit's SHA:

   ```sh
   git fetch origin main
   git tag v0.6.0 MERGE_COMMIT_SHA
   git push origin refs/tags/v0.6.0
   ```

3. The workflow runs `plan`, builds the dashboard and the archives of both apps on one runner per target (`macos-15`, `macos-15-intel`, `ubuntu-22.04-arm`, `ubuntu-22.04`) and attests them, builds the formulae, the checksums and the SBOMs, then runs `release-smoke.yml`: each archive is downloaded to a clean runner that did not build it and `scripts/release-smoke.sh` runs the checksum, `--version`, the CLI contract, then for `fabric` the commands against a node it starts and the dashboard, and for `fabric-sync` a push and a pull through a directory, and on macOS the quarantine behaviour. In parallel, `fleet-preview.yml` builds and tests the fleet installer on its three targets. The `fleet-archives` job packages the three tested bundles and attests the ZIPs on tags. Only when every smoke passes does `host` create the GitHub Release with every asset. A version with a suffix, such as `v0.6.0-rc.1`, is published as a prerelease.
4. Once the release is published, the GitHub archives are ready to install. Homebrew also needs the [tap setup](https://github.com/EfeDurmaz16/fabric/tree/main/packaging/homebrew-tap). After setup, the tap workflow checks the release checksums and attestations before updating the tap. A separate job installs both formulae on a clean Mac. The workflow runs hourly and can be run manually. The copy of the workflow in the tap repository is what runs, so copy a change made in `packaging/homebrew-tap` there.
5. Point the one line install at the new release. `install.sh` pins the release and its digests, so it can only change after the release exists:
   1. In a PR, set `release` in `install.sh` and the `digest` of every target to the first field of its `fabric-<target>.tar.gz.sha256` asset. The Homebrew samples of the `First run` workflow fail on this PR if the tap already has the new release; the next PR fixes that.
   2. After that PR merges, open a second one that sets the commit in the `install.sh` URL in `README.md` and `docs/start/install.md` to the merge commit, and the version `scripts/time-first-run.py` expects. The `First run` workflow installs from that line on clean runners.
   3. In the first release after 0.5.0, also give `Linux-aarch64` its digest in the first PR. In the second, remove the "releases after 0.5.0" notes about the dashboard, Linux arm64, the PATH line, `fabric update` and `fabric uninstall` from `README.md`, `docs/start/install.md`, `docs/fleet-install.md`, `docs/fleet-console.md` and this guide, and add Linux arm64 to the install line's platforms.

## Changing the pipeline

`dist-workspace.toml` is the configuration. `release.yml` is what [cargo-dist](https://axodotdev.github.io/cargo-dist/) 0.34.0 generates from it, with `scripts/release-workflow.patch` applied: the hand edits dist cannot express. The patch installs dist and `cargo-cyclonedx` with `scripts/install-release-tool.sh`, which downloads a pinned version and checks its sha256 before anything runs, instead of piping an installer to a shell. `.github/release-build-setup.yml` holds the steps dist adds before each archive is built: they build the dashboard with `scripts/build-dashboard.sh`, because it is a Cargo workspace of its own with its own Rust version and a UI built with Bun. The patch also runs `scripts/formula-dashboard.sh`, which makes the Homebrew formula install the dashboard beside `fabric`. After editing the configuration or those steps, run `scripts/release-workflow.sh`; never edit `release.yml` alone, because the `plan` job runs `scripts/release-workflow.sh --check` and fails when the file is not dist's output plus the patch. To move to a new dist version, change `cargo-dist-version` and the pins in `scripts/install-release-tool.sh` together. `dist plan` shows what a tag would publish, and `DASHBOARD_TOOLCHAIN=1.100.1 scripts/build-dashboard.sh`, then `dist build --artifacts=local --target=<host target>`, followed by `scripts/release-smoke.sh target/distrib <host target> fabric` (and `fabric-sync`) runs the build and the smoke on your machine.

The tap's files are in `packaging/homebrew-tap`; its README says how the formula gets there and why the tap pulls instead of the release pushing. The release pipeline reads each name from these places, so renaming one is one commit across them:

- `name` and the `[[bin]]` in `crates/fabric/Cargo.toml` or `crates/fabric-sync/Cargo.toml`, and its `[package.metadata.dist.binaries]` table, which lists the one shipped binary per target so the test doubles stay out of the archive. The dashboard is in `include` in `crates/fabric/Cargo.toml` and named in `crates/fabric/src/dashboard.rs`, `install.sh`, `scripts/formula-dashboard.sh`, `scripts/release-smoke.sh` and the tap workflow. The archive names follow the crate name, and `release-smoke.yml` passes every `app_name` of the plan to the smoke script, which picks the `fabric-sync` checks by that name.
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
