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
