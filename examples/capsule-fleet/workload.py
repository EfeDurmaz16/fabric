"""Run the ten pinned Capsule tasks. No cloud configuration or new dependencies."""
import argparse
import concurrent.futures
import json
from pathlib import Path
import shutil
import subprocess
import time
import sys

HERE = Path(__file__).resolve().parent
TASKS = json.loads((HERE / "tasks.json").read_text())
TREE = "b77298f2dc68abb1a8db4ee81e58b041fb69d81e"


def git(*args):
    return subprocess.check_output(["git", *args], text=True).strip()


def direct(output):
    output = output.resolve()
    source = Path.cwd().resolve()
    if output.is_relative_to(source):
        raise SystemExit("Choose a new directory outside the project.")
    output.mkdir(mode=0o700)

    def run(item):
        index, task = item
        root = output / str(index)
        start = time.monotonic()
        with (output / f"{index}.log").open("wb") as log:
            result = subprocess.run(
                ["codex", "exec", "--skip-git-repo-check", "--sandbox", "workspace-write",
                 "--ephemeral", "--json", task["prompt"]],
                cwd=root, stdout=log, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL,
            )
        return dict(index=index, seconds=round(time.monotonic() - start, 3),
                    code=result.returncode, file=(root / task["path"]).is_file())

    for index in range(len(TASKS)):
        shutil.copytree(source, output / str(index), ignore=shutil.ignore_patterns(".git"))
    start = time.monotonic()
    with concurrent.futures.ThreadPoolExecutor(len(TASKS)) as pool:
        jobs = list(pool.map(run, enumerate(TASKS)))
    report = dict(seconds=round(time.monotonic() - start, 3), jobs=jobs)
    print(json.dumps(report))
    return int(any(job["code"] or not job["file"] for job in jobs))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=("plan", "fabric", "direct"))
    parser.add_argument("--output", type=Path, help="New private directory for direct runs")
    args = parser.parse_args()
    if git("rev-parse", "--show-prefix") or git("rev-parse", "HEAD^{tree}") != TREE:
        parser.error("Run at the root of the pinned Capsule sample.")
    if git("status", "--porcelain", "--ignored") or git("diff", "HEAD", "--name-only"):
        parser.error("Use a clean sample with no extra files.")
    if args.mode == "direct":
        if not args.output:
            parser.error("Direct mode needs --output.")
        return direct(args.output)
    if args.output:
        parser.error("--output is only for direct mode.")
    command = ["fabric", "run"]
    for task in TASKS:
        command.extend(["--goal", task["prompt"]])
    command.extend(["--plan" if args.mode == "plan" else "--follow", "--json"])
    start = time.monotonic()
    result = subprocess.run(command)
    print(f"Client elapsed {time.monotonic() - start:.3f} s", file=sys.stderr)
    return result.returncode


if __name__ == "__main__":
    raise SystemExit(main())
