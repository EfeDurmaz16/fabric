# Route snapshots across different links

A runner in the office and a runner in the cloud may both lack a checkpoint.
If one can fetch the checkpoint much faster, it can be worth sending the job
there even when that runner has more work.

On the authority, run `fabric node ls`. Replace the sample ID with the
canonical ID of a paired runner. Set positive whole numbers in
`$FABRIC_HOME/authority.toml` (default `~/.fabric/authority.toml`) and
restart `fabric serve`. Keep the file owned by you and remove group and
other write permissions.

```toml
[locality]
transfer_mib_per_second = 5
load_unit_ms = 500

[locality.runner_mib_per_second]
"fab1aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaiba" = 100
```

Use effective compressed payload throughput from representative transfers.
The authority uses your estimates until you restart with a new config.
Unlisted runners use the common rate. Omit the nested table to use one
rate for all runners.

For a snapshot sourced job with 10 MiB of compressed data, compare eligible
candidates with `fabric --json managed placement-plan JOB`. The rank records
`locality.transfer_ms` and `locality.load_ms`. These are example estimates.

| Runner | Transfer | Load penalty | Total |
| --- | ---: | ---: | ---: |
| Idle, default rate | 2000 ms | 0 ms | 2000 ms |
| Load 1, configured rate | 100 ms | 500 ms | 600 ms |
| Load 1, complete checkpoint | 0 ms | 500 ms | 500 ms |

With just the first two runners, the second wins. With only 1 MiB to
move the idle runner wins, 200 ms versus 510 ms. The plan is a fresh
preview. Check the recorded decision to see the actual assignment.

The authority matches rates to authenticated node IDs. The estimate cannot
override a hard filter or a healthy current placement. It does not predict
queue delay or inspect individual cached chunks. Without a size estimate,
the [usual placement rules](managed-jobs.md#trade-snapshot-transfer-time-against-runner-load)
apply. No new peer messages or extra probes are required.
