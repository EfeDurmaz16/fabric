# Hand a reviewed checkpoint to a fresh harness

Use [fleet_context.py](../scripts/fleet_context.py) to start an independent
Claude Code or Codex job on the local Fabric authority. This makes a **fork**.
The source can keep running. For an exclusive change of harness within the
same job use [managed continue](managed-jobs.md#switch-between-claude-code-and-codex).

## Review before submission

Use a trusted Fabric CLI on PATH or set `FABRIC_BIN` to its absolute path.
Use Python 3.9+ on macOS or Linux. Choose a private review directory outside
the workspace. The examples assume a running managed job in `JOB`.

```sh
fabric managed note "$JOB" --decision "Keep strict mode" --reason "Avoid ambiguous input"
fabric managed note "$JOB" --question "Are trailing bytes rejected?"
fabric managed checkpoint "$JOB"
fabric inspect "$JOB" --json
```

Wait for the current primary attempt's latest `checkpoint_ack` in
`inspection.evidence`. Set `SNAPSHOT` to that row's `ref` (the managed
snapshot ID). Its `digest` identifies the checkpoint cut. A capture alone
does not establish that the authority holds verified bytes.

```sh
REVIEW=$(mktemp -d)/context.json
python3 scripts/fleet_context.py "$JOB" "$REVIEW" --snapshot "$SNAPSHOT" --target claude
cat "$REVIEW"
```

The first call uses local inspection and `fabric run --plan`. It creates a
new mode 0600 file and prints a receipt with `review_sha256`. Check every
field, including which outstanding questions the next agent should address.
Set `DIGEST` to the reviewed receipt's hash. **Submission can incur model costs.**

```sh
python3 scripts/fleet_context.py "$JOB" "$REVIEW" --snapshot "$SNAPSHOT" --target claude --submit "$DIGEST"
```

Only submission returns the new `job` ID. Use `fabric inspect` to check
the attempt and its `initial_checkpoint`. Admission alone says nothing
about execution. Retrying an unchanged submission reuses the operation key.
If the source changed after a lost reply, check `fabric managed ls` before
preparing a new review, since a new digest requests a distinct job.

## What crosses the boundary

- Context schema 1 carries the source job and revision, destination harness
  and owner node, snapshot, goal, decisions with reasons, acknowledgement
  sequence, attempt and cut digest, and remaining work from unanswered
  question notes. Record at least one open question. No session history,
  provider details, approval, program or environment fields are copied.
- Submission reads the authority again and checks both the review hash
  and the exact UTF-8 file bytes against the new projection. The digest
  identifies reviewed bytes. The local authority supplies provenance.
  A changed revision, newer acknowledgement or a different target requires
  a fresh review. Inspection and admission are separate operations. A later
  source edit cannot alter the selected immutable snapshot.
- The helper builds a private, single-goal fleet manifest from the projection.
  It pins placement to the owner and sets the acknowledged snapshot as
  `base`. The new harness receives a short instruction and the reviewed
  JSON as its goal. Fabric records it like any other goal. No native session
  resumes. There is no Capsule route or transfer of the source job's policy.
- Goal and note text must be printable single lines. The complete prompt
  must fit 16 KiB. The [PSF credential check](../scripts/psf_check.py)
  and additional checks reject recognized credentials and conversation
  markers. These checks cannot detect every private detail or malicious
  instruction. Only use approved text and workspace content. The helper
  does not scan files in a snapshot or isolate a model from its own tools.

## Reproduce locally

```sh
python3 -B -m unittest discover -s scripts -p test_fleet_context.py
python3 -B scripts/fleet_context_smoke.py target/debug/fabric
```

The smoke test uses a loopback daemon, temporary home and scripted Codex
and Claude binaries. It changes a file after acknowledgement, checks that
the new Claude attempt succeeds with the earlier bytes and exact reviewed
brief, and repeats submission to verify one admission. It makes no model
calls and does not measure how well a model understands the brief.
