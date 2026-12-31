# Plan, run and accept

Use the [0.3.0 fleet bundle](fleet-install.md) or build from source. Work at the root of a trusted Git repository. Run
`fabric init` and `fabric doctor` first. The dashboard is optional.

## Ask Codex to split a goal

```sh
fabric run "Document setup and the health endpoint in separate files" --agents 2
```

Planning runs local Codex in a temporary directory with a read only sandbox.
It sends the objective and up to 100 sample file paths from Git HEAD. Avoid
sensitive objectives and paths. This uses your Codex account and may cost
money even if you decline the plan. Choose 1 to 10 agents. Add `--model NAME`
to select a model for planning and regular jobs. Without that flag,
Fabric reads the active local Codex profile, then the top level model.
If neither sets a model, the planner and each worker use their own defaults.
Check the model in the preview before approval. A local catalog entry in
`fabric doctor` does not prove account access or remote worker access.

Planning uses the built-in Codex provider in isolation. It refuses custom
provider or endpoint overrides and requires a readable regular configuration
file when present. For manual jobs without this planning step, use `--goal`.

Inspect every goal. To decline, do nothing. Copy the printed digest to
approve the exact plan on the same node from the same project.

```sh
fabric run --approve "$PLAN_DIGEST" --follow
```

The jobs use separate copies of the committed source. Local uncommitted
edits are excluded. Each job can incur model and worker costs. Repeating
the same approval reconnects to the same batch. If the staged input changed,
preview again. Keep the plan files in your private Fabric home.

## See managed Codex activity

For managed Codex jobs on the owner node, `fabric run --follow` and
`fabric ps "$BATCH" --watch` show the first observed tool start, tool completion
or nonempty agent message on stderr. The CLI reads owner inspection when a job
changed, and at regular intervals for this activity. With
`--json` the final outcome has an optional `first_activity` object with
`kind` and `launch_elapsed_ms`. The runner starts its monotonic timer when
it begins launching the harness. This excludes queueing and workspace setup.
A tool completion can be the first observable event. It says nothing about
whether the tool succeeded.

The event omits the prompt, message, tool arguments and output. The runner
skips malformed records and lines over 256 KiB. It keeps the latest 1,024
local milestones in memory across all jobs. A restart, eviction or fast exit
can leave the field absent.

For a remote runner, get the exact job, attempt and generation from
`fabric inspect "$JOB" --timings --json` on the owner node. Run this filter
on the worker with its private, plain-text Fabric daemon log. Keep the log
on that worker. Only the filter's output should cross a trusted connection.

```sh
tail -n 1000 -F "$DAEMON_LOG" | python3 scripts/fleet_events.py "$JOB" "$ATTEMPT" "$GENERATION"
```

The filter prints one JSON line and exits on the first exact match. It
requires the daemon's default INFO format. With finite input it exits 1
when no record matches. Stop the tail if the attempt ends without a match.
A retry has a new grant and needs new selectors. These logs can be replayed
and do not prove successful execution or current ownership. The runner
does not relay these records through the authority protocol.

### Follow more than one event

Set `FABRIC_ACTIVITY_STREAM=1` in the local or remote runner daemon's
environment before starting it. This opts all managed Codex attempts on
that runner into extra INFO records. The CLI and owner inspection still
show only the first event. For a live stream, run this on that runner.

```sh
tail -n 1000 -F "$DAEMON_LOG" | python3 scripts/fleet_events.py --follow "$JOB" "$ATTEMPT" "$GENERATION"
```

The filter flushes one JSON line per event, including a `sequence` from 1
through 128. A missing sequence means the log reader missed a record.
It ignores unrelated grants, duplicate or decreasing sequences and
decreasing elapsed times. Both runner and filter stop emitting after
event 128. A finite input ends at EOF. Stop a live tail when the job
ends since the activity stream has no terminal event.

## Limit each job to named files

Automatic cloud placement requires a file list for each goal. Prepare it
before planning to limit the filenames shown to the planner, or add it
when routing an existing local preview. This example assumes two existing
files at Git HEAD. Check the order against the goals before approval.

```sh
policy="$(git rev-parse --absolute-git-dir)/fabric-scope.json"
(umask 077 && set -C && printf '%s\n' '{"goals":[["src/parser.rs"],["examples/demo.rs"]]}' > "$policy")
```

The file stays on the owner machine. Use a private, regular file, no
links. Each list must be nonempty and contain distinct, exact paths.
Remove the policy when finished to return to ordinary full source jobs.
Changing it invalidates pending approvals and acceptance checks. It does
not cancel queued jobs. Cancel those separately before changing the policy. An existing policy also applies to local jobs. Do not combine it with
`--include`. This version accepts edits or deletions of listed files only.
Add fixtures and dependencies explicitly if the job needs them.

Each job receives only its listed files. The trusted authority still stages
the full input for verification. The planner can see names across the
selected lists, and the objective and generated goals may mention private
data. Review the text too. File selection limits the input and accepted
patch. It does not isolate an agent from its host or control network access.

## Send the last job to Capsule

This is optional and can incur compute and model charges. Configure a
[Capsule route on the authority](../examples/trusted-worker-enrollment/capsule-vercel.md)
first. Use a primary node ID from that pool and a model its worker can run.
On the machine serving the dashboard, set both variables before startup.

```sh
export FABRIC_DASHBOARD_CAPSULE_PRIMARY="$PRIMARY_NODE_ID"
export FABRIC_DASHBOARD_CAPSULE_MODEL="$WORKER_MODEL"
fabric dashboard
```

In **New run**, choose at least two agents and select **Run the last job on
Capsule**. Check the order and models in the preview. Only approve if you
can send the committed source to that worker and repeat the final job from
its last acknowledged checkpoint. Avoid irreversible side effects.

The CLI equivalent uses the same plan and approval flow.

```sh
fabric run "Implement the parser and document its API separately" --agents 2 \
  --capsule-last "$PRIMARY_NODE_ID" --capsule-model "$WORKER_MODEL" --replay-safe
```

Preview can call the planner but cannot start a worker. Approval pins the
last job to the named route. If needed, the authority asks Capsule to start
the worker. Earlier jobs use ordinary placement. To keep the first job on
your Mac, make it the only eligible steady runner. For limits on estimated costs, use a [fleet manifest](fleet-budget.md).

Approval covers one routed goal. Recovery can use a replacement and incur
further charges. Jobs are admitted in order, so an earlier job can start
before a later one is refused. Check the batch before retrying and reuse
the same approval digest to avoid duplicating work.

## Let a selected job use spare capacity

[Check the worker setup](fleet-readiness.md) first. Start with one trusted
runner and one configured Capsule overflow primary. Use the same explicit
model on both. The dashboard needs the primary and model variables shown
above. A regular runner can be remote. Put only trusted machines in that
pool.

1. In **New run**, allow Capsule for selected jobs. Preview the goals.
2. Select only work that can leave the trusted pool and safely restart.
   Review each file list, the primary, the model and the one start limit.
   Keep credentials out of all jobs. Check that the approved file list
   matches the goal even if the planner changed the order.
3. Confirm replay consent and run. Return to the batch to see placement,
   queue time, latest attempt time and release status where available.
   Missing billing information means unknown cost.

The CLI can rebind a saved preview without a second planning call. Here the
user checked that goal 2 describes the public example. Use the number in
your preview, starting at 1.

```sh
fabric run "Update the parser and its example separately" --agents 2 --model "$WORKER_MODEL"
fabric run --from-plan "$PLAN_DIGEST" --capsule-auto \
  --eligible-goal 2 --replay-safe
fabric run --approve "$ROUTED_DIGEST" --follow
```

With a single configured overflow primary, Fabric finds its ID at preview.
If the pool contains several, pass `--capsule-auto NODE` explicitly.
The second command prints a new digest. Approving the original digest still
uses ordinary placement. A different source, primary, model or selection
requires a new preview. The primary identifies a worker, not the billing
account behind its credentials. The operator must check that account.

The authority gives ordinary siblings first access to existing slots and
uses the configured [overflow policy](warm-capacity.md) for eligible jobs.
Set a nonzero `steady_wait_ms` to absorb short queues and check the burst
threshold. An immediate burst can skip the wait. The authority records a
single start allowance for the entire batch before invoking Capsule. A lost
reply or a replacement request does not reset it. A crash after reservation
can spend the allowance even if the VM never starts. This limit counts starts,
not model calls, VM duration or dollars. Keep the authority state intact.
An optional [forecast](fleet-forecast.md) can keep work local when starting
a worker would save too little time. [Compare verified runs](fleet-usage.md)
before drawing conclusions about speed or cost.

If the primary disappears after Fabric acknowledges a checkpoint, the
authority waits for confirmed release. It can then resume the same job on
an eligible trusted runner with the approved model. The previous attempt
can no longer publish a result. Recovery cannot start a second Capsule
worker or use a reserved spare. Without an acknowledged checkpoint there
is no saved progress to resume.

## Apply a selection

Set BATCH and JOB to the IDs printed by Fabric. Review [what the comparison
includes](fleet-diff.md). Check binaries separately before applying them.

```sh
fabric ps "$BATCH"
fabric diff "$BATCH"
fabric accept "$BATCH" --job "$JOB"
```

Repeat `--job` for each additional result. A selection must have verified
outputs. For edits to the same UTF-8 text file, Fabric uses Git to combine
independent changes in batch order against the verified original. Inspect
the complete patch. A clean merge can still break the program. Start with
a clean checkout including untracked files. Verify the destination and the
changes. A matching source in another checkout can also be previewed.

```sh
fabric accept "$BATCH" --job "$JOB" --apply "$PATCH_DIGEST"
git status --short
git diff
```

Use the digest from the selection preview and repeat the same selection.
The approval binds the destination, HEAD and patch. No commit or staging
occurs. Check new files with git status because git diff omits untracked
files. Avoid concurrent edits during application.

## When jobs conflict

If two jobs changed the same lines, `fabric accept` starts one more job. Its
agent gets a private copy with the original file, what each job wrote and
each goal, and writes one result. This uses your model quota like any job.
You see the merged patch and approve it with its digest. Nothing reaches your
checkout before that.

* The preview names the merged files, any file that is only what one job
  wrote, and any edit that is gone. Read those first.
* The same outputs find the same merge. Repeating the command, or applying
  the digest, does not start another agent.
* It runs with the first job's agent, and with the model you gave the batch.
* A merge that fails or leaves a file unmerged gets one more try. After that
  Fabric stops and asks you to choose with `--job`.
* Binary files, and jobs [limited to named files](#limit-each-job-to-named-files),
  are never sent to an agent. Choose one job for those paths.

Pass `--no-merge` to refuse a conflict without starting an agent. The
dashboard always does this, so start the merge in the terminal and reload.

## Check the edits together

An optional owner supplied check runs the selected edits together on a
temporary copy. For a trusted project, put a shell script in
`$(git rev-parse --absolute-git-dir)/fabric-verify`. Keep it private and
outside the tracked source. For example, if the project uses Python's
standard test runner the script can contain `python3 -m unittest tests.test_api`.
The copy contains only staged paths and the selected edits. Check that
filters such as `.fabricignore` did not exclude the tests or their fixtures.

Only run checks on trusted changes. The check runs as your user on this
host with filesystem and network access. It has a temporary home and a
minimal environment with `PATH=/usr/bin:/bin`. This is **not a sandbox**.
Inspect the script and both patches before choosing **Verify selection**.
The shell runs with `-e` and a two minute timeout. There is no Git history.

```sh
fabric accept "$BATCH" --job "$A" --job "$B"
fabric accept "$BATCH" --job "$A" --job "$B" --verify "$PREVIEW_DIGEST"
fabric accept "$BATCH" --job "$A" --job "$B" --apply "$VERIFIED_DIGEST"
```

Replace the repeated `--job` options with `--all` in all three steps to
review a complete batch. In JSON, use `digest` from the previous step,
not the independent `patch_digest`. Incomplete jobs, empty changes or
incompatible changes stop a complete selection.

To check whatever the jobs and their merge produced, leave the digest out:

```sh
fabric accept "$BATCH" --all --verify
```

The script then runs on results you have not read yet. If the combination
fails it, an agent repairs the combination and the script runs once more on
the repair, at most twice. You still apply the result with its digest. With a
digest, Fabric checks that exact patch and never changes it.

A failed check leaves the checkout untouched. A passing check returns a
separate digest for application. If the script, selection or base changes,
preview and verify again. Without a configured script the ordinary preview
and application flow remains available.

## Use the dashboard

In releases after 0.5.0 the [normal install](start/install.md) includes the
dashboard. For 0.5.0 use the [fleet bundle](fleet-install.md).

If building from source, start in the repository root. This needs
Bun 1.3.14 and a stable Rust toolchain at least 1.99 for the separate server.
The CLI keeps its own pinned toolchain.

```sh
cargo build --locked -p fabric --bin fabric
dashboard/install.sh "$PWD/target/debug/fabric"
export PATH="$PWD/target/debug:$PATH"
```

Change to your project and run `fabric dashboard`. Open the private link
once in a local browser. Keep the terminal open. Do not forward the port
or share the link. The tab holds permission to start jobs and edit this
checkout. Restart the server for a fresh link. Ctrl+C stops the dashboard,
leaving submitted jobs with the daemon.

* **Overview** starts with what waits for you: a job with a question, or an
  agent that is signed out. Then come the running jobs and your machines.
* **Jobs** shows recent jobs across the local node, including other projects.
  It polls every three seconds, but not while its tab is hidden. Open a job
  for its progress and **Stop**.
  An agent's request for permission is
  [decided in the terminal](agent-permission.md).
* **New run** previews a plan. **Approve and run** submits it.
* **Reviews** lists the runs with finished jobs. Open one, expand files, select
  jobs, preview changes and check the destination before applying. Only the
  launch checkout is writable.
* **Machines** lists this machine and the ones it knows. **Add a machine** makes
  the `fabric join` line for the other one, as [`fabric invite`](guides/two-macs.md)
  does. **Remove** ends the connection.
* **Agents** shows where Claude Code and Codex are signed in. For the rest it
  gives the command to run on that machine. Fabric never sees the login.

A run has its own address, so a reload keeps it. Its page compares elapsed time
with summed running time across attempts. Concurrent work can make the sum
larger. Neither value measures savings or a cloud bill.

The dashboard follows the light or dark setting of your system until you pick
one at the bottom of the menu.

The dashboard uses Laravel Rust and Inertia with React. Its assets ship inside
its binary. It binds to loopback and requires a session cookie and
a tab secret for API calls. Use a trusted machine and browser profile.

## Choose when to request overflow

Add a policy to the routed preview, then approve the new digest as usual.

```sh
fabric run --from-plan "$PLAN_DIGEST" --capsule-auto --eligible-goal 2 --replay-safe --policy auto-balance
```

All three try steady placement first. The policy only changes when Fabric
requests an eligible overflow worker. Approval, forecast vetoes, the start
limit and lease checks still apply. Without a policy, pool grace and burst
settings apply unchanged. Explicit policies ignore the pool burst shortcut.

* `auto-cost` waits at least ten seconds or the configured grace, whichever
  is longer. It can still spend. Omit cloud approval for local only.
* `auto-performance` skips grace. It can pay for capacity just before a
  steady slot opens.
* `auto-balance` uses configured grace until three successful first attempts
  on each side match the model and candidate nodes. The daemon reads up to
  16 samples per side from the last 128 attempts. A new primary ID starts
  a fresh history. The heuristic pools tasks of different sizes.

Balance compares median overflow time from job creation (including queue
and provisioning) to median steady execution time plus 25% for contention.
When overflow is faster or tied, request now. Otherwise wait one steady
duration plus the difference, capped at ten seconds. Reevaluate on the next
job. Previous waits can inflate overflow estimates. This is a timing
heuristic, not a price guarantee.
