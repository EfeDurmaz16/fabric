# Ten real Capsule tasks on one computer

A maintainer wants regression tests for nine adapters. Each Codex process
works from the same 407 files and adds one file. The owner reviews the
combined patch and checks that the tests catch ten specific regressions
before touching the checkout. The agents do not receive the mutation list.

## Prepare the sample

Use a trusted machine with Git, Python 3.10+, Node 24, pnpm, this Fabric
revision on PATH and a working Codex login. From the Fabric repository root:

```sh
example="$PWD/examples/capsule-fleet"
trial=$(mktemp -d)
cd "$trial"
git clone https://github.com/EfeDurmaz16/capsule.git deps
git -C deps checkout --detach f8540db8ed17f1f411781cd76f38addad6b327ec
(cd deps && pnpm install --frozen-lockfile --ignore-scripts)
mkdir project
git -C deps archive HEAD packages package.json tsconfig.base.json tsconfig.typecheck.json vitest.config.ts | tar -xf - -C project
cd project
git init -q
git add .
git -c user.name=Pilot -c user.email=demo@example.invalid commit -qm init
export FABRIC_HOME="$trial/authority"
fabric init
fabric doctor
python3 "$example/workload.py" plan
```

The plan checks the Git tree and reports estimated local slots when known.
It does not start jobs. Keep the new authority local. Set the same model
and reasoning effort for both runs before starting the daemon. Review the
prompts in `tasks.json`. Each execution below uses ten real Codex turns
and can incur charges. Neither script provisions cloud capacity.

## Choose a run

The optional direct baseline calls ten Codex processes on prepared copies.
Their outputs and private logs stay under the new directory. The timer
excludes copying and verification. Exit success alone does not prove quality.

```sh
python3 "$example/workload.py" direct --output "$trial/direct"
```

For Fabric, keep the full batch ID from the JSON result. A second invocation
on the same authority and identical inputs reconnects to the existing jobs.
Use a fresh authority for another timing sample.

```sh
python3 "$example/workload.py" fabric > "$trial/result.json"
batch=$(python3 -c 'import json,sys;print(json.load(open(sys.argv[1]))["batch"])' "$trial/result.json")
fabric ps "$batch"
fabric diff "$batch"
git status --short
```

## Check all ten together

Read the patches and the owner check first. This runs code with your host
permissions, including access to the dependency installation. Only run
trusted changes. Use the disposable sample above and never install the
check in a source repository. The command below refuses to replace a hook.

```sh
python3 - "$example/check.py" "$trial/deps" "$(command -v node)" <<'PY'
from pathlib import Path
import shlex, sys
check, deps, node = sys.argv[1:]
with Path(".git/fabric-verify").open("x") as script:
    print("export CI=true PATH=" + shlex.quote(str(Path(node).parent) + ":/usr/bin:/bin"), file=script)
    print(shlex.join([sys.executable, "-B", check, deps]), file=script)
PY
fabric accept "$batch" --all
```

Copy the printed verification command. The check typechecks, runs the ten
files together, then changes one behavior at a time in the temporary copy.
Each corresponding test must fail. Only after success, use the new approval
digest if you want the edits. With JSON use `digest` from each step.
`patch_digest` only identifies bytes and cannot approve anything.

```sh
fabric accept "$batch" --all --verify "$PREVIEW_DIGEST"
git status --short
fabric accept "$batch" --all --apply "$VERIFIED_DIGEST"
git status --short
```

For the direct baseline, review the ten copies for unrelated edits, then
copy each expected file into a clean export and run the same owner check:

```sh
mkdir "$trial/check"
git archive HEAD | tar -xf - -C "$trial/check"
python3 - "$example/tasks.json" "$trial" <<'PY'
import json, shutil, sys
from pathlib import Path
trial = Path(sys.argv[2])
for i, task in enumerate(json.loads(Path(sys.argv[1]).read_text())):
    path = task["path"]
    shutil.copyfile(trial / "direct" / str(i) / path, trial / "check" / path)
PY
(cd "$trial/check" && python3 -B "$example/check.py" "$trial/deps")
```

Stop the test daemon using the PID printed by `fabric init` after checking it still points
at the temporary authority. Keep results private.

## Observed run

One pair, December 13, 2026, Apple silicon, Node 22.23.2, Codex CLI 0.172.0.
Both launch paths requested gpt-6.2-sol with low effort via the same local
launcher. Direct ran first. Timings cover client dispatch through the last
process exit or the return of Fabric follow. Both exclude dependency setup,
agent output review and the checks. Direct also excludes preparing the ten
copies. The two launch paths use their own session handling.

| Local path | Wall seconds | Files | Passing tests | Target regressions detected |
| --- | ---: | ---: | ---: | ---: |
| Ten direct processes | 54.854 | 10 | 17 | 10/10 |
| One Fabric batch | 45.259 | 10 | 17 | 10/10 |

In the recorded batch, one runner handled ten primary attempts with zero
retries. Time from first job creation to last attempt end was 42.929 s.
Summed running time was 346.414 s. Overlap explains the difference.
Model cost was unknown. The sample used the CLI at 08b0bd7b. The new
CLI subsequently read the same batch and verified and applied all ten
outputs in the throwaway checkout. The [Capsule tests](https://github.com/EfeDurmaz16/capsule/pull/395)
include review edits. The scores above use the original outputs.

This pair cannot establish a speedup. Alternate the order and repeat on
fresh authorities before comparing performance. No paid worker, worker
failure or cross machine speedup was measured in this pair.
