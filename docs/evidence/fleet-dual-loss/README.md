# One manifest, two lost workers and one refused launch

Run on a Unix development host with local TCP ports available:

```sh
CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 cargo test --locked -p fabric \
  --test e2e one_manifest_two_losses -- --ignored --nocapture
```

This opt-in fault test runs the actual CLI, authority, TCP/TLS sessions,
journal, checkpoint store and runner daemons on one Mac. The model is
scripted. A local process implements the Capsule actuator contract. It makes
no provider calls. Pairing uses twelve worker identities, each with one
configured slot. During the workload eight steady workers and two primaries
start the ten lanes. Two distinct replacements start only after the
corresponding primary release. Pairing and setup precede the measured run.

## What the test checks

1. One `fabric run fleet.toml` submits 100 distinct jobs from one snapshot.
   Two explicit replayable goals select configured Capsule routes. The other
   98 use eight steady lanes. Every initial lane reaches a barrier.
2. The driver requests two checkpoints and waits for distinct snapshots
   acknowledged by the authority. It writes four unprotected bytes on each
   primary and sends both daemon processes SIGKILL. The eight steady agents
   pass their gates after both signals. Their progress markers measure that
   barrier only.
3. The first replacement actuator refuses its first launch with exit 75.
   The pool retries the same node, job, operation, request time and TTL.
   The other replacement starts on its first request. The test checks all
   four release records. This exercises process retry, not HTTP rate limits
   or a cloud provider's Retry-After implementation.
4. The driver requests a final checkpoint while each scripted agent waits.
   Every successful attempt must have exactly one acknowledged result and
   one successful observation. Both superseded attempts keep their earlier
   checkpoints. Neither can supply the result of the replacement grant.
5. Replaying the manifest returns the same ordered IDs. Journal replay
   verifies 100 jobs. After stopping the authority the test reopens its
   store, stages all 50 input pairs and reads 100 distinct eight byte
   answers. Neither unprotected edit appears in a staged workspace.

The CLI submits jobs. Fault injection, checkpoint requests, gate control
and verification are separate test actions. The two deliberately lost
files account for eight bytes of unprotected data. CPU time lost and
cloud cost were not measured.

## Observation

The [raw report](sample.json) comes from one debug run on macOS arm64,
December 10, 2026, based on `a0cf1f05` plus the test in this change.
Other development work was running. The test took 48.88 seconds including
setup. Treat this as functional evidence, not a speed comparison.

| Time boundary | Milliseconds |
| --- | ---: |
| Start of input import through both acknowledged cuts, just before fault injection | 6196 |
| Start of fault injection through observing eight steady progress markers | 22 |
| Start of fault injection through checking four release records after all result acknowledgements | 34332 |
| Start of input import through ordered ID replay, journal verification and staged byte checks | 43525 |

The release observation is an upper bound. It includes failure detection,
the recovery grace period, process retry, other jobs and final checkpoints.
The progress markers are emitted by agents already waiting at the barrier.
Neither interval measures the time to move an agent between hosts.

An earlier test draft expected a `TaskFinished` event on every successful
attempt. The authority leaves the managed task open for future work.
The final test counts successful observations and checks the single result
acknowledgement of each winning generation instead.
