# Run two jobs from one snapshot

[Install Fabric](install.md) from this revision. Use Git and a working Codex
login on the machine running the daemon. Model usage can incur charges.
From a trusted repository with a README, preview the selected files.

```sh
fabric init
fabric run --goal "Shorten the README opening" --goal "Add a README example" --plan
```

A fresh node listens on loopback. An existing running node keeps its
configuration and can send jobs to eligible peers. For a stopped node, see
[what init does](install.md#check-it). Use `fabric init --check` to diagnose setup.

A manual preview also asks the local daemon for its slot ceiling and current
blockers. The estimate describes a fresh batch on this machine. It does not
reserve slots or predict remote placement. A missing daemon or an unset
limit can leave the estimate unknown. JSON consumers can read `capacity`.

By default Fabric reads committed files at HEAD. Check the preview for
private data. Exclusions such as `.fabricignore` filter paths, not file
contents. To use uncommitted or non Git files, add `--include README.md`
for **each** file you want to send. This replaces the default selection.
Use the checkout root. The default selection refuses symlinks and submodules
that remain after exclusions. Each selected file must fit in 64 MiB.

## Choose a Codex model

Direct goals use each runner's Codex configuration by default. To request the
same model for all goals, set `MODEL` to a name available to each runner and
preview the selection. Remove `--plan` to submit.

```sh
fabric doctor --model "$MODEL"
fabric run --model "$MODEL" --goal "Shorten the README opening" --goal "Add a README example" --plan
```

Doctor reports login, a local slot estimate when available, and whether the
model appears in the local Codex cache. A missing or stale cache cannot
confirm account access. Use the worker's own doctor for remote execution.
The preview checks syntax offline. It cannot check account access. This
option applies to fresh Codex turns with `--goal`. It does not change the
saved Codex configuration or override a resumed native session. Upgrade
the submitting node and workers together. Older workers can ignore the
model selection. Other harnesses and TOML manifests reject this flag.

## Submit and come back

```sh
fabric run --goal "Shorten the README opening" --goal "Add a README example" --follow
```

Save the printed batch ID. In a terminal, Fabric shows a unique 12-character
prefix when possible. Use it with `ps`, `diff`, or `accept` on this authority.
Ambiguous prefixes are rejected. Use `--json` for full IDs. Short job and
runner labels in watch output are for display only. A parked job appears
after two seconds of continuous waiting. Use `fabric ps` for an immediate check.

With two free slots you can see both attempts
running at once. With one slot they can queue. Once submitted, interrupting
the watcher leaves the jobs running. On the submitting machine, replace
the value below with your batch ID.

```sh
BATCH=your_batch_id
fabric ps "$BATCH" --watch
fabric diff "$BATCH"
```

A failed attempt can leave the job open. Read the suggested next action in
`fabric ps "$BATCH"`. An exit code alone does not identify the provider error.
After correcting a failed run, use a new operation key for a fresh attempt.

Use `fabric ps` for a single listing or add `--json` for scripts.
For a single batch, `fabric ps "$BATCH"` reports primary attempts, retries
and distinct assigned runners. Its JSON `usage` separates elapsed authority
time from summed running time, which can overlap. Unavailable cost is null.

Use `fabric accept "$BATCH" --all` to preview all successful edits together.
Every job must contribute a verified change. The preview can combine
separate edits to one text file using their common source.
Use repeated `--job` for a subset. See [combined checks](../fleet-console.md#check-the-edits-together)
and the [ten task example](https://github.com/EfeDurmaz16/fabric/tree/main/examples/capsule-fleet).
[Compare edits](../fleet-diff.md) before accepting anything. When two jobs changed the same lines, [an agent merges them](../fleet-console.md#when-jobs-conflict) before the preview. A successful exit alone cannot supply a diff.

A result does not hold a `node_modules`, `.venv` or root `target` that git
ignores and that a lockfile or the next build makes again. `fabric diff` names
each folder it left out. A job continued from the result installs and builds
again: a Rust job builds from cold. Other ignored files are kept, except
secrets and what `.fabricignore` names.

Repeating the same command with identical selected files, harness, model selection
and ordered goals recovers the same job IDs. For a fresh run add a new
`--operation-key`. Reusing an explicit key with different inputs fails.
Keep the submitting node's state directory to retain the batch index.

## Use both agents, and more than one machine

`--harness claude,codex` gives the goals to Claude Code and Codex in turn. Jobs
go to the machine with the fewest running jobs first, so a batch spreads over
your paired machines.

If a machine stops answering for about 30 seconds and another one can take
over, its unfinished jobs start again there from the same files. If the first one comes back, its
result is refused. A job restarts at most three times. A command it ran outside
its private copy can run twice, so pass `--no-restart` when that matters.
With no other machine available, the job stays with the lost one: it goes on
if that machine returns, and moves as soon as another can run it. End it with
`fabric managed cancel <JOB>`.

A machine where the agent is signed out, or where its account met a usage
limit, gets no new jobs for that agent. `fabric ps` says so. Sign in on that
machine and the next job sees it. A limit ends at the reset time Claude Code
gave, or 15 minutes later when no usable time was given, as with Codex. A job
that meets a limit starts again on another machine under the same rules,
never twice on one machine and never with another agent. With no other
machine left, it fails and names the agent and the machine.

## Optional second machine

Install Fabric and an agent on the other machine. On the first machine run

```sh
fabric invite
```

and run the `fabric join` line it prints on the other machine, within 10
minutes. This starts a node there if none runs, pairs the two, and says
whether an agent is ready. The code works once. Treat it as a password: it
lets its holder run work on your machine. `fabric node ls` shows who is paired,
the machine that joined last first, and `fabric node rm NODE` ends it.

Each machine is called what its computer is called, and a command that takes a
node takes that name: `fabric node ping mac-mini`. If two have the same name,
Fabric asks for an id. `fabric node rename NODE NAME` changes a name on this
machine only.

The first invite opens a port on this machine, 7777 if it is free, and keeps
it open after a restart. Only paired machines get past it. `fabric invite
--close` closes it for good: jobs and open connections go on, but a machine
that joined this one cannot connect again until the next `fabric invite`.

Both machines have to be on the same network or the same VPN, such as
Tailscale. If the other machine cannot reach the first one, allow the port in
the firewall, or name an address that works with
`fabric invite --addr HOST:PORT`.

For a server you can `ssh` into, `fabric add USER@HOST` does all of this from
here, and only SSH has to be open: [Add a cloud machine](../guides/cloud-machine.md).

To pair by hand instead, start a [reachable worker](../guides/two-macs.md)
with a working harness. Exchange `fabric node id` values through a trusted
channel. On the worker run `fabric node add "$AUTHORITY_ID"`. On the
submitting node, use the verified worker ID and its TCP address.

```sh
fabric connect "$WORKER_ID" "$WORKER_ADDRESS" --pair
fabric connect "$WORKER_ID"
fabric doctor
```

The first handshake checks the pinned identity. Reported slots are estimates.
[Configure routing](../fleet-routing.md) for scarce workers and declared prices.

## Optional manifest for explicit routes

Use a manifest for [paid overflow](../fleet-budget.md). Manual `--goal` jobs do
not request new Capsule workers. A [planned batch](../fleet-console.md#send-the-last-job-to-capsule)
can pin its last job or [allow automatic overflow](../fleet-console.md#let-a-selected-job-use-spare-capacity). This local example uses an existing
node and a repository at `./project`. The [Vercel pilot](../evidence/zero-cloud/README.md)
documents a separate paid run including the manual reconnect it required.

In a second terminal, make a clean input directory containing only files you
intend the agents to read. For a Git repository called `project`, export
committed files only. Check the contents for secrets before importing them.
Run these commands in a fresh directory outside the repository.

```sh
set -eu
fabric doctor
mkdir input
git -C ./project archive HEAD > source.tar
tar -xf source.tar -C input
base=$(fabric managed import ./input)
cat > fleet.toml <<EOF_MANIFEST
version = 1
operation_key = "first-checks-1"
base = "$base"
harness = "codex"
goals = ["Run the unit tests and report failures", "Check the README installation steps against the source"]
max_capsule_goals = 0
EOF_MANIFEST
fabric run fleet.toml --plan
```

The plan validates the file without a daemon. Expect two automatic routes.
The authority chooses actual workers later. On a node with peers, automatic
placement can send work to eligible peers. The zero limit disables explicit
Capsule requests in this manifest. The model and existing machines may
still cost money. Review both goals before proceeding.

```sh
fabric run fleet.toml --follow
```

Progress goes to standard error. Save the job IDs printed on success.
An attempt can succeed while the job stays open for review. No patch is
automatically accepted or merged. Inspect a job with `fabric managed inspect
<JOB>`. If a job is parked, check runner availability, credentials and disk.
Interrupting the watcher leaves the submitted jobs running. Run the same file
again on the same authority to reconnect. Keep the snapshot and operation key
unchanged. Use a new key for a different batch.

For scripts, add `--json` to get one final document with ordered job IDs,
outcomes and counts. Omit `--follow` to return immediately after admission.
See [limits](../fleet-budget.md) for enabling paid overflow on selected jobs,
[placement](../checkpoint-routing.md) for slow links, and
[capacity planning](../fleet-capacity.md) for queue analysis.
