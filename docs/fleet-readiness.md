# Prepare one Capsule route

Skip this guide for local work. [Install the fleet bundle](fleet-install.md) and
use `fabric init` and `fabric doctor` there. The optional setup below creates
a separate authority with one local slot, a dedicated primary and a spare.
It does not change an existing node or submit work.

## Prepare the adapter

Use Node 22.19 or newer, Git and a private installation outside the
project. The [bundle](fleet-install.md) includes the Linux x86_64 guest,
its SHA-256 digest and the built
[Capsule bridge](https://github.com/EfeDurmaz16/capsule/tree/6c95e51a8f434219d1447bd18f819998999398d8).
Keep them together. Setup checks the bundled bridge and Sandbox SDK in a
separate process without your credentials.

For an existing manual installation, the original overrides still work.
Set `FABRIC_CAPSULE_ENTRIES` from `fleet-ready-bridge.sh "$CAPSULE_DIR"`
for a trusted build of the pinned checkout. To use a different compatible
guest, set both `FABRIC_LINUX_BINARY` and `FABRIC_LINUX_SHA256` to its
absolute path and verified executable digest.

## Create a dedicated home once

In a fresh shell at the project root, choose one credential route.

- For a development project token, load `VERCEL_OIDC_TOKEN` using your secret manager.
- For [CI federation](../scripts/capsule_vercel_worker.md), unset that variable.
  Set `CAPSULE_VERCEL_OIDC_TOKEN_FILE` to a private absolute file and
  provide `AI_GATEWAY_API_KEY` separately. Have the CI issuer atomically
  replace the file before expiry. The bridge renews compute access on demand.

Use a new, short, absolute path with an existing parent. Reserve loopback
ports 17601 and 17602 for the worker relays. Replace the example values.
Use an exact Codex version and a model name supported by both local Codex
and Vercel AI Gateway. Keep secrets outside the project and shell history.

```sh
export FABRIC_HOME="$HOME/.fleet-pair"
export FABRIC_CODEX_VERSION=0.172.0
export VERCEL_ORG_ID=team_REPLACE
export VERCEL_PROJECT_ID=prj_REPLACE
export FABRIC_DASHBOARD_CAPSULE_MODEL=REPLACE
fleet-ready.mjs --setup --check
```

The command checks credential metadata before creating the home, then
checks the saved route against the newly generated identities. It never
starts a cloud worker or contacts a model. Leave
`FABRIC_DASHBOARD_CAPSULE_PRIMARY` unset until setup succeeds.
For offline pairing without credentials, run `fleet-ready.mjs --setup`
alone and [check the route](#check-an-existing-route) later.

To opt into the [forecast decision rule](fleet-forecast.md), set
`FABRIC_FORECAST=1` for the setup command and follow that guide.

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

## Check an existing route

Skip this repeat check immediately after `--setup --check`. Otherwise,
keep the home, primary, model, credentials, team and project variables set.
Run the following from the project root.

```sh
fleet-ready.mjs --check
```

The standalone check (also the default without flags) is read only.
It needs a Git commit, checks both peer
addresses, node key digests, private file modes, route settings, adapter
paths and the local Linux digest. In development mode it compares the token's unverified team,
project, environment and expiry claims against the requested route. The
credential needs more than eleven minutes remaining at lease request time.
The check does not verify the signature, worker reachability, port
availability, account permissions, guest compatibility, model access or
budget. In CI mode it checks assertion metadata and loads the trusted
bridge and SDK in a separate process with an empty environment to verify
the necessary exports. No exchange occurs. The standalone check never starts a node.

## Start the authority

After a successful check, start the **fresh** authority in the same shell.
Keep it running. Restarting an existing authority can resume paid work.
Refreshing the token in another shell does not update a running authority.

```sh
fabric serve --listen 127.0.0.1:0 --wire tcp-tls
```

In a second shell, use the same bundle, project, home, primary and model.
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
