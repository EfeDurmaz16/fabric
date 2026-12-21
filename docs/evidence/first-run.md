# From Homebrew to the first placement

## Published v0.5.0

[December 21, 2026 run](https://github.com/EfeDurmaz16/fabric/actions/runs/50704588359)
on nine independent GitHub hosted runners. Each started without Fabric.
[The timer](../../scripts/time-first-run.py) started before the README install
command. All times are cumulative seconds. Result means the CLI confirmed
both the selected worker and why the other worker was excluded. Exit includes
cleanup. Each job then checked the installed version. Runner allocation,
checkout and preinstalled tools are outside the timer.

| Platform and method | Installed | Ready | Result | Exit |
| --- | ---: | ---: | ---: | ---: |
| macOS 15 direct 1 | 0.6498 | 0.7419 | 0.8576 | 0.8813 |
| macOS 15 direct 2 | 0.5287 | 0.5903 | 0.6430 | 0.6653 |
| macOS 15 direct 3 | 0.6361 | 0.7166 | 0.8689 | 0.8932 |
| Ubuntu 24.04 direct 1 | 0.7812 | 0.8984 | 0.9732 | 0.9942 |
| Ubuntu 24.04 direct 2 | 0.3953 | 0.4830 | 0.5228 | 0.5299 |
| Ubuntu 24.04 direct 3 | 1.2831 | 1.3207 | 1.3660 | 1.3763 |
| macOS 15 brew 1 | 7.6443 | 7.7814 | 7.9197 | 7.9512 |
| macOS 15 brew 2 | 12.6055 | 12.6729 | 12.8002 | 12.8292 |
| macOS 15 brew 3 | 7.1779 | 7.2713 | 7.4242 | 7.4580 |

All six direct installs verified the release archive and printed the result
in under two seconds. Median time to result was 0.8576 s on Apple Silicon,
0.9732 s on Linux x64 and 7.9197 s with Homebrew on Apple Silicon. Three
samples per path describe these runners only. No model or cloud worker was used.

## Earlier Homebrew walkthrough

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

## Preview installer

Use Bash or Zsh with an authenticated GitHub CLI and unzip while the
[preview artifacts](https://github.com/EfeDurmaz16/fabric/actions/runs/50687248512)
from 579b474c remain available. Each command checks the ZIP digest, replaces
`~/.local/bin/fabric` and runs the demo. After expiration, [build from source](../start/install.md#build).

macOS on Apple Silicon

```sh
(set -o pipefail; curl -qfsSL https://raw.githubusercontent.com/EfeDurmaz16/fabric/cfe58efada818006d575d4ae0bee94fbbc62bf88/install.sh | sh -s -- --artifact 17390488624 ed440ff6ad880c0e21280accafb6d8adac26601d00dd7d92d75e76c6e4bbb4b4 && unset GH_TOKEN && "$HOME/.local/bin/fabric" demo)
```

Linux x86_64

```sh
(set -o pipefail; curl -qfsSL https://raw.githubusercontent.com/EfeDurmaz16/fabric/cfe58efada818006d575d4ae0bee94fbbc62bf88/install.sh | sh -s -- --artifact 17390568995 1e230f885ec91f8d522e4d969887de204058cd3d9fb2bfe78ee14a553837293d && unset GH_TOKEN && "$HOME/.local/bin/fabric" demo)
```

### Install through first result

[Fresh hosted VMs](https://github.com/EfeDurmaz16/fabric/actions/runs/50688529054)
used the [timing workflow](https://github.com/EfeDurmaz16/fabric/blob/a3ae7fd394a71ee1ac5fd05874381a6af12c8b69/.github/workflows/first-run.yml).
Times in seconds are cumulative from shell launch. Install includes fetching
the script, authenticated GitHub artifact download, SHA256 verification,
unpacking, version check and installation. Result is the first verified
placement line. Exit includes cleanup. The timer excludes VM startup and
GitHub login. These preview downloads use an extra ZIP layer. Release
downloads use a different path. This small sample cannot establish a
latency guarantee.

| VM | Installed | Workers ready | Result | Exit |
| --- | ---: | ---: | ---: | ---: |
| macOS 15 arm64 2 | 1.5091 | 1.5896 | 1.7185 | 1.7442 |
| macOS 15 arm64 3 | 1.4423 | 1.5765 | 1.7466 | 1.7770 |
| Ubuntu 24.04 x64 1 | 3.0142 | 3.0373 | 3.0755 | 3.0819 |
| Ubuntu 24.04 x64 2 | 1.6483 | 1.6940 | 1.7571 | 1.7798 |
| Ubuntu 24.04 x64 3 | 1.9251 | 1.9920 | 2.0672 | 2.0974 |
