# Local versioned workspaces

Use `fabric workspace` to keep a project after the source checkout or a job disappears. The commands run offline on macOS and Linux. Each name owns its own history. A fork starts from one exact version and shares its stored snapshot until you save a change.

In a shell, capture the version directly with `base=$(fabric workspace create project --path source)`. Only `history` prints multiple records. Use `--json` for snapshots and provenance.

## Try two alternatives

Use Bash with `fabric` and `jq` on PATH. This example uses a private test home. Keep the printed path to reopen it later.

```bash
set -euo pipefail
demo=$(mktemp -d)
export FABRIC_HOME="$demo/state"
echo "$FABRIC_HOME"
cd "$demo"
mkdir source
echo original > source/note
base=$(fabric workspace create project --path source --json | jq -er .version)

for name in a b; do
  initial=$(fabric workspace fork project --revision "$base" --branch "$name" --json | jq -er .version)
  fabric workspace restore "$name" --revision "$initial" --path "$name"
  echo "$name" > "$name/note"
  fabric workspace save "$name" --base "$initial" --path "$name" --json > "$name.json"
done

a=$(jq -er .version a.json)
b=$(jq -er .version b.json)
fabric workspace restore a --revision "$a" --path review
cat review/note
```

After reviewing the saved version, advance the project. A second accept against the old base fails. Both forks remain available.

```bash
accepted=$(fabric workspace accept project --base "$base" --branch a --candidate "$a" --json | jq -er .version)
if fabric workspace accept project --base "$base" --branch b --candidate "$b"; then
  echo "unexpected stale acceptance" >&2
  exit 1
fi
fabric workspace history project --json
fabric workspace restore project --revision "$accepted" --path final
test "$(cat final/note)" = a
test "$(cat source/note)" = original
```

## What the digests identify

Use the JSON `version` field for `--revision`, `--base` and `--candidate`. It binds the workspace name, snapshot, previous version and source reference. History returns the current version plus `versions`, oldest first. A fork's first record references its origin in `source`. An acceptance records the reviewed branch and version there. The `snapshot` field identifies the underlying Fabric manifest. Several versions can reference the same snapshot.

- `save` requires the current version. It captures the entire supplied directory under Fabric's capture policy. Stop writers first. The operator chooses the directory and vouches for its provenance.
- `accept` requires a direct fork of the specified base, with at least one subsequent version. Both heads must still match the supplied digests. Fabric re-reads the manifests and objects and verifies both restorations under the exclusive workspace store lock. It publishes the candidate's whole snapshot in one atomic history update. No live checkout is modified and no files are merged.
- An identical accept retry returns the recorded result while it is the target head. Starting another round requires a fresh fork of the new base. A stale branch can still be restored to inspect its changes.
- `restore` verifies a private staged copy and installs it with an exclusive rename. The parent must exist. Existing files, empty directories and dangling links at the destination are refused. A restore leaves history unchanged.

## Storage and trust

Workspaces live under `$FABRIC_HOME/workspaces` (default `~/.fabric/workspaces`). Use a dedicated, private state directory owned by your user, separate from the source. Workspace names contain 1 to 64 lowercase ASCII letters, digits, underscores or hyphens. Store access is serialized. A busy store can refuse another command. The daemon's job cleanup does not prune this store. Retain the whole directory, including the catalog, object store and histories. There is no automatic pruning yet.

Capture honors `.fabricignore` and Fabric's untracked secret filters. Tracked or stashed secret matches and links escaping the tree block publication. Both `create` and `save` refuse nested repositories that capture would omit or only partially preserve. They also refuse filtered files whose stored bytes differ from the working copy. The previous head stays unchanged. Capture a nested repository separately from its own root. Git capture writes private refs under `refs/fabric/` and includes repository history. Path filters cannot detect every credential. Use trusted local sources only. A failed capture can leave unreferenced objects on disk. Each Git capture uses a full bundle so a version can be verified independently.

Local history hashes detect accidental modification. A user with write access to the entire state directory could replace or roll back that history. This workflow provides local integrity checks without a managed runner's attestation. To submit a verified copy to a running local authority, restore it into a fresh directory and run `fabric managed import <directory>`. Use the returned snapshot ID for managed jobs. With `--json`, read `.snapshot.snapshot` from the import response. Keep managed output review and attempt verification in `fabric diff` and `fabric accept`.
