# Managed jobs

A [managed job](../concepts/managed-job.md) is recorded and decided by the node's [authority](../concepts/authority.md) and its journal. Every command takes an operation key, and the same key asks the same command again, so a client that lost an answer can repeat the command safely.

Managed jobs submitted from an empty workspace, Git or a snapshot enter placement. The local `--repo` form below records a job for inspection and does not launch an attempt.

```sh
fabric managed create --repo <a git repository> --goal "managed: say hello" --harness codex --operation-key k1
fabric managed create --repo <a git repository> --goal "managed: say hello" --harness codex --operation-key k1   # the same answer
fabric managed status <job>
fabric managed cancel <job> --reason "done" --operation-key k2
fabric managed ls
```

Rules that hold:

- An operation key is 1 to 128 characters of `A-Z a-z 0-9 . _ : -`. A ULID is a good key.
- The same key with the same command gets the stored answer and no second effect. The same key with a changed body is refused.
- `cancel` takes `--expected-revision` to refuse a cancel when the job changed since you read it.
- `status` prints the revision, the state, the generation, and each task with its attempts.

The same commands are on the client API (`managed_create`, `managed_cancel`, `managed_status`, `managed_list`) and on the TypeScript SDK (`managedCreate`, `managedCancel`, `managedStatus`, `managedList`).

The journal's schema, operation states and replay rules, and the provider bridge that managed attempts will use, are in [Managed jobs and the journal](../managed-jobs.md) and [the provider bridge](../bridge-protocol.md).

## Run on a paired runner and disconnect

Use an always-on authority and a trusted runner. Install and authorize the harness under the runner's service account. Start `fabric serve --wire tcp-tls` on the authority, runner and submitter, then read each ID with `fabric node id`. On the authority and runner, listen on a private address reachable from their respective peers.

Verify the IDs out of band before [pairing](two-macs.md#pair). Use addresses that include the listening port. The submitter and runner do not need a link to each other.

```sh
# On the authority
fabric node add "$RUNNER_ID" "$RUNNER_ADDRESS"
fabric node add "$SUBMITTER_ID"

# On the runner
fabric node add "$AUTHORITY_ID"

# On the submitter
fabric node add "$AUTHORITY_ID" "$AUTHORITY_ADDRESS"
```

On the authority, mint a short-lived submission bearer scoped to the runner. Keep the bearer private and keep its token ID for revocation.

```sh
fabric facade mint --actor demo-submit --allow submit --node "$RUNNER_ID" --ttl-ms 600000
```

On the submitting node, save the accepted job ID and keep the operation key stable if the submit response is lost.

```sh
fabric facade submit --authority "$AUTHORITY_ID" --token "$SUBMIT_BEARER" \
  --empty --goal "Print a greeting and exit" --harness codex \
  --pin "$RUNNER_ID" --operation-key "$SUBMIT_KEY"
```

The submitting CLI and its daemon can exit after acceptance. Keep the authority and runner online. From another paired node, use a separately authorized bearer to inspect the same job. On the authority, create that bearer with `fabric facade mint --actor demo-inspect --allow inspect --job "$JOB_ID" --ttl-ms 600000`.

```sh
fabric facade inspect --authority "$AUTHORITY_ID" --token "$JOB_BEARER" "$JOB_ID"
```

Check `job.attempts` and `placements` for the turn's outcome, attempt identity and chosen runner. A successful turn can leave the managed job open for more work. Revoke the submission bearer on the authority with `fabric facade revoke "$SUBMIT_TOKEN_ID"` when it is no longer needed. The Fabric bearer authorizes facade operations within its scope. The runner uses its own harness login.

The `e2e_a_paired_runner_finishes_its_turn_after_the_submitter_goes_offline` test covers this lifecycle over TCP/TLS with three daemons on one host and a fixture harness. A separate physical host and an independently authenticated model turn remain to be verified for this path.
