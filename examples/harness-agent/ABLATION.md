# Reusing daemon slots for short checks

Use this when many small, independent checks can safely share a session. They must all belong to the same trust domain. Each check must be allowed to run on the local pool. The [daemon resolver](DAEMON.md) still supports individual sessions for unrelated work.

```ts
import { SpillHistory } from '@fabric-jobs/client/daemon-harness';

// Reuse across comparable batches on the same pools, or start cold.
const history = new SpillHistory();
const receipts = await resolve.runBatch({
  ids: [...checks.keys()],
  local: nodes.local,
  history,
  async execute(id, session, signal) {
    await checks.get(id)!.verify(session, signal);
  },
});
```

- Configure the resolver's trusted requirements for each check ID. Each call accepts 1 to 1024 unique IDs. Give each provider a unique name and match its capacity to the daemon. The callback must finish verifying a check before returning and honor cancellation.
- The authority grants slots. Within each slot the SDK takes the oldest eligible check and executes one at a time. A grant and its terminal journal entry cover a lane, not individual checks. Use the lane's check list for attribution. The host verifies final receipts in [daemon.mjs](daemon.mjs).
- A lost broker connection aborts the lane. A failing check cancels its siblings. Wait for the batch to settle and close the resolver in a finally block. Never mix tenants or rely on sharing a session to fence external side effects. The separate worker loss test uses the individual lease API.
- Without history a free slot takes the next eligible check. With history a remote slot stops when its estimated command time reaches the estimated time to drain the local queue. Each successful sample contributes half of the new estimate. This optimizes wall time, with no provider price input. The estimate treats local slots as free and ignores remaining in-flight time.

## Reproduce the comparison

Use the [same prerequisites](DAEMON.md#reproduce), Node 24.19 or later in the 24 series and a Unix host with rustc supporting edition 2024. No new npm dependency is required. The resident variant runs one ACP handler per runner in the host process. A small Rust relay is still started and supervised per grant. Session IDs, working directories, cancellation and broker channels remain independent. Each check still starts a separate Node process.

```sh
node placement.mjs --offline ablation > /tmp/offline.jsonl
node daemon-report.mjs /tmp/offline.jsonl
```

With explicit authorization for **paid compute**, replace `--offline` with `--live` and provide the credentials described in [setup](PLACEMENT.md#reproduce-without-a-model). One invocation creates one Vercel and one Daytona sandbox, each capped at ten minutes. Each arm runs the same 30 fixed Node programs, including 12 private cases on the two local slots. No model is used. Proxies and Rust daemons run locally. Only the command executions on the remote slots use the cloud.

Four rounds use [two orders and their reversals](orders.mjs). The baseline is the original per-check daemon path. Resident changes the ACP handler only. Batch also shares grants and moves selection within each lane to the SDK. Adaptive also enables the history gate, starting cold every round. No arm sees another arm's samples. Every daemon arm starts with a new authority. Timings exclude provisioning, one relay build and cluster setup. The settled column includes release and journal verification. FIFO uses the same warm slots without daemon bookkeeping.

## Live comparison, 18 December 2026

Run `node daemon-report.mjs ablation-live.jsonl` against the [raw output](ablation-live.jsonl) from commit `3a22e92a`. The workload SHA-256 matches the earlier [daemon trace](daemon-live.jsonl). The baseline below was rerun alongside the new variants. Averages are over four batches per arm. Each p95 is the 29th completion among 30 checks, then averaged over the rounds.

| Arm | Last output | Settled | First start | p95 | Remote checks over four rounds | Grants per round |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| FIFO | 1000 ms | 1001 ms | <1 ms | 697 ms | 24 | none |
| Original Rust path | 1990 ms | 2051 ms | 246 ms | 1908 ms | 35 | 30 |
| Add resident ACP | 1618 ms | 1677 ms | 206 ms | 1499 ms | 31 | 30 |
| Add batch leases | 966 ms | 1022 ms | 68 ms | 810 ms | 22 | 4 |
| Add duration gate | 897 ms | 951 ms | 72 ms | 838 ms | 15 | 4 |

| Change in sequence | Mean saved vs preceding daemon variant | Faster rounds |
| --- | ---: | ---: |
| Resident ACP | 372 ms (18.7%) | 4/4 |
| Batch leases | 652 ms (40.3%) | 4/4 |
| Duration gate | 69 ms (7.1%) | 3/4 |

The full path cut mean time to last output by 54.9% against the original daemon path. It beat FIFO in three rounds by 97, 213 and 159 ms and lost one by 55 ms. Last output averaged 10.3% earlier. Including final receipts reduced that advantage to 5.0%. The first check started later, p95 increased by 140 ms against FIFO and the last private check averaged 779 ms versus 612 ms. Fewer remote calls did not shorten every check.

The comparison measures the combined system, including changes in the command mix and network variability. These are incremental observations in this order, not independent effects or a general speed guarantee. The relay compiled once in 490 ms. Adaptive cluster startup averaged 147 ms. Including that startup on every batch would put adaptive at 1044 ms to last output versus 1000 ms for FIFO. Vercel in iad1 and Daytona in the EU took 627 ms and 3174 ms to provision concurrently. Both were kept warm for every arm. No cloud bill reduction can be inferred.

All 600 check results matched, including 240 restricted checks kept local. The four daemon variants verified 272 grants and terminal receipts. A separate interruption on the resident handler preserved two checks. The third exited with code 143 on Vercel and repeated on Daytona. Confirmation took 1840 ms, the next callback took 45 ms after confirmation, and end-to-end verification took 2649 ms. The obsolete save and result were rejected. Both sandboxes returned 404 within 40 seconds of starting provisioning.
