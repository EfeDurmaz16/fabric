# Symphony standby policy measurements

These are measurements from the December 22, 2026 experiment. The
[original cold comparison](../README.md) uses an earlier timer. The
repeated experiment used a separate prototype, not the released CLI.

Each policy ran five times with forced loss and five times without loss.
The order rotated between rounds. The healthy source continued the same
session. In the loss arm, we deleted the source after the first verified
edit and resumed in Daytona. We checked the same first edit hash across
runs, the session ID across turns, and the final patch.

Cost waited for loss. Performance started the spare on the first turn.
Balance measured four command round trips before the first turn. Its
health gate required the last sample to reach twice the median of the
first three and exceed it by at least 50 ms. Only then would it compare
the estimated value of recovering sooner with the cost of a spare using
prior losses and predicted remaining time. No sample triggered that gate.

Restore and verification start at confirmed source deletion. Verification
includes the second model turn and a syntax check. Total includes setup
and cleanup. Times are in milliseconds. Mean USD is per successful trial.
Rates were USD 0.000014 per CPU second and 0.0000045 per GiB second.

Nearest rank p50 / p95 for validated runs only. At five trials p95 is the maximum.
Standby measures runtime readiness to source decision. Waste counts the entire unused target lifetime.
USD estimates cover CPU and RAM from open to deletion request, excluding credits and model usage.

| Arm | Policy | Success | Unused starts | Total ms | Restore ms | Verified ms | Standby ms | Waste ms | USD | Mean USD |
|---|---|---|---|---|---|---|---|---|---|---|
| healthy | auto-cost | 4/5 | 0 | 79457 / 79739 | n/a | n/a | 0 / 0 | 0 / 0 | 0.0022861438 / 0.0022961565 | 0.002260938 |
| healthy | auto-balance | 4/5 | 0 | 79674 / 80431 | n/a | n/a | 0 / 0 | 0 / 0 | 0.0023065928 / 0.002328645 | 0.002309255 |
| healthy | auto-performance | 5/5 | 5 | 80173 / 82358 | n/a | n/a | 1473 / 5310 | 11255 / 16596 | 0.0025922003 / 0.0026204553 | 0.002501129 |
| loss | auto-cost | 5/5 | n/a | 87698 / 88849 | 11893 / 12696 | 16232 / 17247 | 0 / 0 | n/a | 0.0022336957 / 0.0022526605 | 0.002234553 |
| loss | auto-balance | 5/5 | n/a | 89273 / 90780 | 13103 / 15498 | 17349 / 19322 | 0 / 0 | n/a | 0.0022612952 / 0.002289706 | 0.002266462 |
| loss | auto-performance | 5/5 | n/a | 76950 / 77187 | 708 / 710 | 5146 / 5451 | 4867 / 5841 | n/a | 0.0023969845 / 0.0024422237 | 0.002390787 |

* 0-auto-cost-healthy incomplete (cleanup confirmed)
* 1-auto-balance-healthy incomplete (cleanup confirmed)

## Interpretation

All ten balance samples selected on-demand. The fourth command probe
never crossed the degradation threshold. This tests the healthy gate,
not live discrimination by the economic threshold. Abrupt injected loss
gave no warning. Extra probes can themselves delay balance. The historical
time horizon is a proxy for remaining work until the edit checkpoint.

The [30 attempts](trials.csv) include two failures. The first healthy cost
attempt stopped between turns. The experiment then cleared transient
exchange files and reused the installed session script. One later healthy
balance attempt failed in the Sol relay. Neither was retried. The run
controller continued after checking deletion receipts, while the public
driver stops on a failed trial. [Probe samples](probes.csv) count only
previous successful trials. All 30 E2B and 20 Daytona guests returned
404 after deletion. Total estimated compute was USD 0.070502 including
USD 0.005256 for the two incomplete trials. Healthy performance used
61.582 target seconds without a target turn.
