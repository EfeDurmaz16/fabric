# Hedge a slow sort on a second Fabric runner

Run the opt-in experiment from the repository root.

```sh
cargo test --locked -p fabric --test e2e speculation:: -- --include-ignored --nocapture
```

The [driver](../../crates/fabric/tests/e2e/checkpoint_consumer_git/speculation.rs)
starts an authority and two runner processes on loopback. Each runner has
its own home, state directory and workspace. Both use a scripted Codex fixture
that sorts a fixed list of words. No model credentials or cloud resources
are needed.

| Input | Expected result |
| --- | --- |
| Primary signals readiness | Only the primary job is submitted. |
| Primary stalls before signalling completion | After a 250 ms grace period following the first acknowledged checkpoint, the other runner gets a second job from the same base. The replica wins. The primary is cancelled and its PID must exit. |
| Replica exits successfully but drops a duplicate word | The verifier rejects its output. The original job completes and wins. |
| Two validated writers race for the same local destination | Exactly one publishes. A late retry leaves the file unchanged. |

The jobs use distinct operation keys. Each keeps Fabric's existing single
live grant. The driver checks the exact job, attempt, generation, base and
acknowledged result through the authority's review path. It changes the live
checkout before review to catch accidental reads from it. Only the expected
sorted bytes and their provenance can be published. A cancelled job's
earlier checkpoint fails a second review.

## Boundaries

The driver injects completion delays with gates. It exercises production
submission, checkpoint, review and cancellation against three local daemons.
It does not measure a speedup. The local winner file belongs to the experiment.
Its no-clobber operation cannot make an external write idempotent or recover a
coordinator that crashes between publication and cancellation.

Separate workspaces under one user do not sandbox untrusted code. The fixed
fixture takes no arbitrary command, customer data, tools or external effects.
Do not generalize this to a second model session, network request or deployment.
A production scheduler would need enforced isolation, a durable decision and
retryable cancellation before considering more workloads.
