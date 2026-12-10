# Cost of proving a process group is gone

This follows the [managed handoff experiment](../README.md). Same Mac,
same two local TCP/TLS daemons, separate homes, 64 KiB repeated bytes,
new scripted session with the work package. No model traffic. A finished
CLI command does not establish that the destination started running.

## Guard profile

Reproduce on macOS with `python3 probe.py` in this directory. The
[20 independent probes](probe.jsonl) measure wall time in microseconds.
Each starts and reaps a sleep process in its own process group, checks
that the group is gone and keeps one writable temporary file open while
the two lsof queries run. The measurements include process startup.
These probes are separate from the Fabric runs. Do not sum their medians
to estimate handoff time.

| Probe | Median µs | p95 µs |
| --- | ---: | ---: |
| BSD ps selection of the empty group | 4628 | 24604 |
| Kernel check for the missing group | 13 | 46 |
| Full process table after the empty selection | 36982 | 105927 |
| Darwin file descriptor writer query | 87537 | 97279 |
| All holders of one rollout file | 316484 | 403084 |

An [earlier probe](discovery.jsonl) measured the time for selection and
the full table together. In that run their combined median was 33475 µs.
These numbers vary with host load and the open files on the system.

The executor already queries a specific group on Darwin. After an empty
selection, it now accepts absence only for exit code 1, empty output and
diagnostics, a valid group above 1 and a matching ESRCH from the kernel
for the whole group. Signal zero sends no signal. A surviving descendant
keeps the group present even when the leader has died. Ambiguous answers
still fall back to the full table. The strict portable handoff checks and
the full Codex holder scan remain unchanged.

## Handoff runs

From each revision run the [same fixture](../README.md) twice per profile.
For the release profile use the repository settings including fat LTO.

```sh
CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 \
  cargo test --locked --release -p fabric --test e2e warm_managed_handoff -- --ignored --nocapture
```

| Trial | Restore p50 / p95 | Agent read p50 / p95 | Confirmed p50 / p95 | Confirmed < 1 s |
| --- | ---: | ---: | ---: | ---: |
| [debug-940cad48](debug-940cad48.jsonl) | 868.974 / 1112.584 | 930.515 / 1206.166 | 934.764 / 1219.767 | 25/40 |
| [release-d208f616](release-d208f616.jsonl) | 583.825 / 684.007 | 621.303 / 745.140 | 622.719 / 746.088 | 40/40 |
| [release-940cad48](release-940cad48.jsonl) | 678.830 / 892.037 | 723.836 / 979.987 | 729.520 / 981.432 | 38/40 |
| [abba-d208f616](abba-d208f616.jsonl) | 698.410 / 1283.019 | 755.916 / 1405.803 | 756.677 / 1406.733 | 35/40 |
| [abba-940cad48](abba-940cad48.jsonl) | 714.812 / 884.783 | 766.422 / 947.659 | 767.666 / 949.122 | 40/40 |

Each row pools two 20 job runs, using nearest rank p50 / p95 milliseconds.
The JSON lines preserve the individual trial and run numbers. Compare
`debug-940cad48` with the previous [debug evidence](../README.md) only
with care. The additional debug trial ran during two fat LTO builds.
It missed the target and was slower than the earlier observations.

The first two release rows ran after each binary was built, under varying
host load. The initial release comparison favors the baseline. Once both
builds finished, we ran the compiled test binaries directly in A, B, B, A
order with A at d208f616 and B at 940cad48. Each invocation used
`--ignored --exact continuity::warm::warm_managed_handoff --nocapture`.
The ABBA rows use those four runs only, in chronological order per binary.
The same fixture calls the CLI from its own build directory. Use a distinct
Cargo target directory per checkout so the two builds cannot replace
each other's binaries.

Across **all 80 release samples per revision**, the confirmation median
increased from 664.059 to 760.081 ms. The p95 decreased from 1038.853 to
962.770 ms, with 75 and 78 confirmations under one second respectively.
The candidate had a worst case of 1385.970 ms. The ABBA median also rose
slightly. The guard microbenchmark shows the specific cost avoided for a
reaped group. A general end to end improvement cannot be attributed to
this change from these noisy distributions. Even on this local fixture,
the subsecond target is an observation, not a guarantee.

The rollout holder scan remains the most expensive isolated check here.
Restricting it to writable descriptors would change its safety contract.
