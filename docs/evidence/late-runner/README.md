# Taking queued work on runner arrival

On one arm64 Mac, an authority and two TCP/TLS runner daemons used
scripted Codex processes. The authority had no fixture secret. Runner A
had one slot. After A reported running, another job waited for capacity.
An idle runner B with the secret then connected inbound. No fresh
submission or operator command changed the managed journal.

The clock starts **after B's ping returns**. The first fixture has two
seconds left at that point. The second runs for two seconds from the first
observation of its running state. The client polls at 25 ms intervals.
Remaining makespan ends when both have reported success. The authority
must record exactly one attempt and placement per job. The separate
regression test holds A until B has actually finished an unpinned job and
checks an earlier pinned job still waits for A.

| Build in execution order | Observed running (ms) | Both finished (ms) | Second job ran on |
| --- | ---: | ---: | --- |
| Anchor | 2337 | 4650 | B |
| Candidate | 106 | 2472 | B |
| Candidate | 111 | 2274 | B |
| Anchor | 2190 | 4356 | A |

[Raw observations](samples.jsonl) came from a single alternating run on a
busy development host using rustc 1.97.1, unoptimized, with debug symbols
off. Two samples per build show overlap for this fixture only. These
numbers exclude pairing, provisioning, model inference and checkpoint
transfer. They do not establish a production latency percentile.

Anchor source: `451de12ea086cc36ca4dadbe38fc53b2416919a3`, with the
test-only patch `069e0a25`. Candidate source: `136796d70022679b23f219befa8692dbd70d6315`
before rebasing onto `338546de`. Rebased candidate `17e73ebf` differs
from the measured source only in Cargo.lock (serde 1.0.230 instead of
the yanked 1.0.229). To reconstruct the original measured source from
the PR after a rebase, apply the changes in `17e73ebf` under crates/
on the anchor.

From separate clean anchor and candidate checkouts, use distinct Cargo
target directories. In the anchor checkout build the e2e binary with the
same test features. Keep its absolute path for the second command.

```sh
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=1
cargo test --locked -p fabric --test e2e --no-run
export FABRIC_AB_ANCHOR="$PWD/target/debug/fabric"
# In the candidate checkout with the above environment:
cargo test --locked -p fabric --test e2e placement::late_runner_makespan -- --ignored --exact --nocapture
cargo test --locked -p fabric --test e2e placement:: -- --test-threads=2
```

Each measurement starts with `BACKFILL ` followed by a JSON object.

## Admission after a partial probe

The timing measurements above predate resource budgets. To reproduce the
separate correctness check, run:

```sh
cargo test --locked -p fabricd --lib backfill_cannot_park
```

The test uses the real authority and journal with scripted probe decisions.
A job needs 1000 CPU millis. Its only suitable runner is full and then
stops answering. A peer with 500 CPU millis passes the advert checks.
Before the fix, admission reported success and parked the job without a
grant. The test now checks that the revision is unchanged, the operation
remains accepted and there are no attempts. A later peer with 1000 CPU
millis receives exactly one grant. This test simulates the missing reply.
The separate daemon test above exercises real session arrival.
