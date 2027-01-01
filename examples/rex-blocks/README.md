# Fabric blocks for Rex

Give two coding tasks to Rex and review both changes in one patch. Run both
Codex agents locally or let Fabric place one on Daytona. People and agents
can inspect the same batch. All commands after `open` call a block method. They never
type into a terminal. The blocks run Fabric through a small Python bridge.

## Try it on a Mac

You need Rex in Applications or ~/Applications, Git, /usr/bin/python3 and
a signed in GitHub CLI (`gh auth login`) for the prebuilt download. Run
this from any directory. It opens the three blocks in a separate Rex
session and previews two sample goals. No Codex login, model calls or
cloud account are needed for the preview.

`--connect` adds a host named **Fabric** to your synced Rex host list.
Omit it to keep the setup local with no host registration.

```sh
(set -o pipefail; curl -qfsSL https://raw.githubusercontent.com/EfeDurmaz16/fabric/6e9d2886c8afbd0d81b990d32d810f1f5481cc10/examples/rex-blocks/install.py | /usr/bin/python3 -I - --connect)
```

In Rex choose **Connect Host > Fabric** and select the printed session.
Jobs shows the plan. Fleet has two local slots. Review stays empty until
you run a job and request a diff. Starting jobs uses your Codex account.

The installer adds `~/.local/bin/fabric-rex`, an agent skill under
`~/.agents/skills/fabric-rex` and a private node, helper, sample repo and
state under `~/.local/share/fabric-rex`. It leaves Rex.app, your Rex
configuration and any system Fabric binary alone. Rerun the command to
reopen the sample and keep its current batch. A conflicting manual install or host is never replaced.

### What gets downloaded

* The [installer](https://raw.githubusercontent.com/EfeDurmaz16/fabric/6e9d2886c8afbd0d81b990d32d810f1f5481cc10/examples/rex-blocks/install.py) fetches a pinned Fabric checkout into a temporary directory. To use your own trusted checkout, run `/usr/bin/python3 -I examples/rex-blocks/install.py --connect` from its root.
* Fabric v0.5.0 lacks the preview guard. The installer checks the SHA256 and revision of the [Mac bundle](https://github.com/EfeDurmaz16/fabric/actions/runs/53156327256). These artifacts expire on April 1, 2027. If unavailable, the installer tries a locked Cargo build. Set `FABRIC_REX_BIN` to use a trusted compatible binary instead.
* For a Rex server older than API 64 on Apple Silicon, the installer downloads the signed preview from Superlogical, checks its SHA256 and Apple signing identity, and copies only its server helper. Intel Macs need a Rex build with Lua blocks installed.
* [Daytona](DAYTONA.md) requires separate provider and runtime setup. The sample stays local.

## Run your own tasks

Start at the root of a trusted, clean Git repository. Use independent goals.
Sign in to Codex with ChatGPT and put codex in /opt/homebrew/bin or
/usr/local/bin. If needed, add ~/.local/bin to PATH in your current shell.
Review the goals, files and Git HEAD before starting. Both local and
Daytona submissions check the staged files with `--expect-batch`. The
working copy stays clean until you accept a patch.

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
R="$HOME/.local/share/fabric-rex/bin/rex"
"$R" -S "unix://$HOME/.local/share/fabric-rex/rex.sock" block inspect "$JOBS_BLOCK" --json
"$R" -S "unix://$HOME/.local/share/fabric-rex/rex.sock" block call -b "$JOBS_BLOCK" jobs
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
