# Fabric

Run coding agents in parallel on your own machines. Give them the same starting files, close your terminal, then come back to compare their edits. Fabric chooses an eligible worker for each job.

## Try two jobs

[Install Fabric](docs/start/install.md) on macOS or Linux. Check that `fabric init --help` works. Sign in to Codex and open the root of a trusted Git project with a committed README. Use a model your account can run. Model usage may cost money.

Each Codex agent can edit its own copy of Git HEAD. Your checkout stays untouched. Add `--plan` to preview files without starting jobs.

```sh
fabric init
fabric doctor
fabric run --goal "Shorten the README opening" --goal "Add a README example" --follow
```

To choose a model, check `fabric doctor --model NAME` and add `--model NAME` to the run command. The local model list may be stale.

Set `BATCH` to the printed batch ID. You can close the watcher after submission. The daemon keeps working.

```sh
BATCH=your_batch_id
fabric ps "$BATCH"
fabric diff "$BATCH"
```

The [two agent walkthrough](docs/evidence/two-codex/README.md) shows what the results look like. No cloud worker account is required.

[CLI and dashboard preview](docs/fleet-install.md) · [Plan and verify changes](docs/fleet-console.md) · [First fleet](docs/start/first-fleet.md) · [Demo without a model](examples/first-placement/README.md) · [Worker placement](docs/fleet-routing.md) · [Cloud limits](docs/fleet-budget.md) · [Pi recovery](examples/pi-durable/README.md)

[Docs](docs/README.md) · [CLI](docs/reference/cli.md) · [Node SDK](sdk/typescript/README.md) · [Python SDK](sdk/python/README.md) · [Contributing](CONTRIBUTING.md) · [MIT](LICENSE)
