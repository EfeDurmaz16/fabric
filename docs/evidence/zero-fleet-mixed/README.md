# Mixed fleet on one Mac

Four local batches ran 100 scripted jobs each. The same ten runner positions
each received five CPU jobs (400,000 PBKDF2 rounds) and five waits (800 ms).
The authority and ten runner processes used loopback TCP with TLS. Every run
started fresh. No model, cloud account, credentials or provider bills were
involved.

## Reproduce

From the repository root with Python 3 and a built Fabric binary:

```sh
python3 scripts/mixed_fleet.py target/debug/fabric
python3 scripts/mixed_fleet.py target/debug/fabric --adaptive-first
```

Each run invokes `fabric run fleet.toml --follow --json` once. The driver
checks job uniqueness, success, runner identity, and the digest of the shared
input and each distinct goal in the expected workspace. It then removes the
daemons and temporary homes. Output checks and inspection are outside the
timed interval.

Both policies reserve up to two slots per runner (2 CPU, 1 GiB RAM and
16 GiB disk budget, 1 CPU and 512 MiB RAM per attempt). These are scheduler
limits. All processes share one Mac. The sole policy change is
[`adaptive_load_milli = 1500`](../../managed-jobs.md#reduce-concurrency-under-load)
on each runner. At host load 1.5 or higher, or without a load reading,
the adaptive limit is one. Jobs are pinned to keep the routing identical.

## Results

macOS 27.2.1, debug binary 0.1.0, SHA256
`54adea507a18748d6961370939d37e852d8cc7852da7373a21155a95755c8704`.
Times are seconds. Load is the one minute host value sampled at submission.

| Order | Policy | Load | CLI wall | Queue p95 | First input read | Busy slots (s) | Unused slots (s) | Work CPU (s) |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | Fixed | 14.62 | 19.499 | 14.752 | 0.550 | 296.767 | 81.054 | 6.512 |
| 2 | Adaptive | 30.88 | 10.901 | 8.496 | 0.462 | 85.380 | 129.336 | 5.901 |
| 3 | Adaptive | 26.22 | 13.725 | 10.926 | 0.617 | 103.272 | 166.085 | 5.968 |
| 4 | Fixed | 21.92 | 9.003 | 6.400 | 0.447 | 126.258 | 42.971 | 5.824 |

All 400 outputs passed and no job retried. Peak simultaneous grants on
each runner were two under fixed capacity and one under adaptive capacity.
The faster policy changed when the order reversed. These runs verify the
cap under contention. They cannot establish a speedup, a cost reduction or
how the policy behaves when the load drops below the threshold.

* Wall time starts immediately before CLI invocation and includes following
  the jobs. First input read is the first fixture timestamp after reading
  the snapshot file. Setup, import and pairing happened before submission.
* Queue p95 is the 95th of 100 creation to first grant intervals from
  `fabric inspect JOB --timings --json`.
* Busy slot seconds sum grant to end intervals, including waits. Unused
  slot seconds are 20 times submission to last attempt end minus busy
  slot seconds, including withheld capacity.
* Work CPU counts only time spent by the scripted workload after reading
  the input. Daemon, client and interpreter startup CPU are excluded.
