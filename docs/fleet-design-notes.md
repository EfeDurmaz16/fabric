# When should Fabric start another worker?

A test suite may need the private network on a busy runner. A documentation
job can run anywhere. Sending the documentation job to the first free slot
on that runner could leave the test suite waiting even when other machines
have spare capacity.

## Existing building blocks

* [Placement](adr/0026-resource-placement.md) filters incompatible workers
  before ranking them. Operators can trade estimated transfer time against
  load. A cached workspace never grants permission to run.
* [Adaptive slots](managed-jobs.md#reduce-concurrency-under-load) can limit
  new placements on a busy runner. The load average lags actual work.
  Reservations are accounting limits and do not isolate processes.
* The [Pi Durable bridge](../examples/pi-durable/bridge/README.md) tested
  single use sandboxes. Across 24 cloud trials, the median interval from
  runner termination to a verified workspace fell from 6.15 s to 1.27 s
  with a prepared destination. Preparation happened before that interval.
  This measures recovery for two controlled repairs, excluding idle cost
  and the remaining model work.

## Design comparisons and experiments

These tests describe what to try next. The source links describe other
systems and do not imply that Fabric integrates with them.

| Source | Principle to test | How to tell if it helps |
| --- | --- | --- |
| [Vercel Fluid](https://vercel.com/docs/fluid-compute) shares capacity across concurrent invocations. | Prefer an active runner with headroom for jobs in the same trust domain. Keep separate workspaces. | Mix CPU heavy builds with agents waiting on models. Count avoided starts and check build p95 against fixed slots. |
| [AWS ALB](https://docs.aws.amazon.com/elasticloadbalancing/latest/application/edit-target-group-attributes.html) can route by outstanding requests and drain a target. | Compare occupied slots relative to capacity. Withdraw a draining worker before waiting for its last result. | Submit during drain. Verify zero new grants there and one accepted result for the finishing job. |
| [Google Compute Engine](https://docs.cloud.google.com/compute/docs/autoscaler) accounts for initialization and limits scale in. | Count pending starts separately from ready slots. Use measured start times to decide how early to prepare workers. | Lose the create reply, restart the coordinator and check for duplicate resources. |
| [Modal Functions](https://modal.com/docs/guide/scale) distinguishes an active buffer from an idle minimum. | Test a capped spare during bursts, then return to zero after demand subsides. | Compare two bursts separated by a quiet period. Include preparation and idle charges in the cost per accepted result. |
| [Spanner](https://docs.cloud.google.com/spanner/docs/true-time-external-consistency) relies on clock guarantees for transaction ordering. | Use Fabric's authority generation to decide which attempt may publish. A worker's wall clock cannot establish ownership. | Deliver an older attempt's result last with a future timestamp. Reject it without changing the accepted result. |
| [Cloudflare Durable Objects](https://developers.cloudflare.com/workers/platform/storage-options/) persist coordination state. [Sandbox backups](https://developers.cloudflare.com/sandbox/files/back-up-a-directory-to-r2/) restore files. | Keep the job record independent of the compute lifetime. Recheck ownership after a remote restore. | Supersede the attempt during restore. Verify that a late callback cannot publish. |
| [E2B](https://e2b.dev/resources/which-sandbox-can-pause-and-resume-a-coding-agent) can report a filesystem only pause. | Check the actual resume mode before relying on a running process. | Require memory continuity and offer files alone. Surface the mismatch before granting the job. |
| [Daytona](https://www.daytona.io/docs/en/sandboxes/) distinguishes paused, stopped, archived and deleted sandboxes. | Track recoverability and confirmed cleanup separately. | Stop a sandbox, then reconcile its retained storage before reporting costs. |
| [boat](https://boat.dev/) can fork from a snapshot. | Let independent jobs use isolated copies of one verified revision. | Run two attempts with conflicting edits. Verify the base digest and keep both outputs available for explicit selection. |

Start with the two jobs above. Compare both submission orders with and
without a spare, holding worker permissions constant. Record time to the
first useful result for each job, paid worker seconds through cleanup and
the accepted output IDs. Treat missing billing data as unknown.
