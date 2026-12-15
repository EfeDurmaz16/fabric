# Fluid placement lab

The largest measured saving came from the existing Rust placement path.
For 1,000 decisions over synthetic probes it requested 41,549,760 bytes,
down from 63,949,760. Keep the experimental filters out of the daemon.
They return eligibility bits and cannot explain or rank a decision.

## Reproduce

Run from the repository root with Python 3 and the repository Rust toolchain.
The first command uses only rustc and the standard library. The second
builds the locked release of fabric-core and also counts allocations on
macOS with the existing [A/B counter](../scripts/perf-ab/counters.c).

```sh
python3 scripts/fluid-lab/run.py
python3 scripts/fluid-lab/run.py --place
python3 scripts/fluid-lab/run.py --place --simd --zig --metal
```

The optional flags work independently. `--simd` uses rustup's nightly
toolchain for **all** Rust filters so the scalar and portable SIMD builds
use the same compiler. Placement always uses the project toolchain.
`--zig` expects Zig 0.15.2 on PATH. `--metal` requires Swift and a Metal
device with at least 32 lanes per SIMD group. A requested method that
cannot run fails the command. Capture stdout for JSON Lines.

## What a batch measures

[Kernel v1](../scripts/fluid-lab/workload.rs) assigns 64 candidates to each
job, matching [the journal limit](../crates/fabric-core/src/managed/placement.rs).
For zero-based job `j` and candidate `c`, compute the following.

```text
x = ((64 * j + c + 1) * 2654435761) mod 2^32
pass = (x & 7) == 0 and ((x >> 8) & 15) >= 2 + j % 8
mask[j] = sum(2^c for passing candidates c)
checksum = sum((j + 1) * mask[j]) mod 2^64
```

| Jobs | Passing candidates | Checksum |
|---:|---:|---|
| 100 | 532 | `14a90c190a978180` |
| 1,000 | 5,252 | `a0c05ef7244adb80` |
| 10,000 | 52,500 | `bd7065eee6faa600` |

Bits 0 through 2 encode no answer, stale evidence and missing Codex.
Bits 8 through 11 encode free GiB. This deliberately regular workload
clears the three flags only for lanes 7, 15, ..., 63. Filter inputs repeat
every 64 jobs. The [Rust filters](../scripts/fluid-lab/filter.rs) also
check all flag values, disk values and four-bit thresholds on uniform and
mixed rows outside timing.

The [placement harness](../scripts/fluid-lab/place.rs) constructs
distinct jobs, matching probes and synthetic node identities with some
shared first bytes. It calls the production [place function](../crates/fabric-core/src/managed/place.rs),
reads the eligible set and drops the full decision inside the timer.
This includes duplicate checks, reasons and ranking. All other hard
requirements are satisfied. Routing and locality estimates are disabled.
The mask comparison checks eligibility alone. The
[placement tests](../crates/fabric-core/tests/managed_place.rs) cover
ordering, exclusions and duplicate identities.

All methods use five warmups, 101 timed batches and sorted sample
indices 50, 95 and 99. Inputs and output storage are prepared in advance.
Writing masks is timed. Every batch is checked against the scalar result
outside timing. The lab exercises sequential in-memory decisions, with
no peer RPC, queue, journal commit, grant, job execution or cloud work.

## Observations on 2026-12-15

Apple M5 Pro, macOS 27.2.1 arm64, rustc 1.97.1 for placement,
rustc 1.100.0-nightly (420ed2a0c) for filters, Zig 0.15.2 and
Apple Swift 6.4.4. Values are elapsed microseconds per **batch**.
The machine was shared with other builds. Treat the timings as a local
sample. Baseline and changed runs were separate and unpaired.

| Production placement | Jobs | p50 | p95 | p99 |
|---|---:|---:|---:|---:|
| Before | 100 | 353.917 | 438.084 | 459.375 |
| Changed | 100 | 252.625 | 271.250 | 314.000 |
| Before | 1,000 | 3,881.709 | 4,681.083 | 4,876.333 |
| Changed | 1,000 | 2,697.708 | 3,348.250 | 5,269.833 |
| Before | 10,000 | 39,341.958 | 45,454.958 | 46,390.250 |
| Changed | 10,000 | 22,856.750 | 27,120.958 | 27,612.375 |

The initial 1,000-job p99 increase did not repeat in four further pairs.
Each pair ran both binaries in succession, alternating which ran first.
The median of the four 1,000-job p99s was 4,581 µs before and 2,545 µs
after. At 10,000 jobs the median p50 fell from 36,809 to 24,729 µs.
One pair reached about 86 ms p99 on both builds. Repeat on an idle
machine before drawing a tail-latency conclusion. To reproduce the
baseline, keep the harness fixed and use the preceding version of
`crates/fabric-core/src/managed/place.rs` for the release build.

| Per 1,000 decisions | Before | Changed |
|---|---:|---:|
| Allocation calls | 76,710 | 71,710 |
| Cumulative requested bytes | 63,949,760 | 41,549,760 |

The counter subtracts a process running one 100-job batch from one
running eleven with identical setup. It includes reallocations and
reports cumulative requests, independent of peak resident memory.
The previous identity vector grew five times per decision. A 256-byte
prefix table now rules out duplicates on misses. Hits still compare
the full identity against earlier probes. The worst case remains quadratic
within 64 probes. An unanswered probe now allocates room for exactly
one reason. A strict price policy can still append a second reason
and cause a reallocation. This corpus has 32 unanswered probes per job.

| Filter only | p50, 100 | p50, 1,000 | p50, 10,000 | p95, 10,000 | p99, 10,000 |
|---|---:|---:|---:|---:|---:|
| Rust scalar source | 1.125 | 11.333 | 114.375 | 249.542 | 595.833 |
| Rust bitset build and query | 4.292 | 49.000 | 469.459 | 602.375 | 724.125 |
| Rust prebuilt bitset query | 0.083 | 0.708 | 7.209 | 7.375 | 7.458 |
| Rust portable SIMD | 1.042 | 10.334 | 110.250 | 115.583 | 124.833 |
| Zig | 1.125 | 11.417 | 123.459 | 288.083 | 329.250 |
| Metal dispatch through completion | 136.375 | 142.333 | 170.125 | 211.333 | 224.458 |
| Metal GPU time only | 7.833 | 12.042 | 49.875 | 50.250 | 50.375 |

Rust and [Zig](../scripts/fluid-lab/compare.zig) allow automatic
vectorization. The bitset query excludes packing four disk bit planes
and one eligibility mask. Rebuilding them for fresh probes lost at all
three sizes. [Metal](../scripts/fluid-lab/metal.swift) uses shared buffers
and one synchronous dispatch per batch. Its GPU-only time omits the
submission and wait costs paid by a caller. No result here supports
adding a GPU dependency or reusing stale facts across placements.
