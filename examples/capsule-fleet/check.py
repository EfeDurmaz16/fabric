"""Owner check for reviewed, trusted changes in a disposable Capsule sample."""
import json
from pathlib import Path
import subprocess
import sys

from workload import TASKS


def check(deps):
    # The sample contains no installed modules. Borrow an owner's trusted
    # install, never a path supplied by an agent. Only use a disposable copy.
    if (Path(".git")).exists():
        raise SystemExit("Use a disposable copy without Git metadata.")
    for name in [Path("."), *Path("packages").iterdir()]:
        modules = deps / name / "node_modules"
        if modules.is_dir():
            (name / "node_modules").symlink_to(modules, target_is_directory=True)
    tools = deps / "node_modules/.bin"
    subprocess.run([tools / "tsc", "--noEmit", "-p", "tsconfig.typecheck.json"], check=True)
    suite = [tools / "vitest", "run", "--maxWorkers=5", "--reporter=json"]
    paths = [task["path"] for task in TASKS]
    for path in paths:
        if not Path(path).is_file():
            raise SystemExit(f"Missing {path}")
    passes = json.loads(subprocess.check_output([*suite, *paths]))
    seen = {Path(row["name"]).resolve() for row in passes["testResults"]
            if row["status"] == "passed" and any(
                case["status"] == "passed" for case in row["assertionResults"])}
    if seen != {Path(path).resolve() for path in paths}:
        raise SystemExit("Not every output contributed a passing test.")
    for task in TASKS:
        source = Path(task["impl"])
        before = source.read_text()
        if before.count(task["needle"]) != 1:
            raise SystemExit(f"Wrong source revision for {source}")
        try:
            source.write_text(before.replace(task["needle"], task["replace"]))
            run = subprocess.run([*suite, task["path"]], stdout=subprocess.PIPE)
            rows = json.loads(run.stdout)["testResults"]
            if (run.returncode != 1 or len(rows) != 1
                    or Path(rows[0]["name"]).resolve() != Path(task["path"]).resolve()
                    or not any(case["status"] == "failed" for case in rows[0]["assertionResults"])):
                raise SystemExit(f"No failing test for {task['path']}")
        finally:
            source.write_text(before)
    print(f"Verified {len(paths)} outputs and {len(TASKS)} distinct regressions.")


if __name__ == "__main__":
    check(Path(sys.argv[1]).resolve(strict=True))
