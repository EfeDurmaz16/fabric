# One hundred jobs on ten local runners

[Raw observations](samples.jsonl) from one arm64 Mac running a debug build with Rust 1.97.1. Other builds ran on this machine. These observations illustrate how to read the report. They do not establish a timing budget.

## Recorded runs

Measured at `a4fd1cf1` on 2026-12-10. Every row verified 100 outputs with a six byte input and 890 total output bytes. The CLI replay returned the same job IDs.

| Trial | Journal ms | Jobs/s | Queue p99 ms | Launch p99 ms | Completion p99 ms | Slots occupied | Full test seconds | Full test average cores |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 12166 | 8.22 | 9560 | 716 | 10403 | 77.0% | 21.44 | 1.90 |
| 2 | 13416 | 7.45 | 10784 | 1043 | 11555 | 76.9% | 21.66 | 1.88 |

## Reproduce

Run from the repository root on macOS or Linux with Python 3.9 or later. The wrapper builds the test executable before it starts accounting. Each invocation creates fresh daemons and writes one JSON line to stdout after the test succeeds.

```sh
export CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2
python3 scripts/bench-fleet.py
```

One CLI command submits a pinned manifest to one authority and ten TCP/TLS runner processes on the same host. Every runner has one reserved slot. The scripted Codex executable reads a shared input, writes its assigned goal and sleeps for 300 ms. The test checks all 100 distinct outputs, verifies the assigned runner and nonoverlapping grants, then submits the same manifest again and checks for identical job IDs. There is no model traffic or cloud provisioning.

## Read the counters

* The authority clock measures elapsed time from first acceptance through last success. Queue runs from acceptance to grant, launch from grant to running, and completion from acceptance to success. Percentiles use nearest rank across jobs within a run.
* Each grant occupies one slot until success, including launch. The ten entries in `occupied_ms_by_runner` follow manifest order. Occupied and idle slot milliseconds sum to ten times elapsed milliseconds. Reserved slots can include sleeping processes.
* `test_process_tree` uses the change in POSIX child resource usage over the **whole test executable**, including setup, pairing, validation, replay and teardown. It includes CPU charged for children reaped by the test and its descendants as accounted by the OS. The ratio of user plus system seconds to monotonic wall seconds gives average cores used over this wider window. CPU inside the journal window alone is unknown.
* `distinct_input_bytes` counts the source file once. `verified_output_bytes` sums result file lengths including newlines. Neither measures encrypted traffic, retries or deduplication. Wire bytes, per-window CPU, billable seconds, cost and lost work stay null. The stale observation count covers only journal histories read through terminal events.
