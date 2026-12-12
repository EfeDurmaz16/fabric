# Fabric

Fabric runs coding agent jobs on workers you connect. Give each job its requirements and let Fabric pick a compatible worker. When a job moves, it can continue from a checkpoint that includes its uncommitted changes.

## Try Fabric

On macOS or Linux, install [Rust via rustup](https://rustup.rs/), a C compiler, Git and jq. This demo builds Fabric, starts two local workers, and shows why each job ran where it did. It uses a fixture agent and needs no model login or cloud account.

```sh
git clone https://github.com/EfeDurmaz16/fabric.git
cd fabric
bash examples/first-placement/run.sh
```

## Install

Use a [verified release archive](docs/start/install.md#download-a-release) or build from the checkout:

```sh
cargo build --release --locked -p fabric
mkdir -p ~/.local/bin
cp target/release/fabric ~/.local/bin/
```

Put `~/.local/bin` on your PATH. See the [installation guide](docs/start/install.md) for setup and troubleshooting.

## One Mac, first run

Install and sign in to Codex. Start the node with `fabric serve --listen 127.0.0.1:7777` and leave it running. In another terminal, open a Git repository and run:

```sh
job=$(fabric job new --repo "$PWD" --harness codex --goal "Explain this project")
fabric job run "$job"
```

[Pause and resume a job](docs/start/first-move.md), [pair two Macs](docs/guides/two-macs.md), or check [what moves between workers](docs/start/what-moves.md).

## Run a fleet

[Pair your workers](docs/guides/managed-jobs.md#run-on-a-paired-runner-and-disconnect) and [define your jobs in a manifest](docs/managed-jobs.md#submit-a-fleet). Submit them with `fabric run fleet.toml`. The [local fleet demo](docs/evidence/fleet-containers/README.md) verifies 100 scripted jobs on ten Linux containers on one host.

The [Pi Durable recovery example](examples/pi-durable/README.md) uses three local nodes and Docker to check that a replacement runner can reopen a Pi conversation and its workspace. It requires the paired Capsule branch.

[Docs](docs/README.md) · [CLI reference](docs/reference/cli.md) · [Node SDK](sdk/typescript/README.md) · [Python SDK](sdk/python/README.md) · [Contributing](CONTRIBUTING.md) · [MIT license](LICENSE)
