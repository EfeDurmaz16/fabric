# One fleet across ten isolated Linux workers

From the root of a trusted Fabric checkout, run:

```sh
python3 scripts/fleet-docker/prove.py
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
imports a fresh random input directory on the authority. One
`fabric run /tmp/fleet.toml --json` call assigns 100 goals across the ten
pinned runners. Each scripted Codex process hashes the input, goal, job ID
and container hostname from inside its workspace, then sleeps for 300 ms.
The driver checks every assigned node and starting snapshot, one successful
attempt per job, the exact ten result files per runner and identical ordered
job IDs on replay. The journal must show overlapping reservations on distinct
nodes and no overlapping grants on any single node. The driver removes
its containers and network on exit before it prints a report.

This checks the real CLI, network peers, imported files and isolated execution.
The scripted processes use no inference service. The trial exercises fixed
placement on one physical host. It does not measure cloud provisioning,
multi-host latency, automatic worker selection or cross-host recovery.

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
