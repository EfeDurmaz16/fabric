# Fabric recovery with Vercel Workflow

This example runs a second implementation of Fabric's recovery contract using the actual Workflow SDK and its Local World. It runs without a Vercel account. The workflow independently accepts a checkpoint, issues a replacement attempt and fences stale publications. It never calls the Fabric daemon.

## Run

From this directory with Node 22.13+, Bun, Git and the repository’s Rust toolchain installed:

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

The first Workflow test submits commands through private SDK hooks and kills a local worker process with SIGKILL. The replacement reads the same synthetic bytes and hash. The Rust authority test restarts and replays the daemon authority. The separate two-daemon test verifies Git workspace restoration with a fake Codex harness.

The Workflow host restart test creates a real Git repository with staged, unstaged and untracked changes. It captures and publishes a native Fabric snapshot, then acknowledges only its BLAKE3 manifest ID in Workflow. The driver waits for that acknowledgment, kills the Node host with SIGKILL and removes the source workspace. A second Node process reopens the same disk-backed Local World and continues the original run. It selects a new worker, restores the Fabric snapshot with full store verification and compares Git HEAD, status, staged and unstaged patches, and untracked bytes. Both tests keep the six-outcome recovery contract above.

The restart test builds the small Rust fixture automatically. To use a pre-built binary or write a JSON proof record, set `FABRIC_CHECKPOINT_BIN` or `FABRIC_RECOVERY_RECEIPT`, respectively. Run just the restart fixture with `bun run test -- restart.integration.test.ts`.

The Workflow child uses IPC rather than an HTTP server. The crash occurs after the acknowledgment is observed. Workflow can retry a stream write when the host stops before recording step completion, so the driver reads by logical sequence and ignores older replayed frames. Hosted World durability, real remote placement, native harness continuity and failures before acknowledgment require separate tests.
