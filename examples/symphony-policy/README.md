# Timing a second worker

Two separate tests exercise different decisions. The Fabric daemon chooses
when to request capacity after a steady slot is denied. The pinned Symphony
experiment owns its provider lifecycle, so it calls the Rust timer example
to decide when to prepare a replacement. Installing Fabric alone does not
change Symphony. The bridge patch is for the experiment only.

## Local placement

Run from Fabric on a machine that allows local sockets.

```sh
cargo test --locked -p fabric --test e2e compare_overflow_policies -- --ignored --nocapture
```

Real CLI and daemon, scripted Codex and Capsule. Each batch runs two
four second tasks with one steady slot. Only task two can overflow.
Measure approval through both successes, polling at 50 ms. Review and apply
are checked separately. The seeded case runs three previous performance
batches before timing. Pool fallback is five seconds.

## Live recovery

Use the [pinned Symphony setup](https://github.com/EfeDurmaz16/symphony-fabric/blob/06ea33cc0d1fc6349ee6d9f3a6e3428e9b330357/LIVE.md)
including its local prerequisites, isolated ChatGPT profile, provider
configuration and Codex archive. Skip its benchmark commands and image
ledgers. Running the loop below uses three E2B and three Daytona guests
and six Sol turns. Use a disposable clone and check both accounts for
cleanup if interrupted. Never publish the runs directory.

```sh
set -e
fabric=$PWD
cargo build --locked -p fabric
cargo build --locked -p fabric-core --example reserve
export FABRIC_BIN="$fabric/target/debug/fabric"
demo="$fabric/examples/symphony-policy"
git clone https://github.com/EfeDurmaz16/symphony-fabric "$fabric/target/policy-lab"
cd "$fabric/target/policy-lab"
git checkout --detach 06ea33cc0d1fc6349ee6d9f3a6e3428e9b330357
git apply "$demo/bridge.patch"
mkdir -p runs
sh bench/build-stop.sh "$fabric"
for p in auto-cost auto-performance auto-balance; do
  python3.14 "$demo/compare.py" --live "$p"
done
python3.14 "$demo/report.py"
```

All arms use cold guests and the same issue. Cost waits for the resume
request after confirmed source deletion. Performance starts Daytona at
the first turn. Balance subtracts median cold target setup from median
source ready to checkpoint time. Training uses the previous B trace
(excluding its measured snapshot creation) then cost and performance.
The historical source used a prepared runtime. Timing starts at runtime
readiness. The bridge waits for resume authorization before the second
turn, even when files are prefetched. This test always forces a loss.
A standby could be wasted if the source survives.

## Observations on December 22, 2026

One measurement per configuration, no distribution estimate. The direct
daemon test and the live recovery test measure different things.

| Local policy | Previous batches | Approval to both successes | Simulated starts |
| --- | ---: | ---: | ---: |
| cost | 0 | 8.437 s | 0 |
| performance | 0 | 6.584 s | 1 |
| balance | 0 | 8.509 s | 0 |
| balance | 3 | 8.564 s | 0 |

The initial balance prototype waited 2.081 s, opened an extra worker and
finished in 8.466 s. The revised heuristic waited up to 5.273 s and reused
the steady slot. This avoids a launch in this fixture. Balance does not
minimize wall time here.

| Live policy | Total | Restore | Verified | Daytona seconds | Estimated compute USD |
| --- | ---: | ---: | ---: | ---: | ---: |
| cost | 86.374 s | 10.405 s | 14.466 s | 12.433 | 0.002241 |
| performance | 76.747 s | 0.608 s | 4.787 s | 18.477 | 0.002341 |
| balance pilot | failed | unavailable | unavailable | unknown | unknown |

Restore and remote verification start at confirmed E2B absence. Total
includes cold setup and cleanup. The first two runs produced the same edit
digest, verified session history, accepted the patch and confirmed both
deletions. From opened until deletion requested, multiply CPU seconds by
$0.000014 and GiB seconds by $0.0000045 using [E2B](https://e2b.dev/pricing)
and [Daytona](https://www.daytona.io/pricing) rates. These estimates exclude
billing boundaries, storage, transfer, credits and the model subscription.

The balance pilot requested 4086 ms from medians of 13399 and 9313 ms.
The callback ran after 5412 ms. The synchronous model relay can delay
Node timers. The first turn completed but no checkpoint was recorded.
Both cleanup acknowledgements were missing. The E2B guest was removed
separately with a confirmed 404. Daytona listed no guests. The patch now
retries cleanup and checks absence independently. The pilot is excluded
from training and successful run costs.
