# From Homebrew to the first placement

On 2026-12-20 UTC, the [macOS VM](https://github.com/EfeDurmaz16/fabric/actions/runs/50686174801/job/156402657746)
printed a verified job result **about 13.88 seconds** after the install started.
The entire command sequence including cleanup took **13.946 seconds**, below
the five minute target. This is one hosted run, not a typical user estimate.

| Step | macOS elapsed (s) | Cumulative (s) |
| --- | ---: | ---: |
| `brew install EfeDurmaz16/tap/fabric-node` | 12.914 | 12.914 |
| `fabric --version` printed `0.4.0` | 0.024 | 12.938 |
| Download the example and start and pair two workers | ~0.672 | ~13.610 |
| Submit, inspect and verify the placement | ~0.267 | ~13.877 |
| Stop workers, remove temporary state and check output | ~0.069 | 13.946 |

The install, version and complete demo (1.006 s) use monotonic timers.
Within the demo, log timestamps give approximate splits. The first job
result appeared at 22:05:52.000664 UTC, about 13.88 s after Homebrew
reported its version at 22:05:38.120449. Rounding and log delivery account
for small differences.

```text
Two local workers ready: tests and build.
Job succeeded on build. Worker tests could not resolve BUILD_CACHE.
```

## Reproduce the original baseline

Follow the [README](https://github.com/EfeDurmaz16/fabric/blob/7fcd053c/README.md)
on a fresh Mac with Homebrew, Git and Python 3. The
[check](https://github.com/EfeDurmaz16/fabric/blob/7fcd053c/.github/workflows/first-run.yml) used GitHub's macos-15 image
20261215.0602.1 with Homebrew 7.0.21. It rejected an existing Fabric command
or default state directory and ran the README commands outside the checkout.
VM startup, checkout, reading time and installation of prerequisites are excluded.
The workers use loopback and a local ACP fixture. The decision is real.
No build, inference or account login is timed.

The [Ubuntu 24.04 VM](https://github.com/EfeDurmaz16/fabric/actions/runs/50686174801/job/156402657503)
on image 20261129.29.1 ran the Linux command in 0.371 s, the version check
in 0.002 s and the same demo in 0.440 s, for 0.813 s total.

## Separate the install from the demo

On two fresh macos-15 runners the v0.4.0 install through
[Homebrew](https://github.com/EfeDurmaz16/fabric/actions/runs/50687248498/job/156406044322)
took 10.267 s including the version check. The
[direct archive](https://github.com/EfeDurmaz16/fabric/actions/runs/50687248498/job/156406043987)
took 0.821 s including download, SHA256 verification, extraction, installation
and the version check. Neither measurement includes the demo. The direct
path skips package management and does not check an attestation. Each path
was sampled once. Hosted runner network speeds can differ from a laptop.

In the original Homebrew run, 3.63 s passed before the tap message, 0.55 s
during tap setup, 3.17 s through trust and download, and 5.54 s between
the installation message and the Cellar summary. These are log intervals,
not a CPU profile.

## Native demo on Apple Silicon

On one Mac, alternate the order of the two commands for 20 pairs. Give
each invocation a fresh temporary HOME and working directory. Time from
process launch through exit, including cleanup. Require the same verified
placement line on every run. Use the v0.4.0 binary on PATH with the
[previous example](https://github.com/EfeDurmaz16/fabric/blob/4738ccd3/examples/first-placement/try.py)
already downloaded and piped to Python 3, then the optimized build of
579b474c with `fabric demo`. No download or compile time is included.

| Command | First run | Median | p95 (19th of 20) |
| --- | ---: | ---: | ---: |
| v0.4.0 with Python | 1059 ms | 736 ms | 870 ms |
| Native demo | 624 ms | 217 ms | 253 ms |

All 40 runs passed. Both workers start before either readiness check in
the native path. The local ACP stand-in runs from the same executable,
and the CLI checks startup and completion more frequently. The comparison
measures those changes together. It does not measure coding agent speed.
