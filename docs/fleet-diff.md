# Compare two agent outputs

Start two independent jobs with the same input. Use a trusted repository and
an authorized harness. Running both jobs may incur charges.

```sh
fabric run --goal "Improve the README opening for beginners" \
           --goal "Improve the README opening for operators" --follow
```

Set `BATCH` to the printed batch ID. Run these commands on the submitting node.

```sh
fabric diff "$BATCH"
fabric diff "$BATCH" --json
```

The report lists the common base snapshot and one alternative per job in
submission order. A changed path shows its mode and BLAKE3 content hashes.
A symlink hash covers the link text. The comparison never reads through a
link. The original checkout and both outputs remain separate. No changes
are applied, approved or published.

For a small text edit, the report shows the first differing line and the
changed span after trimming the common prefix and suffix of equal lines.
This can include unchanged lines between edits. Use the JSON document for
exact line endings. File contents may be sensitive. Avoid sharing the output
without reviewing it.

* `alternatives[].input` identifies the job, attempt, generation and
  acknowledged result. A null input means there was no verified successful
  output to show. Check `fabric ps "$BATCH"` and retry after completion.
* `alternatives[].changes` contains paths with before and after metadata.
  An absent side is null. A null edit means the hash and metadata are the
  available comparison. Binaries, files above 128 KiB and changed spans above
  16 KiB have no excerpt. Total excerpt bytes are capped at 1 MiB.
* `alternatives[].left_out` names cache folders the result does not hold.
  They are not deletions. `total` counts all of them and `folders` lists up
  to 32, each with its `path` and a `reason`: `setup` (an install makes it
  again), `next_build` (the next build makes it again) or `excluded`
  (`.fabricignore` or a secret rule kept all of it out). The field is absent
  when nothing was left out, and with a daemon from before this field.
* `overlaps` lists paths changed by more than one job. Two jobs editing
  different lines of the same file appear here too. This is a review hint.
  Use [the acceptance preview](fleet-console.md#apply-a-selection) to see whether Git can combine separate edits.

A successful process exit alone cannot identify a result. Fabric requires
a checkpoint acknowledgement for the same current primary attempt. The
authority checks the selected grant before and after reading the snapshots.
The CLI checks each selected result again after comparing the batch.
It overlaps up to four local inspections at a time in both passes and
keeps the original job order.
A result can still change after the report is printed. Always use the exact
selection when requesting a separate review.

The command compares direct batches staged as plain snapshots, including
files selected from a Git repository. Native Git checkpoints have their own
`fabric managed review-preview` workflow.

The local daemon compares the target and child manifests directly. It
checks the objects referenced by the starting, target and child snapshots,
including files that did not change. It only reconstructs changed content
needed for hashes and excerpts. A missing or corrupt object fails the diff.

For a batch, the CLI groups up to 128 acknowledged results per owner
request. Shared data objects are verified once per group. The daemon can
use up to four readers across concurrent reviews. Readers take blocks of
32 objects as capacity frees up. For a shared target, the daemon verifies
its layout once and loads up to eight small result manifests (at most
256 KiB encoded each) per window. Larger results stay sequential. It
applies the excerpt budget in submission order and still checks each
file's size and permissions in each manifest. For edited files, the request
can reuse up to 4 MiB of small excerpt inputs (at most 4,096 chunks). The
daemon drops them before replying. Large edits, content first needed by a
later sibling and inputs beyond those bounds can require additional reads.

Between requests, the daemon keeps a bounded set of verified lengths.
It reopens every distinct object and hashes the stored frame. A matching
object ID and frame digest allow reuse without decompression. Missing
objects fail even on a warm cache. The daemon keeps no file contents in
this cache.

If the daemon cannot return a batch, the CLI compares the selections
individually. It never retries a refused selection via an older operation.
Older daemons, unusual filesystem layouts and comparisons too large for a
control message use a private preview instead. This needs local space for
all three trees. Fabric removes them after comparison. An interruption can
leave scratch files in private node state. The 64 MiB file limit applies to
the target and result. A large file present only in an intermediate retry
snapshot is still verified. Fabric refuses an unverified handoff history.

A diff shows captured names. Applying them still requires a compatible
checkout. For example, a case-insensitive filesystem may reject two names
that differ only by case.
