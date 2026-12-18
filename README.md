# Fabric

Run coding agents in parallel on your own machines. Fabric picks an eligible worker for each job. Close your terminal, then come back to compare their edits.

## Try two jobs

[Install Fabric](docs/start/install.md) on macOS or Linux. Check that `fabric init --help` works. Sign in to Codex and open the root of a trusted Git project with a committed README. Use a model your account can run. Model usage may cost money.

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
it before using the printed command to apply it. If edits conflict,
[select individual results](docs/fleet-console.md#apply-a-selection).

The [two agent walkthrough](docs/evidence/two-codex/README.md) shows what the results look like. No cloud worker account is required.

The [fleet bundle](docs/fleet-install.md) packages the CLI, dashboard and Capsule together. [Choose the files each agent receives](docs/fleet-console.md#limit-each-job-to-named-files), allow one extra worker if needed and test both changes before applying them.

[Nanocode Hands](examples/nanocode-hands/README.md) · [HarnessAgent v2 pilot](examples/harness-agent/README.md) · [First fleet](docs/start/first-fleet.md) · [Demo without a model](examples/first-placement/README.md) · [Worker placement](docs/fleet-routing.md) · [Cloud limits](docs/fleet-budget.md) · [Daytona recovery](examples/daytona-fleet/README.md) · [Pi recovery](examples/pi-durable/README.md)

[Portable workspaces](docs/workspaces.md) · [Incremental SSH pushes](docs/delta-transfer.md#ssh-push-metadata) · [Fluid sprint and local tests](docs/fluid-sprint.md)

[Docs](docs/README.md) · [CLI](docs/reference/cli.md) · [Node SDK](sdk/typescript/README.md) · [Python SDK](sdk/python/README.md) · [Contributing](CONTRIBUTING.md) · [MIT](LICENSE)
