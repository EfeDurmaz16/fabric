# Sync alone

`fabric-sync` moves a working tree between machines without a node, a pairing or a job: push it to a directory, over SSH or through Herdr Network, pull it onto another machine. It carries what `git push` leaves behind, staged and unstaged changes, untracked files and the caches such as `node_modules`, and it leaves `.env` and every other secret-shaped untracked or ignored file where it is. It is the store half of Fabric used on its own, so a tree it moves is captured and restored by the same code a suspend and a resume run.

The name is a working name, like Fabric's; a rename changes it in one place.

## What travels

A push captures the tree with the store's capture ([what moves](../start/what-moves.md) has the full table):

- Commits, branches, the index and the working tree: a git bundle plus two private commits, one for the index and one for the working tree. Your own refs and index are not touched.
- Untracked files, and ignored files that are nobody's cache: your work.
- Caches by class: `node_modules`, `.pnpm-store`, `.venv`, `target` beside a `Cargo.toml`, `dist` and `build` beside a `package.json` or a Python project, `.next`, `.turbo`, `__pycache__` and the other tool caches. A sync has no node to measure a toolchain, so every cache travels as your files, byte for byte, modes and times included.
- Left behind and named: `.env`, `.env.*`, `*.pem`, `*.key`, `id_rsa` and the rest of the secret list, wherever they lie, every pattern of `.fabricignore`, and every `secret_patterns` entry of `.fabric/env.toml`. A cache that file declares under `[[cache]]` keeps its class, as a suspend keeps it. A secret that is tracked or stashed is in git history already; it travels with the history, and the push names it.

A pull onto another platform warns about each cache with native Node addons (`*.node`) built for the first one.

## Install

From the first release on, `brew install EfeDurmaz16/tap/fabric-sync`, or the `fabric-sync-<target>.tar.gz` archive from GitHub Releases, checked as the [README](https://github.com/EfeDurmaz16/fabric#install) checks `fabric`'s ([Releases](../release.md)). Until then, build it:

```sh
cargo build --release -p fabric-sync --locked
cp target/release/fabric-sync /usr/local/bin/      # any directory on the PATH
```

For an SSH target, the same binary must be on the remote machine's `PATH` (or named by `FABRIC_SYNC_REMOTE`): `ssh` starts `fabric-sync serve` there for each sync and it exits after it. There is no daemon.

`ssh` runs with `-o BatchMode=yes` unless the run may prompt (no `--json`, no `--non-interactive`, no nonempty `CI`, and standard input and standard error are terminals), so a host key to accept or a password fails the sync with exit 83 instead of waiting on a prompt. Add the host to `known_hosts` and use a key for scripts.

## Herdr Network

With a paired peer and a version of [Herdr Core](https://github.com/herdrdev/herdr-core/blob/87897769d249586853732804463d7932d8b5fcde/docs/commands.md#hc-stream) that supports `hc stream`, use `herdr://machine/absolute/store`. The peer needs Git and `fabric-sync`. The machine name must start with a letter or digit and contain only ASCII letters, digits, dots, underscores and hyphens. Use a private directory owned by the remote user.

```sh
fabric-sync push herdr://mac/Users/me/private/store --name app
hc stream --on mac -- fabric-sync pull /Users/me/private/store --name app --tree /Users/me/private/fresh
hc stream --on mac --cwd /Users/me/private/fresh -- cargo test
```

The store holds snapshots. Restore to a separate empty directory before running tests. A pull from a Herdr URL works in the opposite direction. The client starts `hc stream --on MACHINE -- fabric-sync serve PATH` with literal arguments. Set `FABRIC_SYNC_HC` to a local executable path and `FABRIC_SYNC_REMOTE` to a remote executable path if needed. Herdr controls peer access. Only use trusted peers and inspect the history and files before sharing them.

## A first sync

On the first machine, from the top of the tree:

```sh
fabric-sync push box:sync
```

On the second machine:

```sh
fabric-sync pull box:sync --name app --tree ~/code/app
```

The target is a directory on the remote machine, here `~/sync` on `box`, that holds a store and one head per tree name. The name is the tree's directory name unless `--name` gives another. Standard output carries the snapshot id and nothing else; the summary is on standard error, here for the second push of the bench tree below:

```text
pushed app to box:sync: 2313 files, sent 0.2 MiB of 5.3 MiB (2 of 2012 objects, 99.9% already there)
left behind: .env
```

A second push sends only missing objects. In a directory test with 2,313 files, ten tracked edits and one dependency change required two new objects. The existing `bytes_sent` counter includes the full serialized manifest and the stored object bytes. A directory report looks like this.

```json
{"outcome":"pushed","sync":{"bytes_sent":174325,"files":2313,"hit_ratio":0.9990059642147118,"left_behind":[".env"],"name":"app","objects_needed":2012,"objects_sent":2,"snapshot":"<SNAPSHOT>","snapshot_bytes":5543843,"snapshots":1,"tracked_secrets":[],"warnings":[]}}
```

For SSH, add `sync.wire.sent_bytes` and `sync.wire.received_bytes` to measure application traffic in both directions. This includes all frames through the final reply. SSH encryption and connection setup are outside these counters. From 0.3.0, compatible peers automatically [compress push metadata](../delta-transfer.md#ssh-push-metadata). Set `FABRIC_SYNC_INCREMENTAL=0` on either end to disable it.

## Targets

| Target | Means |
|---|---|
| `/Volumes/Backup/sync`, `./sync` | A directory on this machine, made by the first push |
| `box:sync`, `me@box:~/sync` | `~/sync` on `box`, over `ssh`, as `scp` reads it |
| `ssh://me@box:2222/srv/sync` | `/srv/sync` on `box`, port 2222 |

A word whose first `:` comes before any `/` is an SSH target; write `./name:with-colon` for a local directory with a colon in its name. The host goes to `ssh` after `--`, so no host is read as an option. `FABRIC_SYNC_SSH` names another `ssh` program.

## Rules that keep your work

- **Pushes take turns.** A push moves the target's head only if this tree has seen it: pulled it or pushed it. A push from a tree that has not is refused with exit 84 and `target_moved`; pull first, or pass `--force` to drop what the target holds (it stays in the target's store). Two pushes to one target at once do not wait for each other: the one that finds the target's store locked fails with `store_busy` and `retryable: true`, over SSH as for a directory; run it again.
- **A pull never writes over a tree it did not make empty.** A pull onto an absent or empty directory restores into it. A pull onto a tree with content is refused with exit 84 unless `--replace` is given; then the new tree is restored beside it and put in place by a rename, and the old tree is kept beside it as `<tree>.fabric-sync-previous` until the next replacing pull writes its new tree. Files that never travel, such as the old tree's `.env`, are then only in that directory, and the pull names them in a warning.
- **A pull cut anywhere leaves no half tree.** The tree path holds the old tree or the whole new one. A pull killed while copying or restoring leaves the old tree as it was; one killed between its two renames leaves the old tree aside and the new one whole, and the next sync of that tree finishes the rename first. Each case is a crash test: the process kills itself with `SIGKILL` at the point.
- **A copy cut anywhere resumes.** A snapshot enters a store only after every object it names arrived and hashed to its id; the next sync sends only what is still missing.

## Commands

### `fabric-sync push`

Capture a tree and push it to a target. `--tree <PATH>` (default `.`) is the tree, the top level when it is a repository; `--name <NAME>` its name on the target; `--force` moves the target's head even when this tree has not pulled it. A repository in the middle of a rebase, a merge or a conflict is refused (`workspace_busy`), as a suspend refuses it.

### `fabric-sync pull`

Pull a tree from a target onto a directory. `--tree <PATH>` (default `.`) is the directory to write; `--name <NAME>` the tree's name on the target; `--replace` replaces a tree with content and keeps the old one beside it. A pull of the snapshot the tree already holds writes nothing and answers `unchanged`.

### `fabric-sync serve`

Answer one sync on standard input and output. `ssh` runs it on the target machine; you do not run it yourself. Standard output carries the protocol, so `--json` is a usage error here.

### `fabric-sync help`

Print the help of a command, the same text as `fabric-sync <command> --help`.

Every command keeps [the CLI contract](../cli-contract.md): standard output only for the answer, `--json`, one error shape with a stable reason, help with examples. Exit codes: 0 done, 1 failure, 2 usage error, 83 the SSH side could not be started or stopped answering, 84 refused without `--force` or `--replace`.

## State

This machine's side keeps a store and a small file per tree under `FABRIC_SYNC_HOME`, else `$XDG_DATA_HOME/fabric-sync`, else `~/.local/share/fabric-sync`. The store is a `fabric-store` store like a node's; the tree file holds the job id the tree syncs under and the last snapshot it pushed or pulled.

## Known limits

- **No node link yet.** v1 syncs to a directory and over SSH only. A paired Fabric node's authenticated link is not a target: the node's RPC carries chunks for a job it owns, and sync has no job or lease there. A target that speaks to a node is a follow-up.
- **Large manifests.** Manifests over 4 MiB use the original publish request. Every sync still builds or reads a complete manifest.
- **Stores only grow.** Neither store forgets old snapshots yet; their objects are shared, so a store grows by what changed, not by the tree's size each time. A `gc` command is a follow-up.
- **A pull survives a killed process, not a power loss.** Restore runs without a flush per file (the store's `ProcessCrash` durability), so a power loss during a pull can leave files whose bytes did not reach the drive; a node's resume flushes them.
- **Large untracked files stop a push.** An untracked, not ignored file over 64 MiB is refused, as a suspend refuses it; ignore it or commit it.
- **No harness session.** The agent's session files (`~/.claude`, `~/.codex`) do not travel; a Fabric job move carries those.
- **Same path rules as a move.** Paths are not rewritten. A tree restored at another path works for the tree itself; tools that recorded absolute paths in a cache (a `.venv`'s scripts) keep the first machine's path.

## Experimental local watcher

From the repository root, give the example three existing, separate local directories. Use a dedicated destination and state directory outside the source. For example, with your project in `~/code/app`:

```sh
mkdir -p ~/backup/app ~/sync-state/app
cargo run --locked -p fabric-sync --example watch -- ~/code/app ~/backup/app ~/sync-state/app
```

It pushes immediately, then checks names, sizes and modification times for up to 2,048 entries every second. The poll skips `.git` and never descends into symlinks. After a change it waits for one stable poll. Each push uses the normal full capture, secret policy and head checks, sending only missing objects plus manifests. The sample taken before each push lets the next poll notice edits made during it.

Even an idle tree gets a full push after 60 seconds to cover missed edits, Git-only changes and larger trees. Both stores grow. Changes undone between checks may never be saved. Use trusted, stable directories. Stop with Ctrl-C. A failed push stops the example, so resolve the error and restart it. For a pull, set `FABRIC_SYNC_HOME` to the third directory and use the second as the target.
