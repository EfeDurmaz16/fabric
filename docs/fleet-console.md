# Plan, run and accept

These commands require a checkout of this feature and a matching CLI build.
They are not in v0.2.0. Work at the root of a trusted Git repository. Run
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
your Mac, make it the only eligible steady runner. For automatic overflow
or limits on estimated costs, use a [fleet manifest](fleet-budget.md).

Approval covers one routed goal. Recovery can use a replacement and incur
further charges. Jobs are admitted in order, so an earlier job can start
before a later one is refused. Check the batch before retrying and reuse
the same approval digest to avoid duplicating work.

## Apply a selection

Set BATCH and JOB to the IDs printed by Fabric. Review [what the comparison
includes](fleet-diff.md). Check binaries separately before applying them.

```sh
fabric ps "$BATCH"
fabric diff "$BATCH"
fabric accept "$BATCH" --job "$JOB"
```

Repeat `--job` for each additional result. A selection must have verified
outputs and disjoint files. Even separate lines of the same file count as
a conflict. Choose one alternative or resolve changes yourself. Start with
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

## Use the dashboard

Build the matching Fabric CLI in the repository root. Installation needs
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

* **Jobs** shows recent jobs across the local node, including other projects.
  It polls every three seconds. **Runners** lists machines observed in those
  jobs, not an inventory of idle machines.
* **New run** previews a plan. **Approve and run** submits it.
* **Review** opens the batch. Expand files, select jobs, preview changes and
  check the destination before applying. Only the launch checkout is writable.
  Return to the CLI to see a batch outside the recent job window.

The dashboard uses Laravel Rust and Inertia with React. Its assets ship inside
the optional binary. It binds to loopback and requires a session cookie and
a tab secret for API calls. Use a trusted machine and browser profile.
