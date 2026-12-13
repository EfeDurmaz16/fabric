# Recover two Fabric workers with a local Daytona emulator

Run 100 scripted jobs, kill two workers after their checkpoints, and verify the
outputs after replacement. The experiment uses real Fabric processes on one
Unix host. The Daytona API and session stream run locally. No model account,
provider key, or public endpoint is needed.

## Run

Use adjacent Fabric and Capsule checkouts on the local `codex/daytona-proto`
branches. The [sample run](sample.json) used Capsule commit
`29ded4c2e9ece461e3a8956a77371aff929176f2`, Node 26.7, pnpm 10.32.1,
Git and the Rust toolchain for this repository. From the Fabric root:

```sh
cd ../capsule
pnpm install --frozen-lockfile --ignore-scripts
pnpm --filter '@capsule-sdk/daytona...' --filter '@capsule-sdk/bridge-worker...' run build
cd ../fabric
node --test examples/daytona-fleet/*.test.mjs
node examples/daytona-fleet/prove.mjs > /tmp/daytona-report.json
```

After setup, rerun just the last line. Optionally pass the absolute path to
the Capsule checkout as the first argument to `prove.mjs`. Cargo compiles
the test binary on the first run. A failed assertion exits with an error.

## What happens

1. [The driver](prove.mjs) starts one loopback HTTP emulator. The
   [Fabric test](../../crates/fabric/tests/e2e/placement/fleet_capsule/dual_loss.rs)
   generates a temporary manifest and runs `fabric run fleet.toml`. Eight
   steady slots handle 98 jobs. Two jobs have explicit replay safe Capsule
   routes with separate replacement identities. The automatic route permits
   only one paid start, so it cannot demonstrate this replacement path.
2. [The actuator](actuator.mjs) uses Capsule's SQLite lease records and the
   pinned Daytona SDK to create and list emulated sandboxes. It drops one
   successful create reply before the pool sees it. A label lookup recovers
   the owned sandbox without another create. Exact ID reads check ownership
   and confirm removal independently of any toolbox endpoint.
3. [The relay](session.mjs) carries real Fabric TCP/TLS traffic over a
   simulated text channel. Both primary processes receive SIGKILL after
   checkpoint acknowledgement. Four bytes written on each after the cut
   are intentionally lost. A stopped sandbox still exists. The fault injector
   removes it and the actuator verifies absence before reporting exit 42.
4. The replacements resume the same jobs. One start is deliberately
   refused before creating a resource, then retried. The test checks the
   outputs, stages 50 pairs, resubmits the manifest to check job identity
   and requires zero remaining sandboxes. See the
   [original fault experiment](../../docs/evidence/fleet-dual-loss/README.md).

## Read the report

| Check | Sample |
| --- | ---: |
| Verified outputs | 100 of 100 |
| Superseded attempts | 2 |
| Creates recovered by label | 1 |
| Sandboxes created / released / remaining | 4 / 4 / 0 |
| Kill to replacement running, eu label | 2,506 ms |
| Kill to replacement running, us label with injected refusal | 6,788 ms |
| Submission to output verification | 15,749 ms |

The per-job clock starts immediately before the kill signal and ends at the
replacement's first running journal event on the same host. The total excludes
compilation and pairing. The region names are labels. These timings measure
the local fixture only. Provider cost is unknown and recorded as `null`.

## What still needs a live test

The client only accepts a loopback emulator. The next step is to run a single
worker from a pinned Linux snapshot through the real [Daytona session
API](https://www.daytona.io/docs/en/typescript-sdk/process/), check bidirectional
streaming under load and disconnect, and confirm deletion by sandbox ID.
Real snapshot startup, network restrictions, warm spares, regional capacity,
model execution and billing all remain untested.
