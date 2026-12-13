# Two Daytona sandboxes, one accepted result

A worker loses its connection but keeps running. A spare picks up the
checkpoint. Both finish. Which result does the coordinator accept?

In 30 trials on two private Daytona sandboxes in the EU, Fabric rejected
all 30 late completions. From the start of the interruption to the spare
running, the median was **538 ms** and p95 was **725 ms**. The spare was
warm with the checkpoint cached. The timer includes detection
and excludes provisioning, prefetch and model inference. The workload was
a script. This test covers Fabric outputs, not arbitrary external writes.

[30 trials](trials.csv) · [300 healthy probes](healthy.csv) · [Live setup and results](LIVE.md) · [Capsule worker pool](https://github.com/EfeDurmaz16/capsule/pull/394)

## Try the same failure locally

Use macOS or Linux with Git, Node 24, rustup and the native Rust build
tools. Start in an empty directory. No API key, model or paid resource
is needed. The first build downloads Rust dependencies.

```sh
git clone --single-branch -b codex/daytona-proto https://github.com/EfeDurmaz16/fabric.git
cd fabric
cargo build --locked -p fabric --bin fabric
node examples/daytona-fleet/local-partition.mjs
```

The command starts three temporary Fabric processes on loopback. It pauses
traffic without closing the connection, waits for the replacement to start,
then lets the old worker submit a conflicting result. It checks the exact
checkpoint, file digest, explicit rejection and unchanged winner before
printing the job ID and deleting temporary state. The local fixture simulates
the isolation signal. This checks the handoff logic without measuring Daytona.

## Add Capsule

From the Fabric root, install pnpm 10.32.1 and build the adjacent
[Capsule checkout](https://github.com/EfeDurmaz16/capsule/pull/394).

```sh
git clone --single-branch -b codex/daytona-proto https://github.com/EfeDurmaz16/capsule.git ../capsule
cd ../capsule
pnpm install --frozen-lockfile --ignore-scripts
pnpm --filter '@capsule-sdk/daytona...' --filter '@capsule-sdk/bridge-worker...' run build
cd ../fabric
```

For the paid experiment, go directly to [Run with a test account](LIVE.md#run-with-a-test-account).
The rest of this page covers a separate, free test.

## Recover two workers with a local Daytona emulator

Run 100 scripted jobs, kill two workers after their checkpoints and verify
their outputs. The emulator runs on one host and simulates provider requests
and session traffic. From the Fabric root with Capsule built above:

```sh
node --test examples/daytona-fleet/*.test.mjs
node examples/daytona-fleet/prove.mjs > /tmp/daytona-report.json
```

The [sample run](sample.json) used Capsule commit
`29ded4c2e9ece461e3a8956a77371aff929176f2`. Expect 100 verified outputs,
two superseded attempts and zero residual sandboxes. To use another
checkout pass its absolute path as the first argument to `prove.mjs`.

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

## Live proof

See [two live Daytona sandboxes](LIVE.md) for the separate paid experiment.
That path uses a custom Linux snapshot, real PTY sessions, one test job
and a prewarmed replacement. It checks the exact checkpoint identity, file
contents and absence of both resources. The local emulator remains the
default. No paid calls occur in the test suite.
