# One fleet across ten isolated Linux workers

From the root of a trusted Fabric checkout, run the pinned trial or omit
all runner IDs with the automatic trial:

```sh
python3 scripts/fleet-docker/prove.py
python3 scripts/fleet-docker/prove.py --auto
```

Use Python 3.9 or newer, Git and a local Linux container engine with the
Docker CLI, cgroup v2 and the official `rust:1.97.1-bookworm` image already
cached for the engine's native architecture. The build container gets four
CPUs and 5 GiB of memory and downloads the locked dependencies. It builds
the development CLI from a Git archive of HEAD. Uncommitted Rust changes
are excluded. The build container is removed before the trial.

The driver creates an internal Docker bridge and starts a separate authority
and ten one slot runners. Each runs as an unprivileged user in an independent
container with a 512 MiB memory limit and one CPU limit. No host directories
or sockets are mounted. There are no host port mappings. All eleven use
the same Docker engine and Linux kernel.

The driver runs `fabric node add` and `fabric node ping` over TCP/TLS, then
imports a fresh random input directory on the authority. One `fabric run
/tmp/fleet.toml --json` call assigns 100 goals across the ten runners. Only
the default mode specifies their order. Each scripted Codex process hashes
the input, goal, job ID and container hostname from inside its workspace,
then sleeps for 300 ms. The driver checks every assigned node and starting
snapshot, one successful attempt per job, the exact result files on each
assigned runner and identical ordered job IDs, attempt IDs and placements on
replay. The journal must show overlapping reservations on distinct nodes and
no overlapping grants on any single node. The driver removes its containers
and network on exit before it prints a report.

This checks the real CLI, network peers, imported files and isolated
execution. The scripted processes use no inference service. Both modes use
one physical host. They do not measure cloud provisioning, multi-host
latency or cross-host recovery.

Run `python3 -B scripts/fleet-docker/test_proof.py` to test the accounting
without a Docker engine.

## Measurement boundaries

The authority's journal provides the first acceptance, individual grants
and two observations per attempt. The final attempt status comes from
`fabric managed ls --json`. Elapsed time runs from the first acceptance
to the last final observation. Percentiles use nearest rank across 100 jobs.
Peak reservations count scheduled slots. The CPU and transmitted byte
deltas cover the authority and all workers from before import through
polling for completion. They include counter readers, CLI calls, network
headers and background traffic. Each interface is read sequentially.
They exclude compilation, startup, pairing, replay and result inspection.

## Observation

[One sample](sample.json), December 10, 2026. Fabric d3a69f2e, arm64,
Docker 29.4.0 on OrbStack with 18 logical CPUs and about 16 GiB available
to the engine. Other builds were running. All 100 outputs verified,
with ten peak concurrent reservations and 8.055 seconds elapsed. Queue
p95 was 4436 ms. Completion p95 was 5167 ms. The containers consumed
12.061 CPU seconds and transmitted 3448908 bytes across the wider
measurement window. No model or provider costs were measured.

[A repeat](repeat.json) on the same CLI revision after adding a second
attempt check after replay verified all 100 outputs in 4.627 seconds,
with queue p95 of 3535 ms and completion p95 of 4017 ms. The extra
check is outside the measured window. Host load was uncontrolled.
Treat the spread as run variance. Neither sample estimates production
throughput or the latency of a model call.

## Automatic placement

With `--auto` the manifest omits `runners`. The driver checks that the
authority lacks Codex and rejects any assignment outside the ten paired
workers. It takes the runner for each goal from the authority's successful
attempt, then checks the output hash in that specific container. The same
assignment determines which one slot limit the journal must respect.

The histogram includes idle workers. Jain's index is the squared total
job count divided by ten times the sum of squared counts. Equal counts
score 1. This describes the distribution of equally sized jobs in one
burst. It makes no guarantee about fairness between users or jobs with
different durations.

Runs on f51abc4e, December 10, 2026. Same host as above. The first two
trials reused the same Linux binary. The repeat rebuilt it from HEAD.
All runs used fresh containers and node identities.

| Mode | Elapsed ms | Queue p95 ms | Completion p95 ms | Container TX bytes |
| --- | ---: | ---: | ---: | ---: |
| [Automatic](auto.json) | 5142 | 4191 | 4617 | 6952714 |
| [Pinned](pinned.json) | 4882 | 3675 | 4045 | 4029734 |
| [Automatic repeat](auto-repeat.json) | 5410 | 4382 | 4817 | 5642207 |

All three trials verified 100 outputs with ten peak reservations. The
first automatic run assigned ten jobs to each worker. The repeat assigned
9 to 11 per worker, with a job count index of 0.994. Both automatic runs
consumed more CPU and transmitted more bytes than the pinned trial.
Two automatic trials and one pinned trial under uncontrolled host load
do not establish the size or cause of that difference.
