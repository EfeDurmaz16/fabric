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
