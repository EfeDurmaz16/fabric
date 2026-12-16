# Single daemon lifecycle comparison

Run on a Unix host with Python 3.11+, a C compiler and two trusted Fabric
executables of the same build profile. Use absolute paths and keep the
fixture out of your shell PATH. No API keys, providers or model required.

From the repository root, use a fresh directory.

```sh
out=$(mktemp -d)
cp scripts/perf-lifecycle/* "$out/"
cd "$out"
cc -Wall -Wextra -Werror -O2 fixture.c -o codex
python3 -B pairs.py /absolute/before /absolute/after paired.json --pairs 6
python3 -B report.py paired.json > comparison.csv
```

Each trial starts one real daemon on loopback with a private home. A native
fixture implements the minimal Codex event sequence, checks the base file
and writes a unique result per goal. The script verifies all job IDs,
generation, attempts, outputs, source isolation, replay and shutdown.
It alternates run order and retains the raw rows. Use an idle host and
compare the same batch sizes. The default order is 1, 10 and 100 jobs on
that daemon, so later batches see a longer journal.

* Admission ends when the submit command returns.
* Observation ends when the last outcome is visible to the CLI.
* Verified time ends after the diff command returns. Independent checks
  of its contents and the replay follow outside this interval.
* A row ending in p95 summarizes the within-batch 95th percentile across
  trials. The sample unit for the median is a trial. Timing windows overlap.
* Earlier admission puts wait time inside the journal. Compare the
  submission to fixture and end clocks alongside queue time.

The fixture does no inference. Results measure orchestration with small
file changes on a single machine. They cannot predict a cloud bill or
model throughput. The parser depends on Fabric diagnostic fields.

## Repeated diff on real sources

In the same temporary directory, choose two release builds that can read
the same store and a local, complete clone of a trusted public Git repository.

```sh
python3 -B review.py /absolute/before /absolute/after /absolute/repo review.json \
  --rev HEAD --jobs 1 --pairs 2 --repeats 2
```

The script copies regular files from the pinned commit into a temporary
checkout, preserving modes and borrowing Git objects read only. It skips links
and submodules. Fabric applies its usual source policy. The report counts
selected files and bytes before adding the fixture input. The original checkout
and its uncommitted files are never used as a job workspace.

The baseline runs one to three fixture jobs once. Each adds a tiny result
file. Each pair then runs both versions on the same snapshots, alternating
order across pairs. Each version starts its matching daemon and repeats
`fabric --json diff` on that daemon. Wall time includes CLI startup, IPC,
verification and output. It excludes staging, execution and daemon startup.
These are repeated reads with a shared filesystem cache. The script requires
identical output bytes, the expected job, attempt and file contents, and a
clean temporary checkout with the original tree. The report contains raw
timings and hashes, without source or diff contents.
