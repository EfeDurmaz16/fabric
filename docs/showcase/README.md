# Run coding agents across your own machines and the cloud

A Mac can review a change while a Linux sandbox tests it. If a machine disappears halfway through a job, another can pick up the work from a checkpoint.

**Fabric** chooses where each job runs, tracks progress and collects the changes for you to review. **Capsule** starts and cleans up cloud workers when you need more capacity.

[Try Fabric locally](#try-fabric-locally) · [See the recovery results](#when-is-a-spare-worth-it)

## Two agents, one uncommitted change

A change to a shopping cart introduces a pricing bug. Can you spot it and write a test that would have caught it?

Run `fabric demo herdr` on an Apple Silicon Mac. One Codex agent investigates the bug on the Mac. Capsule starts a private Daytona sandbox where a second Codex agent checks the same change on Linux and proposes an assertion. Both agents work in parallel and read the same diff without modifying your checkout.

The demo uses a disposable project, Herdr Core, Daytona and Vercel AI Gateway. Compute and model charges apply.

[Run the two agent demo](https://github.com/EfeDurmaz16/fabric/tree/main/examples/herdr)

## One conversation, two clouds

Hermes fixed a Python function on E2B. Fabric saved the workspace and conversation. We deleted the sandbox and confirmed it was gone before starting a replacement on Daytona.

To check that the conversation survived, we asked Hermes to recall a random value from the first message. It recalled the value, added a second function and passed both tests. The Kanban card, run and session ID stayed the same.

This example uses a Hermes session adapter. What carries over [depends on the agent and its tools](../start/what-moves.md).

[Inspect the live run](https://github.com/EfeDurmaz16/fabric/blob/main/examples/hermes/session-live.jsonl) · [Watch the offline check in GitHub Actions](https://github.com/EfeDurmaz16/fabric/actions/workflows/hermes-demo.yml)

## What if the old worker comes back?

We cut the connection to a Daytona worker and let it keep running. A spare resumed from the last checkpoint. Both workers finished, but only the replacement's result counted.

**Fabric rejected all 30 late results.** From the start of the interruption to the spare running, the median was **538 ms** and p95 was **725 ms**.

This test used a script, a warm spare and a cached checkpoint. It includes loss detection and excludes provisioning, checkpoint prefetch and model inference. Fabric can reject a stale result. It cannot undo an external action the old worker already took.

[Inspect all 30 trials](https://github.com/EfeDurmaz16/fabric/tree/main/examples/daytona-fleet)

## When is a spare worth it?

We ran the same two turn Codex task through Symphony 30 times. For each policy, we deleted the E2B worker after the first edit five times and left it running five times.

**Preparing Daytona early cut median restore time from 11.89 seconds to 708 ms.** It also opened a spare in all five runs where the original worker finished on its own.

| Policy | Restore p50 | Restore p95 | Unused spares without loss |
| --- | ---: | ---: | ---: |
| Cost | 11.89 s | 12.70 s | 0 of 5 |
| Balance | 13.10 s | 15.50 s | 0 of 5 |
| Performance | 708 ms | 710 ms | 5 of 5 |

Cost waited for a confirmed loss. Performance started a spare during the first turn. Balance checked the connection before deciding whether the expected time saved justified the cost. All ten connections looked healthy at that point. Balance avoided unused spares, but it had no warning of the sudden failures.

When the worker failed, Performance cost about **7% more** in compute than Cost. Median time from confirmed loss through the second model turn and verification fell from **16.23 s to 5.15 s**.

**28 of 30 runs passed.** All 15 recovery runs passed. Two uninterrupted runs failed, one between turns and one in the model relay. We confirmed deletion of all 50 sandboxes.

This was a Symphony adapter experiment. Restore starts at confirmed deletion and ends when the replacement can use the verified workspace. It excludes detection and the next model turn. With five recovery runs per policy, p95 is the slowest observed run. Cost estimates cover CPU and memory for successful runs, before credits and excluding model charges.

[See the measurements and method](https://github.com/EfeDurmaz16/fabric/tree/main/examples/symphony-policy/results) · [Download the trial data](https://raw.githubusercontent.com/EfeDurmaz16/fabric/main/examples/symphony-policy/results/trials.csv)

## Try Fabric locally

After [installing Fabric](../start/install.md), run this command.

```sh
fabric demo
```

Two workers start on your laptop. Only one can access a dummy build secret. Fabric chooses that worker and shows why it skipped the other. Both workers stop when the demo ends. No cloud account, model or API key is needed.

[Run your first fleet](../start/first-fleet.md) · [Explore Capsule's provider support](https://github.com/EfeDurmaz16/capsule/blob/main/docs/provider-matrix.md)
