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
* `overlaps` lists paths changed by more than one job. Two jobs editing
  different lines of the same file appear here too. This is a review hint.
  Fabric does not try to resolve a conflict.

A successful process exit alone cannot identify a result. Fabric requires
a checkpoint acknowledgement for the same current primary attempt. The
authority checks the selected grant before and after materializing a private
preview. The CLI checks each selected result again after comparing the batch.
A result can still change after the report is printed. Always use the exact
selection when requesting a separate review.

The command compares direct batches staged as plain snapshots, including
files selected from a Git repository. Native Git checkpoints have their own
`fabric managed review-preview` workflow. Each comparison needs local space
for the starting, target and child snapshots. Scratch copies are removed
after comparison. An interrupted process may leave temporary review data
inside the private node state. The command refuses files above 64 MiB or
when it cannot verify the handoff history from available evidence.
