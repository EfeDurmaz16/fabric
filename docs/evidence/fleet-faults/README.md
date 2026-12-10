# Two lost runners during a local fleet burst

Run from the repository root on a Unix host with Git and mkfifo.

```sh
CARGO_PROFILE_DEV_DEBUG=0 CARGO_INCREMENTAL=0 CARGO_BUILD_JOBS=1 \
  cargo test --locked -p fabric --test e2e two_workers_lost_during_fleet_burst -- --ignored --nocapture
```

The test uses four Fabric daemons over TCP with TLS on one physical Mac. A scripted Codex executable changes real Git workspaces. The model, cloud VMs and provider throttling are outside the test.

1. Start two jobs with separate fixture secret requirements through the managed CLI. Each has explicit permission to restart from an acknowledged checkpoint. Once each job has a checkpoint, allow its replacement to run on the authority.
2. Submit eight more jobs pinned to a third worker in one fleet manifest. Hold its first turn at a gate with only one slot available. The manifest and the two recovery requests are separate submissions.
3. Change each untracked answer after the checkpoint. Kill both producer daemons with SIGKILL and release the bystander. The old fixture processes may exit, but the authority must supersede both old grants and issue exactly one replacement per producer.
4. Each replacement must see its own staged, unstaged and untracked bytes at the acknowledged cut. It must return a fresh result. The eight bystanders each complete on one attempt. Replaying the manifest must return the original IDs.
5. Try each stale producer input alongside a current one and require rejection before a consumer appears. Join the two new results. Restart the authority, replay admission in reversed input order and verify the same consumer ID, one attempt and exact combined bytes and provenance.

The timer starts just before the first kill and ends when both replacement results have been checkpointed and both attempts observed successful. It includes failure detection and the test's own polling. It excludes downstream admission. Discarded bytes count deliberately overwritten data after the two acknowledged cuts. Time spent on uncheckpointed work is unknown. This test does not guarantee exactly once execution of arbitrary external effects.

## Observations

[Two local reports](samples.jsonl) on macOS 27.2.1 arm64 with concurrent development builds. The test source is at 88162b26 on top of d3a69f2e. The first trial preceded removal of an unused lint annotation. An earlier setup failure opened the journal before the first managed job created it and did not reach fault injection.

| Trial | Kill to both results | Discarded edit bytes | Bystanders completed | Stale inputs refused | Consumer attempts |
| --- | ---: | ---: | ---: | ---: | ---: |
| 1 | 20657 ms | 22 | 8 | 2 | 1 |
| 2 | 22281 ms | 22 | 8 | 2 | 1 |

These are two functional observations. The authority stays up throughout worker loss and restarts only for the final replay. The harness releases the orphaned shell scripts after killing the daemons. The test exercises stale input submission through the CLI, without simulating a live network partition or an old worker reconnecting.
