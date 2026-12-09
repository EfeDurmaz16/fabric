# Warm managed handoff on one Mac

A planned move of one running job between two already paired daemons.
The source is also the authority. The target has its own home and state.
The link is TCP with TLS over loopback. The Codex process is a test script.
The script starts a **new** session from a work package because the home
paths differ. The test uses neither a model service nor a VM.

For the later release builds, process guard profile and alternating
comparison, see [process group measurements](guards/README.md).

## Repeat

Use the commits in the table with Git, Cargo and a system lsof available.
Run each command from the root of a separate checkout.

```sh
CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=2 \
  cargo test --locked -p fabric --test e2e warm_managed_handoff -- --ignored --nocapture
```

Each of 20 independent jobs starts on the source with one live harness.
The fixture writes a different 64 KiB uncommitted challenge into its empty
workspace. These are repeated bytes, cheap to compress. Neither destination
file exists yet. The timer starts **before** invoking `fabric managed continue`.
Every column reports elapsed time from that point.

* `cli_return_us` measures the command returning after submission.
* `restored_us` is the first observation of all expected bytes at the target.
* `executed_us` requires the destination harness to have copied the same
  bytes outside the restored tree. This shows execution of the next turn.
* `confirmed_us` includes a subsequent inspection of the new running attempt.

File checks start after the CLI returns and poll every 2 ms. Inspection
retries at 100 ms if needed. These are upper bounds on observed milestones.
The test verifies checkpointed source, target placement, the continuation
and package digest, the old executor record disappearing and exactly one new
executor record. It cancels each job and checks release before printing a row.
It archives the fake harness transcript between trials because the script
reports a fixed thread UUID.

## Observations

macOS 27.2.1 arm64, debug binaries, local development machine with concurrent
builds, 2026-12-10. Values are nearest rank p50 and p95 in milliseconds.

| Revision | CLI return | Restored | Agent read | Confirmed |
| --- | ---: | ---: | ---: | ---: |
| [c3d4017e](c3d4017e.jsonl) | 21.896 / 40.099 | 1035.535 / 1254.832 | 1079.956 / 1339.841 | 1083.122 / 1349.732 |
| [91629c47](91629c47.jsonl) | 22.547 / 43.757 | 724.973 / 1014.406 | 778.328 / 1060.468 | 785.760 / 1068.119 |
| [69e1ff0f-a](69e1ff0f-a.jsonl) | 18.743 / 24.370 | 687.562 / 985.675 | 732.161 / 1039.051 | 734.833 / 1045.279 |
| [69e1ff0f-b](69e1ff0f-b.jsonl) | 21.343 / 26.083 | 704.123 / 942.310 | 766.086 / 1025.407 | 768.488 / 1028.291 |
| 69e1ff0f combined | 20.560 / 26.083 | 692.644 / 985.675 | 739.382 / 1039.051 | 743.151 / 1045.279 |

The baseline uses full process and writer scans. Revision 91629c47 changes
the writer query. Revision 69e1ff0f also narrows the process group query.
The two final runs are sequential repeats of that build. The combined row
uses all 40 observations, without averaging percentiles. Host load varied
between builds, so these observations do not isolate the effect size of
either change. Agent execution remained above one second at p95.

## Guard coverage

On macOS the executor requests a single process group with BSD ps. It
rechecks with a full scan on empty results, failures and diagnostics.
The process group test compares the full list with the narrow query for a
leader with two child processes. The escaped child test also runs with the
leader gone.

The workspace scan consumes only writable and read/write file descriptors.
Darwin lsof documents `-X` as selecting descriptors and file ports. The
comparison test opens write, update and read descriptors and compares the
observed writers against a full scan. The Codex rollout guard still needs
all holders. Its scan and the strict portable handoff check stay unchanged.

An exploratory run used the normal fixture PATH, missing /usr/sbin on macOS.
This could skip the workspace scan. Its p95 of 1016 ms to observe the bytes
is excluded from the comparison. All recorded builds explicitly expose
the system lsof in the fixture. A separate initial fixture used a job ID
where Codex expects a UUID and failed to capture the rollout. The current
fixture uses a valid thread UUID and requires the checkpointed source.

This workload excludes VM boot, pairing, external networks, inference and
production repositories. Host load and the number of open files affect
lsof time. Repeat under controlled load before setting any latency budget.
