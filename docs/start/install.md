# Install

## Quick install

In Bash or Zsh on macOS, or on Linux x86_64 with glibc 2.35 or newer:

```sh
(set -o pipefail; curl -qfsSL https://raw.githubusercontent.com/EfeDurmaz16/fabric/552fa9c1ed644cf4cd0bead402be86cc2985fcd7/install.sh | sh) && export PATH="$HOME/.local/bin:$PATH"
```

Then run a first task. It places a job on two local workers and needs no account:

```sh
fabric demo
```

The [installer](../../install.sh) downloads a built release and checks it against a pinned SHA256 before replacing `~/.local/bin/fabric`. It needs `curl` and `tar`, and no compiler or source code. Add the export to your shell profile to keep Fabric on your PATH.

Homebrew on macOS installs the same release:

```sh
brew install EfeDurmaz16/tap/fabric-node
```

In releases after 0.5.0:

- both ways also install the dashboard. Run `fabric dashboard` in your project to open it.
- there is a build for Linux arm64 with glibc 2.35 or newer.

Release 0.5.0 has neither. For its dashboard, install the [fleet bundle](../fleet-install.md), which also has the Capsule bridge.

## Download a release

If [GitHub Releases](https://github.com/EfeDurmaz16/fabric/releases) has the version you want, download and verify the archive for your platform:

```sh
tag=v0.5.0                    # the release to install
target=aarch64-apple-darwin   # or x86_64-apple-darwin, x86_64-unknown-linux-gnu
                              # after 0.5.0 also aarch64-unknown-linux-gnu
base=https://github.com/EfeDurmaz16/fabric/releases/download/$tag
curl --fail --location --remote-name "$base/fabric-$target.tar.gz" \
  --remote-name "$base/fabric-$target.tar.gz.sha256"
shasum -a 256 -c "fabric-$target.tar.gz.sha256"
# Optional: built by this repository's release workflow from that tag.
gh attestation verify "fabric-$target.tar.gz" -R EfeDurmaz16/fabric \
  --signer-workflow EfeDurmaz16/fabric/.github/workflows/release.yml --source-ref "refs/tags/$tag"
tar -xzf "fabric-$target.tar.gz"
mkdir -p ~/.local/bin && cp "fabric-$target/fabric" ~/.local/bin/
# After 0.5.0, the dashboard too. Keep it beside fabric:
# cp "fabric-$target/fabric-dashboard" ~/.local/bin/
export PATH="$HOME/.local/bin:$PATH"
fabric --version
```

**macOS Gatekeeper.** The binaries are unsigned and lack notarization. If macOS blocks an archive you downloaded using a browser, verify it first and clear quarantine on the extracted directory:

```sh
xattr -dr com.apple.quarantine fabric-aarch64-apple-darwin
```

Before a release is published, the release smoke (`scripts/release-smoke.sh`) checks on both macOS targets that an archive fetched with `curl` carries no quarantine attribute, and that the command above removes one, after which the binary runs. It does not launch a quarantined copy, so the Gatekeeper refusal itself is macOS behaviour, not something the smoke tests.

## Needs

- macOS or Linux. A move between machines has run on two real Macs once, on 2026-10-21, before M2 to M4 merged; Linux runs in CI.
- Git at runtime, and a C compiler only for source builds. On a Mac, the Xcode Command Line Tools give both: `xcode-select --install`. The store captures and restores git state with `git`, so it must be on the `PATH`.
- For source builds, use `rustup`, which installs Rust. `rust-toolchain.toml` pins Rust 1.97.1, and `rustup` fetches that version on the first build. Without `rustup`, install it as [rustup.rs](https://rustup.rs) says, then open a new terminal so `cargo` is on the `PATH`:

  ```sh
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
  ```

- To do real work: Claude Code or Codex installed and logged in, or any agent that speaks the Agent Client Protocol.

## Build from source

You need this only to change Fabric or to run it on a platform without a release.

```sh
git clone https://github.com/EfeDurmaz16/fabric
cd fabric
cargo build --release -p fabric --locked
```

Run `target/release/fabric demo` to see two local workers place a job without a model.

The binary is `target/release/fabric`. Copy it to a directory on your `PATH` that you can write without `sudo`, such as `~/.local/bin`:

```sh
mkdir -p ~/.local/bin
cp target/release/fabric ~/.local/bin/fabric
export PATH="$HOME/.local/bin:$PATH"
fabric --version
```

To keep that directory on your `PATH` in future zsh sessions, add it to your shell configuration:

```sh
echo 'export PATH="$HOME/.local/bin:$PATH"' >> ~/.zshrc
```

`/usr/local/bin` works too, but on a Mac without Homebrew it belongs to `root`, so the copy needs `sudo cp`.

On the walks of `main` recorded in [the evidence](../evidence/usable-from-main/walk.md), the release build took 1 minute 28 seconds on 2026-11-03 and 2 minutes 10 seconds on 2026-11-08, on an Apple silicon Mac with the toolchain already installed. A first build also downloads the toolchain and every crate.

## Check it

For the [first fleet](first-fleet.md), check the installed binary and your Codex login.

```sh
fabric init --help
codex login status
fabric init
```

The fleet commands require Fabric 0.2.0 or later. If the first command is missing, check `command -v fabric` and `fabric --version` before installing a newer archive or building from source.

A fresh `fabric init` starts a local daemon and makes no model call. In releases after 0.5.0 it also:

- finds Claude Code and Codex by itself, and `fabric run` uses the one it found. With both, new jobs use Codex until you run `fabric init --harness claude`.
- finds an agent installed later in a usual user directory such as `~/.local/bin`. For any other directory it asks you to run `fabric stop` first.
- starts a stopped node, such as after a reboot, with the settings it last ran with. If jobs were unfinished it stops and asks, because running them can use your model account. `fabric init --resume` goes on.

`fabric stop` stops the node. If jobs run on this machine it says how many and stops nothing until you add `--force`. That ends their agents, and the jobs wait until the node starts again.

### Start at login

`fabric init` changes nothing about your login. To have the node start each time you log in:

```sh
fabric init --at-login        # fabric init --at-login off turns it off
```

It writes one file, a launchd agent in `~/Library/LaunchAgents` or a systemd user unit in `~/.config/systemd/user`, and prints where. The file takes effect at your next login.

- The node gets the `PATH` of the shell you ran this in, so it finds the same agents. API keys from your shell are not copied. Run it again after you move an agent or Fabric itself; if Fabric is gone from where the file points, `fabric init` says so.
- With unfinished jobs the node does not start at login, because they can use your model account. The next `fabric` command says so and names `fabric init --resume`.
- It starts once per login and is not kept alive, so `fabric stop` lasts until the next one.
- On a Mac it starts in your desktop session, where Claude Code's login is readable. A login over SSH does not start it.
- On Linux systemd ends the node when you log out, unless lingering is on for your user. Fabric tells you the command and does not run it.

Release 0.5.0 checks Codex unless you pass `--harness claude`, and a stopped node needs its original `fabric serve` command. The first start after an upgrade from 0.5.0 needs that command once more.

## Optional foreground node

Use this instead of automatic startup for a separate manual test.  `FABRIC_HOME` names the node's state directory (`~/.fabric` without it). Keep its path short: the control socket `fabric.sock` lives there, and a Unix socket path has a small limit, which `serve` reports before it listens.

```sh
export FABRIC_HOME="$(mktemp -d)"
echo "$FABRIC_HOME"
fabric serve --listen 127.0.0.1:7777     # leave it running; Ctrl-C stops it
```

In another terminal, with the same `FABRIC_HOME`:

```sh
fabric node id
fabric doctor
```

`doctor` prints the node's facts: harness versions, whether `claude` and `codex` are logged in, toolchains. A command that finds no node exits 80 and says to run `fabric serve`. Next: [your first move](first-move.md).
