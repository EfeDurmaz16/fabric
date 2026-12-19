# Two Codex edits through HarnessAgent v2

For the separate 30-check experiment with **no model calls**, see [session placement and worker loss](PLACEMENT.md) or [repeat it with the Rust scheduler](DAEMON.md).

Run the same two repairs directly or through a local Fabric daemon. Both paths use
[HarnessAgent v2](https://ai-sdk.dev/docs/ai-sdk-harnesses/harness-agent), a local
World, and the [Capsule session pool](https://github.com/EfeDurmaz16/capsule/pull/398).
The two tasks fix small regressions seeded in excerpts of the
[Azure](https://github.com/EfeDurmaz16/capsule/blob/3bc3ed3/packages/azure/src/azure-container-apps-adapter.ts)
and [Daytona](https://github.com/EfeDurmaz16/capsule/blob/3bc3ed3/packages/daytona/src/daytona-adapter.ts)
adapters. Only the affected function is sent to each agent. Both outputs must
match the original code byte for byte. No agent output is executed.

## Setup

Use Node 24, Git, pnpm 10.32.1 and Fabric 0.3.0 on macOS or Linux.
From this directory, build the unpublished Capsule package separately.

```sh
export FABRIC_BIN="$(command -v fabric)"
"$FABRIC_BIN" --version
cap="$(mktemp -d)/capsule"
git clone --filter=blob:none https://github.com/EfeDurmaz16/capsule.git "$cap"
git -C "$cap" fetch origin refs/pull/398/head
git -C "$cap" checkout --detach 1779f7450f843dfcefec9bfddad680cec700d451
(cd "$cap" && pnpm install --frozen-lockfile && pnpm --filter '@capsule-sdk/ai...' build)
export CAPSULE_AI="$cap/packages/ai/dist/index.js"
npm ci --ignore-scripts
npm test
node replay.mjs
```

The tests and fixed-output replay make no model or cloud calls. The replay uses
ten pairs with alternating order to measure local coordination overhead.
Keep the Capsule checkout until the experiment ends.

## Live runs consume model quota

Run only on trusted machines. Use a compatible Codex model. The local mode
uses a narrow custom HarnessV2 adapter with the installed Codex CLI and its
existing login. It runs only these two prompts with workspace writes allowed.
It accepts a single verified output per temporary directory. This is a benchmark
adapter, not a general sandbox. Use Codex CLI 0.172.0 for the recorded setup.

```sh
export CODEX_MODEL=gpt-6.2-sol
node live.mjs --local --smoke
```

For a comparison, run the following **instead** of the smoke command. It
includes the two smoke jobs and eight measured jobs. Run on an idle machine.

```sh
node live.mjs --local --compare > local.jsonl
node report.mjs local.jsonl
```

The optional `--vercel` mode uses the official
[Codex adapter](https://ai-sdk.dev/providers/ai-sdk-harnesses/codex) and AI Gateway.
It requires a scoped VERCEL_OIDC_TOKEN and a permitted gateway model ID with its
provider prefix. The session resolver passes network transformations through.
This mode creates **two billable sandboxes** in iad1 with a ten minute timeout
each. Use `node live.mjs --vercel --smoke` for two jobs or
`node live.mjs --vercel --compare` for ten. Compare arms within a mode only.
The billing limit is not a dollar cap. Provider retries may consume more requests.
Keep the printed sandbox names and confirm both absence checks. Reconcile any
uncertain creates or interrupted cleanup in the provider console.

## What the comparison measures

Direct runs both jobs concurrently and writes each verified file to a disposable
checkout. Fabric starts a private authority, admits both jobs via ACP, tracks
progress, previews a combined patch and accepts it only after both jobs succeed.
An owner-only temporary directory holds the Unix socket. The host handles only
the two fixed goals, once each, and retains provider credentials. The daemon
does not receive the model key. A separate test checks a failed job leaves
the checkout untouched. A direct caller could add its own equivalent gate.

The temporary World is deliberately discarded at shutdown. Its process-local
key cannot resume after a restart. No cross-host placement, continuity or cost
savings are tested. On Vercel the host binds one VM to each task, with fresh
working directories per turn. Reuse is only for these trusted inputs.
The ACP adapter does not advertise native session resume.

## Local pilot, 17 December 2026

Run `node report.mjs pilot.jsonl` to recompute the results. Batch and job IDs
were removed. One cold Fabric check took 18.462 s. The following two paired
observations used the same Mac, CLI, ChatGPT access, requested gpt-6.2-sol,
low effort, and two parallel slots. All ten edits passed.

| Order | Direct | Fabric | Fabric minus direct |
| --- | ---: | ---: | ---: |
| Direct first | 17.964 s | 28.412 s | +10.448 s |
| Fabric first | 17.403 s | 17.756 s | +0.353 s |
| Mean | 17.683 s | 23.084 s | +5.400 s |

The mean difference outside the overlapping CLI window was 1.086 s.
The window starts just before the first CLI launch and ends on the last
CLI exit. It includes startup, tools and network time. It cannot isolate model
latency. A single Daytona repair took 27.105 s. Local build and test work
overlapped the pilot. The comparison was too small and noisy to infer a
general speed difference. The pilot used a temporary unencrypted local World
with fixed task data. The example now supplies a temporary encryption key.

A separate ten-pair replay measured 729 ms median paired overhead without
Codex. It includes daemon setup, new processes, polling, isolated workspaces
and combined acceptance. It is not a scheduler microbenchmark. This pilot
does not measure developer time, whole-project correctness or production demand.

## Vercel pilot, 17 December 2026

The official Codex adapter 2.0.2 ran Codex 0.172.0 on two Vercel sandboxes
in iad1 with a temporary local World, Capsule's pool and AI Gateway.
Both arms requested openai/gpt-5.4-nano with low effort. The cold Fabric
batch took 27.075 s. It verified and applied both repairs together.

| Cold batch interval | Wall time |
| --- | ---: |
| Before first generate call, including VM creation | 1.719 s |
| First generate start to last generate end | 24.659 s |
| After last generate, including reads and acceptance | 0.696 s |

The two VM create calls took 425 ms and 438 ms in parallel. The middle
interval includes bootstrap, tools, inference and network time. The last
interval includes 319 ms for preview and acceptance. Do not add overlapping
timings. The local pilot measures a different boundary and model.

We stopped during the first direct batch. The Daytona edit passed after
120.042 s in generate. The Azure turn was cancelled. Both VMs had HTTP 429
entries in their Codex logs while the host had no 429 exception. The run
stopped on operator interrupt and both sandbox lookups returned 404.
There is no complete matched pair and no remote speed or cost estimate.

[Sanitized partial trace](./vercel-partial.jsonl) replaces sandbox names with
slot numbers and omits job IDs. The trace contains successful file checks
and cleanup, not internal retries. The reporter rejects this incomplete trace.
For a complete comparison use `node report.mjs vercel.jsonl` on stdout
from a single successful `--vercel --compare` run.

After this pilot we added a 60 second generate limit for these two short
fixtures and cancel the sibling on failure. A timeout requests cancellation
of the durable turn. Cleanup still destroys the sandbox. This guard was
tested offline. Retries inside Codex can still happen before the limit.
