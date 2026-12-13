# Prepare one Capsule route

Skip this guide for local work. [Install the preview](fleet-install.md) and
use `fabric init` and `fabric doctor` there. The optional setup below creates
a separate authority with one local slot, a dedicated primary and a spare.
It does not change an existing node or submit work.

## Prepare the adapter

Use Node 22 or newer, Git and a private directory outside your project.
Keep the preview binaries and scripts together. Obtain the Linux x86-64
preview from the same trusted build, verify its archive and revision as
in the install guide, and keep the extracted executable. The guest needs
a compatible Linux runtime. Pin the SHA-256 of the **executable**, not
the archive.

The preview ships the actuator, but you must supply a trusted local build
of [Capsule at 2de4a789](https://github.com/EfeDurmaz16/capsule/tree/2de4a789614fd95c87a20404857ca8dfae684bb0).
In a clean checkout of that revision, use the package manager pinned in
its `package.json` (pnpm 10.32.1). Building can fetch dependencies. Keep
the build and dependencies in place for the authority.

```sh
pnpm install --frozen-lockfile
pnpm --filter "@capsule-sdk/bridge-worker..." run build
```

Before loading credentials, point `CAPSULE_DIR` at that checkout. Run
the following from the root of the trusted Git project you want to work
on. The resolver checks the tracked revision and imports the built bridge
and SDK to find the required exports. It does not attest the build output.

```sh
FABRIC_CAPSULE_ENTRIES=$(fleet-ready-bridge.sh "$CAPSULE_DIR") &&
  export FABRIC_CAPSULE_ENTRIES
```

## Create a dedicated home once

Use a new, short, absolute path with an existing parent. Reserve loopback
ports 17601 and 17602 for the worker relays. Replace the example values.
Use an exact Codex version and a model name supported by both local Codex
and Vercel AI Gateway. Keep secrets outside the project and shell history.

```sh
export FABRIC_HOME="$HOME/.fleet-pair"
export FABRIC_LINUX_BINARY=/absolute/path/to/linux/fabric
export FABRIC_LINUX_SHA256=REPLACE_WITH_APPROVED_BINARY_DIGEST
export FABRIC_CODEX_VERSION=0.172.0
export VERCEL_ORG_ID=team_REPLACE
export VERCEL_PROJECT_ID=prj_REPLACE
export FABRIC_DASHBOARD_CAPSULE_MODEL=REPLACE
fleet-ready.mjs --setup
```

Setup uses short-lived loopback Fabric nodes to generate three identities
and pair the authority with the two reserved ports. It writes the exact
pool, slots, worker configuration and local key digests under the new
home. It refuses an existing path, including a partial setup. Inspect a
failed setup before retrying with a fresh path. Never reuse these identities
elsewhere. Copy the printed `export FABRIC_DASHBOARD_CAPSULE_PRIMARY=...`
into your shell. This is a public node ID.

The generated [overflow policy](warm-capacity.md) sets one active route,
a 500 ms wait, a declared 4 GiB disk minimum and a ten-minute lease. Confirm
the disk assumption with your operator. The spare supports existing
recovery flows. A single-start automatic plan cannot spend a second start
on a replacement. Fixed placement and legacy explicit overflow have their
own rules. For different settings use the
[manual operator guide](../examples/trusted-worker-enrollment/capsule-vercel.md).
The check below accepts only the generated configuration.

## Check before starting the authority

Load a short-lived **development** project OIDC credential into
`VERCEL_OIDC_TOKEN` in the authority shell using your normal secret manager.
Keep the home, primary, model, team and project variables set. Run the
following from the project root.

```sh
fleet-ready.mjs
```

The default check is read only. It needs a Git commit, checks both peer
addresses, node key digests, private file modes, route settings, adapter
paths and the local Linux digest. It compares the token's unverified team,
project, environment and expiry claims against the requested route. The
credential needs more than eleven minutes remaining at lease request time.
The check does not verify the signature, worker reachability, port
availability, account permissions, guest compatibility, model access or
budget. It never imports the provider modules or starts a node.

After a successful check, start the **fresh** authority in the same shell.
Keep it running. Restarting an existing authority can resume paid work.
Refreshing the token in another shell does not update a running authority.

```sh
fabric serve --listen 127.0.0.1:0 --wire tcp-tls
```

In a second shell, use the same preview, project, home, primary and model.
Keep the provider credential in the authority shell only.

```sh
fabric init --check
fabric doctor --model "$FABRIC_DASHBOARD_CAPSULE_MODEL"
fabric dashboard
```

These commands check the local login and model catalog and open the panel.
Follow [plan and approve](fleet-console.md) only when authorized to spend.
Review the entire staged source, objectives, model and route before approval.
A live test still needs to confirm a grant, guest login, successful model
turn and independent cleanup. To stay local, return to your original node
without the dashboard Capsule variables.
