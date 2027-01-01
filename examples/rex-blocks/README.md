# Fabric blocks for Rex

Give two coding tasks to Rex and review both changes in one patch. Run both
Codex agents locally or let Fabric place one on Daytona. People and agents
can inspect the same batch. All commands after `open` call a block method. They never
type into a terminal. The blocks run Fabric through a small Python bridge.

## Run from an installed checkout

Start at the root of a trusted, clean Git repository. Use independent goals.
Check the plan and Git HEAD before starting. This uses your Codex subscription.
The working copy stays clean until you accept a patch. Build Fabric from
this checkout. Both local and Daytona submissions use `--expect-batch` to
check the staged files against the plan before admitting any jobs.

```sh
fabric-rex open
fabric-rex fleet
fabric-rex plan --goal "Fix route.py and run test_route" --goal "Fix retry.py and run test_retry"
```

Set B to the full batch ID returned by the plan. Each command returns JSON.
Read the exit code and the ok field. Use jobs with the explicit ID when more
than one agent is using the same checkout.

```sh
fabric-rex start "$B"
fabric-rex jobs "$B"
fabric-rex diff "$B"
fabric-rex preview "$B"
```

Wait for all outcomes to succeed. Review the combined patch and obtain
approval before passing its digest, not patch_digest, to the following command.

```sh
fabric-rex accept "$B" --digest "$DIGEST"
```

This applies the verified edits to the checkout. It does not commit them.
Use outcomes[].state for the attempt. The parent job can stay active after
the attempt succeeds. Run the project's tests. Fabric refuses dirty checkouts, conflicting patches
and stale approvals. Use the Fabric CLI directly for owner verification.
The node directory is ~/.local/share/fabric-rex/node. Do not run untrusted
verification scripts.

## One Mac slot and one optional Daytona slot

After [configuring the worker](DAYTONA.md), plan the two goals with
`fabric-rex plan --daytona --goal ... --goal ...`. Review what will leave
the machine before `fabric-rex start "$B" --allow-daytona`. Fabric assigns
the jobs. Use the same jobs, diff, preview and accept commands as above.

## In Rex

Select the Fabric host and open the session returned by the launcher. The
launcher reuses a healthy layout. Closing the UI does not cancel work.
Remote Control is not needed for the commands. If the app does not connect
automatically, choose Connect Host and select Fabric.

* Fleet shows the private node, estimated slots, Codex login, active jobs and
  any paired nodes. Press r to refresh. The estimate can lag live attempts.
* Jobs shows the plan or the most recent run. Press s then y after reviewing a
  plan. Jobs polls running work. Press r to refresh.
* Review shows the individual changes after diff. Press p to preview the
  current batch, scroll with j and k, then press a and y to accept. Large
  changes require CLI review. Press n to cancel a confirmation.

An agent can inspect the methods with the Rex CLI. The IDs come from open.

```sh
R="$HOME/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex"
"$R" -S Fabric block inspect "$JOBS_BLOCK" --json
"$R" -S Fabric block call -b "$JOBS_BLOCK" jobs
```

## Scope

Tested against Rex Server 1.1.0-preview.2, API 64, bundled with Rex for Mac
build 2512 in ~/Applications. Lua blocks are experimental. The user did not
need to restart the older default server. A separate Unix socket belongs to
this integration. The local Fabric node has two slots, binds to loopback and
uses Codex with gpt-6.2-sol. The default plan stays local. See [Daytona](DAYTONA.md) for opt-in overflow. Use only trusted projects and local Rex clients. The nested job
check in the launcher prevents accidental recursion, not direct socket access.
Plans, results and workspace snapshots remain in the user's private state.
The agent guide is [SKILL.md](SKILL.md). Install only for a trusted account.

## Local check

```sh
python3 -B -m unittest
luac -p blocks.lua
lua test_blocks.lua
```

The live check ran two independent fixes in a disposable Git checkout. Both
tests initially failed. Both Codex jobs were running in 19 observations over
10.367 seconds. The first observation with two successes was 12.152 seconds
after invoking start. A wrong digest was rejected. The approved patch matched
a clean independent replay and both tests passed. One local run, no cloud
or multi-machine performance claim.

## Recreate this installation

Build Fabric from the repository root with `cargo build --locked --bin fabric`.
Install the Rex preview above, sign in to Codex with ChatGPT and make sure
codex is on /opt/homebrew/bin or /usr/local/bin. From this directory, on a
fresh account, provision the private node before submitting any jobs.

```sh
set -eu
umask 077
h="$HOME/.local/share/fabric-rex"
r="$HOME/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex"
test ! -e "$h"
test ! -e "$HOME/.local/bin/fabric-rex"
test ! -e "$HOME/.agents/skills/fabric-rex"
mkdir -p "$h/bin" "$h/node" "$h/fabric_rex" "$HOME/.local/bin" "$HOME/.agents/skills/fabric-rex"
install -m 755 ../../target/debug/fabric "$h/bin/fabric"
install -m 755 fabric-rex "$HOME/.local/bin/fabric-rex"
cp SKILL.md "$HOME/.agents/skills/fabric-rex/"
cp bridge.py "$h/"
cp blocks.lua "$h/fabric_rex/blocks.lua"
printf 'return "%s/bridge.py"\n' "$h" > "$h/fabric_rex/path.lua"
echo 'rex.plugin{ name="fabric_rex", module="fabric_rex.blocks" }' > "$h/init.lua"
"$r" config check "$h/init.lua"
FABRIC_HOME="$h/node" "$h/bin/fabric" --json serve --listen 127.0.0.1:0 --wire tcp-tls > "$h/identity" &
pid=$!
while ! test -s "$h/identity"; do kill -0 "$pid"; sleep .1; done
kill -TERM "$pid"
wait "$pid" || true
python3 -c 'import json,sys; n=json.loads(open(sys.argv[1]).readline())["node"]["node"]; print(f"[runner_slots]\n\"{n}\" = 2")' "$h/identity" > "$h/node/authority.toml"
"$r" -S "unix://$h/rex.sock" server start --config "$h/init.lua" --state-dir "$h/server" --restore=false
"$r" hosts add Fabric "unix://$h/rex.sock"
```

The launcher starts this node when you open a project. If you restart Rex,
run open again. The server does not restore terminal sessions. Jobs and
batches are stored outside Rex and remain accessible by batch ID.
