# Fabric

Run coding agents in parallel on your own machines. Fabric picks an eligible worker for each job. Close your terminal, then come back to compare their edits.

## Install

In Bash or Zsh on macOS, or on Linux x86_64 with glibc 2.35 or newer:

```sh
(set -o pipefail; curl -qfsSL https://raw.githubusercontent.com/EfeDurmaz16/fabric/552fa9c1ed644cf4cd0bead402be86cc2985fcd7/install.sh | sh) && export PATH="$HOME/.local/bin:$PATH"
```

It downloads a built release and checks its SHA256. You need no compiler and no source code. In releases after 0.5.0 it also installs the dashboard, `fabric dashboard`, and works on Linux arm64.

Homebrew on macOS works too:

```sh
brew install EfeDurmaz16/tap/fabric-node
```

[Other ways to install](docs/start/install.md) · [Stuck installing?](https://github.com/EfeDurmaz16/fabric/issues/new?template=install.yml)

Using Rex on a Mac? [Open Fleet, Jobs and Review with a sample plan](examples/rex-blocks/README.md#try-it-on-a-mac).

## Run a first task

```sh
fabric demo
```

Two workers start on your laptop. One job needs a dummy secret called
`BUILD_CACHE`. Fabric chooses a worker and checks the recorded decision.

```text
Two local workers ready: tests and build.
Job succeeded on build. Worker tests could not resolve BUILD_CACHE.
```

The agent is a local stand-in. Both workers stop on exit. No Python,
sign-in or model call is needed.

## Try two jobs with Codex

Check that `fabric init --help` works. Sign in to Codex and open the root of a trusted Git project with a committed README. Use a model your account can run. Model usage may cost money.

Each Codex agent can edit its own copy of Git HEAD. Your checkout stays untouched. Add `--plan` to preview files without starting jobs.

```sh
fabric init
fabric doctor
fabric run --goal "Shorten only the README opening" --goal "Append an example at the end of README.md" --follow
```

To choose a model, check `fabric doctor --model NAME` and add `--model NAME` to the run command. The local model list may be stale.

Set `BATCH` to the printed batch ID. You can close the watcher after submission. The daemon keeps working.

```sh
BATCH=your_batch_id
fabric ps "$BATCH"
fabric diff "$BATCH"
fabric accept "$BATCH" --all
```

The last command previews the combined patch in a clean checkout. Review
it before using the printed command to apply it. When two jobs changed the
same lines, an agent merges them first, and you approve
[its result](docs/fleet-console.md#when-jobs-conflict) like any other.

The goals can also come from [GitHub issues](docs/guides/issues.md), and the result can become one draft pull request.

## Let your agent use it

In releases after 0.5.0, this tells Claude Code, Codex and Cursor when to use Fabric and how. Add `--plan` to read it first.

```sh
fabric skills add
```

An agent inside a Fabric job [cannot start more jobs by accident](docs/agents.md#inside-a-job).

## Add your second machine

In releases after 0.5.0, run this on the first machine and run the line it
prints on the second one. Both need Fabric and the same network or VPN.

```sh
fabric invite
```

For a server you can `ssh` into, one command here is enough. It installs and
starts Fabric there and needs no open port but SSH ([guide](docs/guides/cloud-machine.md)).

```sh
fabric add user@host
```

`fabric node ls` then shows the second machine by its name. `fabric stop` stops
a node, and `fabric init --at-login` starts it with your computer.

Jobs then spread over both machines. Add `--harness claude,codex` to use both
agents. If a machine goes away, its jobs
[start again on another one](docs/start/first-fleet.md#use-both-agents-and-more-than-one-machine).

The [two agent walkthrough](docs/evidence/two-codex/README.md) shows what the results look like. No cloud worker account is required.

The [fleet bundle](docs/fleet-install.md) adds Capsule to the CLI and dashboard. [Choose the files each agent receives](docs/fleet-console.md#limit-each-job-to-named-files), allow one extra worker if needed and test both changes before applying them.

[Nanocode Hands](examples/nanocode-hands/README.md) · [HarnessAgent v2 pilot](examples/harness-agent/README.md) · [First fleet](docs/start/first-fleet.md) · [Worker placement](docs/fleet-routing.md) · [Cloud limits](docs/fleet-budget.md) · [Daytona recovery](examples/daytona-fleet/README.md) · [Pi recovery](examples/pi-durable/README.md)

[Portable workspaces](docs/workspaces.md) · [Incremental SSH pushes](docs/delta-transfer.md#ssh-push-metadata) · [Fluid sprint and local tests](docs/fluid-sprint.md)

[Tried Fabric on your own work?](https://github.com/EfeDurmaz16/fabric/issues/new?template=real-work.yml) · [Docs](docs/README.md) · [CLI](docs/reference/cli.md) · [Node SDK](sdk/typescript/README.md) · [Python SDK](sdk/python/README.md) · [Contributing](CONTRIBUTING.md) · [MIT](LICENSE)
