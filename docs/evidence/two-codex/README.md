# Two Codex edits to the same README

On 2026-12-12 two Codex CLI 0.172.0 processes on one Mac edited independent
copies of the same Capsule README. The submitting CLI exited before the
edits finished. A new client saw both attempts running in 23 consecutive
samples spanning 9.46 seconds. Both reported success 11.56 seconds after
the first status sample. This is one observation, not an install benchmark.

## Try it

Use the [fleet build](../../start/install.md) and a working Codex model.
The following is a shorter version of the prompts. Model usage may cost money.
In a fresh directory, create a small Git project containing only public docs.

```sh
git clone --filter=blob:none --no-checkout https://github.com/EfeDurmaz16/capsule.git source
mkdir project
git -C source archive 2de4a789614fd95c87a20404857ca8dfae684bb0 README.md packages/cli/README.md packages/core/README.md docs/provider-matrix.md | tar -xf - -C project
cd project
git init -q
git add .
git -c user.name=pilot -c user.email=pilot@example.invalid commit -qm 'test: isolate public Capsule documentation'
fabric init
fabric run --goal "Shorten only the README opening to one sentence" \
  --goal "Add one Docker example from packages/cli/README.md before Providers in README.md"
```

Use the printed batch ID on the submitting node.

```sh
BATCH=your_batch_id
fabric ps "$BATCH" --watch
fabric diff "$BATCH"
git status --short
```

## Results

Both jobs started from snapshot `9353ac6407e7c2626272682e1532bf23d245e910b759ce65b61b5602a898a491`.

| Job | Verified result prefix | Only change |
| --- | --- | --- |
| `01M9NRTRGVFBMD7SF55VSFA8F6` | `6f23d3113693` | Replaced the two opening sentences on line 3 with one. |
| `01M9NRTRH85J1QPBF09VHH06ZP` | `a1b675fa839c` | Added a Docker command at line 23. |

The second edit matched the existing CLI guide exactly:

```sh
./node_modules/.bin/capsule run --image debian:bookworm-slim -- echo hello
```

The command was checked as text only. The diff flagged a shared path, not a
line conflict. Both results remained available and Git status was clean.
Nothing was merged or deployed.

## What failed first

The earlier scripted check missed a real Codex Git guard. Direct goals copy
files without Git metadata. For these fresh Codex jobs Fabric now requests
`workspace-write` and passes `--skip-git-repo-check` only for the managed
snapshot. Only submit trusted code. This does not change global settings.

The existing default model was also unavailable on this ChatGPT account.
The live run used a temporary local launcher that selected `gpt-6.2-sol`
with low reasoning effort for Codex exec. It performed no edits itself.
The successful debug build preceded a helper extraction in the same patch.
The run used a developer machine and an existing login. It does not establish
that an independent developer succeeded from the README alone.
