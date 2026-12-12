# Fabric

Run coding agents in parallel on your own machines. Give them the same starting files, close your terminal, then come back to compare their edits. Fabric chooses an eligible worker for each job.

## Try two jobs

[Install Fabric](docs/start/install.md) on macOS or Linux. Use a build that includes `fabric init`. Sign in to Codex and open a trusted Git project with a README.

```sh
fabric init
fabric run --goal "Shorten the README opening" --goal "Add a README example" --follow
```

Set `BATCH` to the printed batch ID. You can close the watcher after submission. The daemon keeps working.

```sh
BATCH=your_batch_id
fabric ps "$BATCH"
fabric diff "$BATCH"
```

Each agent edits its own copy of Git HEAD. Your checkout stays untouched. Add `--plan` to the run command to see the files before submitting. Model usage may cost money. No cloud account is required.

[First fleet](docs/start/first-fleet.md) · [Demo without a model](examples/first-placement/README.md) · [Worker placement](docs/fleet-routing.md) · [Cloud limits](docs/fleet-budget.md) · [Pi recovery](examples/pi-durable/README.md)

[Docs](docs/README.md) · [CLI](docs/reference/cli.md) · [Node SDK](sdk/typescript/README.md) · [Python SDK](sdk/python/README.md) · [Contributing](CONTRIBUTING.md) · [MIT](LICENSE)
