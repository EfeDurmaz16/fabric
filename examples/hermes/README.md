# Resume one Hermes conversation across two machines

E2B runs Hermes and fixes a Python function. Fabric saves the file and
a backup of the Hermes session, then verifies that E2B is gone before
starting Daytona. In the same Kanban run, Hermes recalls a random receipt
from the first message and adds a second function. Both tests must pass.

## Try it without credentials

[View demo runs](https://github.com/EfeDurmaz16/fabric/actions/workflows/hermes-demo.yml)
or fork Fabric and choose **Actions → Hermes demo → Run workflow** on your fork.
The run summary shows the same card and session before and after recovery.

From a Fabric checkout with Git, Bun and uv:

```sh
bash examples/hermes/try.sh
```

The first run downloads pinned sources. Two real Hermes processes use
scripted replies in separate local directories. No model login or sandbox
account is needed. Look for one session growing from two to four messages,
then both tests passing. Set `HERMES_OUTPUT=json` for raw events.
Dependencies stay in `~/.cache/fabric-hermes` by default.

## Use Sol or real sandboxes

`bash examples/hermes/try.sh local` makes two real GPT 6.2 Sol calls
using an active ChatGPT Codex login with access to that model. It keeps
both processes local. For a paid run, install Node 22 and pnpm 10.32.1. Use a dedicated test account for
each provider. Store only E2B_API_KEY and DAYTONA_API_KEY as unquoted
assignments in a private file outside the repository with mode 0600.
Unset inherited E2B and Daytona environment variables first.

```sh
bash examples/hermes/try.sh build
# Use the archive path printed by the build.
export HERMES_BUNDLE=/absolute/path/to/hermes.tar.gz
export PI_PROVIDER_FILE=/absolute/path/to/providers.env
PI_FREE_CONFIRMED=yes bash examples/hermes/try.sh live
```

Live mode requests one E2B and one Daytona sandbox for up to ten minutes
each. Only use synthetic data. Check the provider inventory after any error.
[Live results](session-live.jsonl) and [protocol details](SESSION.md)
cover a single successful rerun after [an extraction failure](session-pilot.jsonl).

## Earlier experiment with the model on the host

The remaining sections cover the separate file transfer baseline in `run.py`.

A disposable board dispatches a fixed arithmetic repair through a custom
worker lane. Fabric's TypeScript resolver leases a local slot first and
admits overflow only when explicitly enabled. The two model calls run
on the host. Only the allowlisted Python source and fixed checks run in
the sandboxes. No board, chat transcript or model credentials travel there.

The lane uses Capsule's artifact manifest and the sandbox SDKs directly.
The source writes calc.py, the host reads and verifies it, deletes the
source and checks HTTP 404. A cold target is created next. A warm target
is allocated before the edit. The host checks the active Hermes run and
claim again before restore, hashes the target bytes and tests a clean
patch independently. An absent Python interpreter means bytes-only
validation on the target. The host still runs Python. No arbitrary external
writes or automatic retries are permitted.

## Reproduce

Use Node 22, Bun, uv, Git and the sibling checkouts below. Commands start
at the Fabric repository root. Use only disposable test profiles.
The subscription paths require a valid local ChatGPT Codex login.

```sh
git clone https://github.com/NousResearch/hermes-agent.git ../hermes-stock
git -C ../hermes-stock checkout db230aed6d41b1bd3e48133980a7b491474c0bee
(cd ../hermes-stock && UV_PROJECT_ENVIRONMENT=.venv314 uv sync --frozen --python 3.14 --no-dev)
(cd sdk/typescript && bun install --frozen-lockfile && bun run build)
export PY="$(cd ../hermes-stock && pwd)/.venv314/bin/python"
export PILOT="$PWD/examples/hermes"
(cd ../hermes-stock && "$PY" "$PILOT/baseline/stock.py" normal saturation loss)
cd "$PILOT"
"$PY" run.py --fixture
"$PY" run.py --fixture --cancel
"$PY" run.py
```

For the cloud path set PI_PROVIDER_FILE to an owner-only regular file
(mode 0600) with E2B_API_KEY and DAYTONA_API_KEY assignments. Set
CAPSULE_PI_DIR to the absolute Capsule node_modules/.pnpm directory
resolving e2b 2.20.0 and @daytona/sdk 0.214.0. Set CAPSULE_CORE to
the built packages/core/dist/index.js. The reference checkout was
8e823ef0c0563224eb2f03cc8b373582d8e3971f. Each command below can incur
charges for two sandboxes. Verify credits before each invocation.

```sh
PI_FREE_CONFIRMED=yes "$PY" run.py --source e2b
PI_FREE_CONFIRMED=yes "$PY" run.py --source e2b --warm
PI_FREE_CONFIRMED=yes "$PY" run.py --source daytona
```

Do not retry an ambiguous create or delete. Inspect the provider inventory
for the reported owner first. This pilot uses one shared Node supervisor
for the batch and independent tool-free Hermes calls. It does not migrate
a running model, prove conversation continuity or provide production
exactly-once delivery. The stock agent has tools and a different prompt.
Do not interpret timing differences as a scheduler speedup.

## Observations

All comparisons use gpt-6.2-sol through the ChatGPT Codex session. See
[stock](baseline/records.jsonl), [adapter](results.jsonl) and [edit pilots](pilots.jsonl).
The stock CLI finished 4/4 cards. Normal took 20.169 s. Two serial cards
took 55.618 s. Killing the managed executor after the edit left its local
directory intact. Hermes reclaimed the same card in 6.908 s and finished
32.419 s after loss. Stock did not run a cross-provider failover.

The adapter finished 7/7 cards, including 3/3 cloud transfers. Local alone
took 7.472 s. Each cloud row includes a concurrent local model call. Both
leases are reserved up front. The cloud executor starts after model output.
The failure timer starts before requesting deletion, including confirmed
absence. Total goes from card creation through both accepted results.

| Source to target | Target setup | Delete | Restore | Python green | Total |
| --- | ---: | ---: | ---: | ---: | ---: |
| E2B to Daytona cold | 10.025 | 0.582 | 11.290 | 11.370 | 21.750 |
| E2B to Daytona warm | 2.088 | 0.497 | 1.131 | 1.219 | 14.782 |
| Daytona to E2B cold | 1.305 | 1.591 | 3.738 | 4.134 | 13.646 |

Seconds. Warm setup precedes the loss timer and includes at least 0.972 s
of checkpoint wait after allocation. Source and target provisioning varied.
Mixed three-run nearest-rank p50/p95 for total was 14.782/21.750 s,
restore 3.738/11.290 s and green 4.134/11.370 s. Each configuration
has only one sample. These are descriptive order statistics only.
All six sandbox IDs returned 404. Seven validated model calls reported
3697 input and 91 output tokens. No second model call for restore.
No invoice or stock token totals were captured. The cancellation fixture
checks board revocation locally. The stale claim check runs after completion.
No concurrent stale cloud write, external side effect, history transfer
or equal-capacity paired comparison was demonstrated.

## Evidence for a CV

* Built a Hermes Kanban worker adapter using Fabric placement and Capsule
  artifact manifests to verify Python edits across E2B and Daytona.
* Verified three live transfers in both directions, replayed patches in
  clean workspaces and confirmed deletion of all six sandboxes.
