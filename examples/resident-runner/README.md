# Run a managed job after its submitter exits

From the repository root run:

```sh
cargo test -p fabric --test e2e e2e_a_paired_runner_finishes_its_turn_after_the_submitter_goes_offline
```

The test starts three Fabric daemons with separate homes and pairs them over
loopback TCP/TLS. A submitting CLI uses a scoped token to submit an empty
workspace pinned to the runner. After the authority reports the attempt is
running, the test kills the submitting daemon and revokes its token.

Only then does the test generate a fresh challenge and atomically expose it to
the deterministic Codex fixture. The harness reverses two lines into a file in
the runner's job workspace. The test checks the exact challenge and job ID,
the successful attempt ID, rejection of the revoked credential, and a fresh
observer's inspection through the public facade.

This exercises a fresh filesystem action within the original turn. The test
driver supplies the challenge on a shared host. A second model turn, independent
physical hosts, a network outage, and remote artifact download require separate
experiments.

## Start a second turn from the authority

The second acceptance test exercises the same public submit path and a
separate, owner-issued continuation:

```sh
cargo test --locked -p fabric --test e2e \
  e2e_the_authority_starts_a_second_codex_turn_after_the_submitter_exits
```

The authority accepts the job, the submitting daemon stops, and its grant is
revoked. The authority then requests a continuation pinned to the same runner
with native session fidelity. A second Codex fixture process reads the first
turn from its resumed thread and reads a file from the restored workspace.
The authority records the runner and the second attempt's running observation.
A fourth, independently paired daemon uses a job-scoped inspect grant to read
the same job ID and completion state.

## Repeat on a trusted Linux runner

Use separate authority, runner and submitting hosts. Pair the authority with
the runner, and pair the submitting and observing nodes with the authority.
Install and authorize Codex for the runner's daemon account before the test.
Run `fabric doctor` on the runner. Keep the daemon's home and workspace
layout fixed across the two attempts. Use a test repository with no secrets
and explicitly select the account paying for the model calls.

On the owner authority, mint a short-lived grant scoped to the runner:

```sh
fabric --json facade mint --actor resident-submit --allow submit \
  --node "$RUNNER_ID" --ttl-ms 300000
```

On the submitter, use the bearer from that response and capture the returned
job ID. Use an explicit goal from a fixture whose first turn remains active
until the authority can checkpoint it.

```sh
fabric --json facade submit --authority "$AUTHORITY_ID" \
  --token "$SUBMIT_TOKEN" --empty --goal "$FIXTURE_GOAL" --harness codex \
  --pin "$RUNNER_ID" --operation-key resident-submit-1
```

Wait on the authority until inspection shows the first running attempt.
Disconnect the submitter, then run this from the owner authority or a timer
owned by that authority. Reuse the operation key if the command's response is
lost.

```sh
fabric managed continue "$JOB_ID" --pin "$RUNNER_ID" \
  --allow-fidelity native_session --operation-key resident-continue-1
```

On a separate observer, use an inspect grant minted by the authority for that
job ID, then run:

```sh
fabric --json facade inspect --authority "$AUTHORITY_ID" \
  --token "$INSPECT_TOKEN" "$JOB_ID"
```

Record both the accepted running observation for the second attempt and the
native thread ID from the runner's Codex logs. Verify the expected file
change or test on the worker independently from the inspection result. A
successful second launch or a restored workspace alone does not establish
that the same thread continued.

The automated test runs real Fabric daemons on one host with a Codex fixture.
The separate-host runbook requires an authorized model account. Starting a
new turn after a naturally completed process has exited, and downloading the
output remotely, are separate acceptance cases.
