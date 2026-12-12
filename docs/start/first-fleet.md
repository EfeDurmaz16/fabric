# Run two jobs from one snapshot

Use a trusted project with a test suite. This example starts two independent
Codex attempts. They share an input snapshot and have separate workspaces.
They may run sequentially when only one slot is available.

Build [Fabric from this checkout](install.md). Check that `fabric run --help`
lists both flags. On a clean machine, install Codex and sign in as the user
who runs the daemon. Start one node in a terminal and leave it running.

```sh
fabric serve --listen 127.0.0.1:7777
```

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
