# Fabric recovery with Vercel Workflow

This example runs a second implementation of Fabric's recovery contract using the actual Workflow SDK and its Local World. It runs without a Vercel account. The workflow independently accepts a checkpoint, issues a replacement attempt and fences stale publications. It never calls the Fabric daemon.

## Run

From this directory with Node 22.12+ and Bun installed:

```sh
bun install --frozen-lockfile --ignore-scripts
bun run typecheck
bun run test
```

From the repository root:

```sh
cargo test --locked -p fabricd restart_from_acknowledged_recovers_onto_this_node_and_fences_the_old_runner
cargo test --locked -p fabric --test e2e partition::old_runner_sigkill_then_restart -- --exact
```

The Rust authority test and Workflow integration test both assert the six outcomes in [recovery-contract.json](recovery-contract.json). The shared contract covers stable job identity, the acknowledged starting checkpoint, a new attempt, stale publication rejection, exactly one accepted checkpoint and an idempotent retry after replacement. The same acknowledgment is safe to replay. A changed checkpoint or a new result from a retired attempt is rejected.

The Workflow test compiles and runs a real durable workflow. It submits commands via SDK hooks, reads the durable run stream and kills an actual local worker process with SIGKILL. It writes the acknowledged bytes into a fresh worker directory and verifies that the new process reads the same bytes and hash. The test driver injects worker loss and selects the replacement. The Rust authority test additionally restarts and replays the daemon authority. The separate two-daemon test verifies Git workspace restoration with a fake Codex harness.

The example keeps one small synthetic checkpoint in workflow history. Real workspace objects should stay in the Fabric checkpoint store and enter the workflow by verified reference. The test uses a private hook channel and exposes no HTTP endpoint. Production use would require authenticated runner commands, durable job-to-run binding, real placement and checkpoint storage. Coordinator process restart on the Workflow backend, a hosted World, real cloud or on-prem runners and native harness continuity are outside this test.
