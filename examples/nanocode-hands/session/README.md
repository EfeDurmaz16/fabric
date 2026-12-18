# Resume a Nanocode session with a new hosted Hand

A first Rust process runs one tool on E2B. The tool writes a module with a fresh 128 bit random marker. The host checks the bytes, saves a Fabric receipt, flushes the Nanocode turn and deletes the sandbox. The process exits. A second Rust process opens the same session. The host restores the module to Daytona, reads it back and verifies it before running a second tool that adds a function and tests both functions.

The [Nanocode Hands trait](https://github.com/nanocodexyz/nanocode/blob/3696f9d069d909a8cd77fb647b86383547f956df/crates/runtime/hands/src/host.rs) has five operations. The example calls all five through a Code Mode tool. The separate remote Code Mode WebSocket executor is outside this example.

| Operation | Check |
| --- | --- |
| status | Bind one session to one Capsule lease through the Fabric resolver. |
| run | Match the session, step, tool and empty input. Allow one native action per process. |
| get | Read only answer.mjs and verify the expected content and digest. |
| put | Accept only a verified source receipt. Verify the target by reading it back. |
| release | Delete the workspace, check absence and reject subsequent lease lookup. |

The orchestrator, receipt and Nanocode SQLite store stay on the host. By default a loopback server scripts model responses. It checks the original tool result in the reconstructed messages before asking for the second tool. Only the explicit `--gateway` flag enables inference. The provider order is fixed. This is a planned handoff of one small file between turns. It does not demonstrate arbitrary commands, process migration, a coordinator crash, recovery halfway through a tool or fencing external writes.

## Local run

Start in the Fabric root. Use Node 24, pnpm 10.32.1, Bun, a Rust toolchain with edition 2024 support and a C compiler. The build script extracts a pinned Nanocode revision to a private scratch directory and adds an example there. It does not edit the checkout.

```sh
scratch=$(mktemp -d)
git clone https://github.com/nanocodexyz/nanocode.git "$scratch/nanocode"
git clone https://github.com/EfeDurmaz16/capsule.git "$scratch/capsule"
git -C "$scratch/capsule" checkout --detach 8e823ef0c0563224eb2f03cc8b373582d8e3971f
(cd "$scratch/capsule" && pnpm install --frozen-lockfile && pnpm --filter '@capsule-sdk/ai...' run build)
(cd sdk/typescript && bun install --frozen-lockfile && bun run build)
export CAPSULE_PROVIDERS="$scratch/capsule/packages/ai/dist/fleet.js"
export HAND_BIN="$scratch/build/target/debug/examples/hand_session"
cd examples/nanocode-hands/session
./build.sh "$scratch/nanocode" "$scratch/build"
node --test ../*.test.mjs gateway.test.mjs
node run.mjs
```

Local mode uses separate private directories and a temporary SQLite store. The host rejects a revoked restore before writing and checks the session ID, two process IDs, exact operation order and durable turn counts. The scratch build remains available for another run.

## Optional live run

This creates billable resources. Confirm the budget before running. Create a private file owned by your account with mode 0600, one unquoted E2B_API_KEY and DAYTONA_API_KEY assignment per line. Keep the file outside the repo. Use scoped test accounts. Do not export those keys. Use a trusted directory without .env files.

```sh
export CAPSULE_PI_DIR="$scratch/providers"
npm install --prefix "$CAPSULE_PI_DIR" --ignore-scripts e2b@2.20.0 @daytona/sdk@0.214.0
export PI_PROVIDER_FILE="$HOME/.config/fabric/pi-providers.env"
PI_FREE_CONFIRMED=yes node run.mjs --live
```

One E2B base sandbox and one Daytona EU sandbox have five minute lifetime limits and blocked internet access. The Capsule local callback hosts the E2B SDK adapter. No fallback or second provisioning attempt is allowed. Check both independent GET 404 lines. On ambiguous creation or cleanup, inspect the owner metadata in the corresponding account before retrying. Provider credentials stay in the Node parent. The fixture, Rust child and guests receive no cloud keys.

## Optional model inference

Use a test project with a current VERCEL_OIDC_TOKEN in the parent environment. Both commands below can incur model charges. Run only the mode you need. Each invocation permits at most four [Gateway Messages API](https://vercel.com/docs/ai-gateway/sdks-and-apis/anthropic-messages-api) requests, with at most 512 output tokens per request and no automatic fallback.

```sh
# Local workspaces with inference
node run.mjs --gateway
# One fresh cloud pair with inference
PI_FREE_CONFIRMED=yes node run.mjs --live --gateway
```

Nanocode uses its Claude wire adapter for both turns. The loopback bridge routes the synthetic message history to openai/gpt-5.4-nano and converts each validated provider reply to an event stream. The adapter model label is not the inference model. Only the Messages transcript is forwarded. The local system prompt, credentials, user files and absolute paths are excluded.

Each turn requests one specific Code Mode action and a short final answer. Before Daytona can start, the second model call to the tool must include the exact marker from the first turn as a comment. The host checks that the saved tool ID, result and final answer were replayed unchanged. The marker is never added to the new task or its tool schema. The model must recover it from history. This tests context continuity under constrained tool use, not autonomous code generation. A failed request, missing marker, unexpected operation or incomplete response stops the test.

## Live run with GPT 5.4 nano

On 2026-12-18 the second Nanocode process reopened the same local session. Before the Daytona sandbox existed, the model returned the exact 128 bit marker generated on E2B. The host then restored the module, verified its contents, ran the fixed edit and tests on Daytona, and checked that both turns were durable. Both providers returned 404 after deletion.

[Console output](gateway-run.txt) from one completed run at [2be3769d](https://github.com/EfeDurmaz16/fabric/tree/2be3769df8ae42bb59bf082a54dbebf97fddd03a/examples/nanocode-hands/session). The four Gateway requests used 1,124 input and 176 output tokens. An earlier attempt stopped after the first tool because the old test required a literal final answer. The current test checks a complete response, successful native operation and exact replay of the prior response.

| From the first release request to the durable second turn | Duration (ms) |
| --- | ---: |
| Delete E2B and confirm absence | 464 |
| Gateway request for the second tool call | 1035 |
| Create Daytona sandbox | 2197 |
| Check Daytona identity and isolation | 449 |
| Gateway request for the final answer | 933 |
| Remaining work including restart, transfer, verification, execution and persistence (by subtraction) | 886 |
| Total | 5964 |

The restored file passed readback at 4844 ms. Gateway timings include the network round trip. The 3996 ms outside those two requests includes provider operations. The initial E2B setup and final Daytona cleanup are outside this interval. The provider work lines in the log overlap model requests. This is one planned handoff between turns with fixed placement.

## Observed run with scripted responses

One live run on 2026-12-18, in milliseconds. The timer starts at the first release request after the first turn is durable. It ends when the host receives the second release request after durable turn count verification. The file milestone includes transfer, hashing and destination readback.

| Milestone | Elapsed ms |
| --- | ---: |
| E2B deletion confirmed | 510 |
| Restored bytes verified on Daytona | 3821 |
| Second turn durable | 4004 |

Daytona creation took 2382 ms within that interval. The first E2B creation took 696 ms before the interval. Final Daytona deletion took another 2446 ms. Both providers returned 404. This single observation is not a percentile or an SLA.
