# Overflow to Vercel and recovery to a Mac

On 2026-12-12, a real Codex process in a Vercel Linux Sandbox fixed a failing
JavaScript predicate. After the sandbox stopped, a reserved macOS runner
restored the exact acknowledged checkpoint. An independent Node test passed
against the restored edit. The Mac used a scripted harness. A manual peer
ping was needed to establish the spare's session.

## Setup and result

The authority used an isolated home and a PATH without Codex. One paired
steady runner with one slot was holding a scripted job. A second local
runner was reserved via `prewarmed_replacements`. No cloud spare was booked.
The authority used one Capsule overflow primary, 4 GiB declared disk,
a 300 s lease, verified provider stop and no early model fence.

The test operator imported a small synthetic Git fixture and ran
`fabric run overflow.toml` once for the additional job. The manifest had one
Codex goal, `max_capsule_goals = 1`, `goal_index = 0`, `overflow = true` and
`replay_safe = true`. A test guard allowed one provision per identity.
The local job was already running before this invocation.

1. Capsule created the sandbox. Codex changed `need.some` to `need.every`,
   ran the failing fixture's test and wrote the Linux boot ID to an
   untracked file. The operator read the marker through Vercel.
2. The operator requested `fabric managed checkpoint JOB` and waited for
   acknowledgement before calling `vercel sandbox stop`. The authority
   superseded the first attempt and requested recovery.
3. The Mac spare was paired and listening but had no open session.
   The prewarmed placement path considered existing sessions only.
   After about 35 s the operator issued `fabric node ping SPARE` from
   the authority. Fabric then granted generation 2 without resubmission
   or a manual recovery request. Keep the spare connected before a trial.
4. The second grant's initial checkpoint matched the acknowledgement
   and the restore log. The scripted spare read the original marker
   and edited source. A separate Node process ran the original test on
   that copy. Both the steady and replacement attempts succeeded.

| Observation | Single sample |
| --- | ---: |
| Overflow submission accepted to running | 12,522 ms |
| Provider creation within that interval | 1,302 ms |
| Guest setup within that interval | 6,109 ms |
| Checkpoint request to acknowledgement | 1,105 ms |
| Acknowledgement to verified unavailability including operator work | 8,736 ms |
| Unavailability to second grant including manual intervention | 36,292 ms |
| Second grant to running | 157 ms |
| Workspace restore within that interval | 116,295 µs |

Job `01M9NR51N60T8CF6BJKQSTTSR0`. Journal sequences 23, 26, 30 and 31
record acknowledgement, supersession, grant and running. Checkpoint
`8e85685104a8641ec1b43e243dbb46d370bdd7dec8441f1938a16b85b2c471c3`.

## Limits and cleanup

An earlier local trial found an extra Codex slot on the authority. That
attempt was cancelled before any cloud creation. A first sandbox trial
used a shell fixture whose child process prevented safe capture.
Fabric reported `handoff_blocked` with `escaped_child`. The operator
cancelled instead of injecting a loss without acknowledgement.
Each of the two sandbox trials recorded release with HTTP 404. A separate
SDK process independently obtained HTTP 404 for each exact name with
`resume: false`. No cost reconciliation was performed.

Local tests `fence_only_the_live_attempt_from_its_node_is_live` and
`future_clock_old_writer_and_unacknowledged_capture_cannot_win` passed.
The live run confirms supersession. It did not inject a late report, run
a second model on the spare or demonstrate native conversation transfer.

## Local follow up

The prewarmed path now dials the pinned paired address when its session
is absent. A spare without a dialable address still needs to connect.
The preview and the model fence before provider stop retain their existing
session requirements.

```sh
cargo test --locked -p fabric --test e2e fleet_capsule_dials_a_paired_prewarmed_spare_without_a_manual_ping
```

With local TCP/TLS daemons and a scripted harness the test timed out on the
original path. After the fix, recovery used the acknowledged checkpoint with
no manual ping and no second provision. This change has not been retried on
Vercel. The timings above describe the original live build.

## Tested artifacts

The Mac ran a sprint debug build of Fabric 0.1.0. The Vercel guest was a
previously built Linux x86_64 runner, not a fresh release build. The image
contained Codex 0.172.0 with model route `openai/gpt-5.4-nano`.

| Artifact | SHA256 |
| --- | --- |
| Mac binary | `c479e9f7d23b5d3dc5aa16c55de401cc3470f2b303b9c89f7675073db4c5363c` |
| Linux runner | `d8567265f43e9e6fdfff78d0f491fa6664c27a247d5cec6f49e38f53edc255df` |
| Vercel worker actuator | `8fad606220af2691a36d03000565fbb02fdd3b424376a3e3098a0fd1e11733e3` |
| Capsule bridge entry | `b0f3b839182c414df28d67a9f69b3859342487985fd9b8625764b8d6dd3467d4` |
