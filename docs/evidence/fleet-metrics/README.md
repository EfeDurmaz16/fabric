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

## Optional TCP payload measurement

Run `python3 scripts/bench-fleet.py --tcp` with the environment above. This adds one local `fabric-relay` per runner. The authority dials the relay address, and each runner trusts the authority without a separate dial address. TLS still terminates at the two daemons. The relays count bytes forwarded without inspecting plaintext. No packet capture or elevated network privilege is needed.

The experiment subtracts a baseline after pairing and ping from a final reading after all outputs have been checked, before replay. Each relay samples every 200 ms. Readings are taken concurrently and require two matching observations 250 ms apart, with a five second timeout. The windows can include background traffic and differ slightly between runners. The test requires traffic to increase both ways on every relay and rejects any forwarded UDP, drops or held TCP polls.

* In `tcp_payload_bytes`, setup and cumulative arrays follow manifest order. Each pair lists bytes toward the runner first and toward the authority second. Directional totals are differences, counting each forwarded byte once despite the extra relay hop.
* These socket bytes include encrypted control traffic, probes, workspace transfers and TLS overhead together. The relay cannot attribute them to particular messages. They exclude Unix socket traffic, IP and TCP headers, acknowledgments and retransmissions. Physical `wire_bytes` remains unknown.
* Relays change timing and add CPU work. Keep these samples separate from direct timing runs. Direct runs leave `tcp_payload_bytes` null.

[Two relay runs and one direct control](tcp.jsonl) at `e2d1ec13` on the same Mac. Each verified 100 outputs. The relays forwarded 1,355,052 and 1,684,648 payload bytes after setup. The verified input and output sizes stayed fixed. These observations show variable traffic for identical logical inputs. Identifying which protocol messages account for that variation needs separate instrumentation.

## Hard pin probe comparison

[Raw ABBA data](pin-traffic.jsonl). Build A is `25d534ed`. Build B is `b024bb7f`. Use separate checkouts and separate Cargo target directories per build. Prebuild both with the environment above and run `python3 scripts/bench-fleet.py --tcp` in order A, B, B, A. The recorded runs invoked the prebuilt test binaries directly with the same test filter, child resource accounting and flags as the wrapper. The additional fields are the trial number and build label.

Each trial used one arm64 Mac, ten runner daemons, ten relays, one authority and 100 scripted jobs. Every trial verified all outputs, pinned assignments and stable replay IDs. The first trial overlapped unrelated local build and test work. Host load was uncontrolled.

| Trial | Build | Elapsed ms | Queue p95 ms | Queue p99 ms | TCP payload bytes | Whole test CPU seconds |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | A | 10287 | 8060 | 8501 | 1415510 | 41.82 |
| 2 | B | 8640 | 6864 | 7126 | 260290 | 19.93 |
| 3 | B | 9100 | 7287 | 7473 | 241054 | 20.57 |
| 4 | A | 10314 | 8493 | 8762 | 1574834 | 43.73 |

Across these four trials the two B runs averaged 83% fewer encrypted TCP payload bytes than the two A runs. A pin excludes unrelated identities before asking for live measurements. Background probes and timing still vary. The traffic includes all control and workspace messages observed by the relays. These trials do not isolate the size of a single advert or predict throughput for unpinned jobs. The no-dial regression test is the deterministic check.
