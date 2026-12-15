"""Compare complete fabric-sync exchanges on local pipes. Raw CSV to stdout, medians to stderr."""

import argparse
import csv
import hashlib
import json
import os
from pathlib import Path
import resource
import shutil
from statistics import median
import subprocess
import sys
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
CAPSULE = "f8540db8ed17f1f411781cd76f38addad6b327ec"
MODES = ("legacy", "incremental")
PHASES = ("cold", "repeat", "edit", "pull")


def edit(tree, commit):
    if commit == CAPSULE:
        path = tree / "packages/cli/src/edge-deploy-config.ts"
        old = path.read_bytes()
        new = old.replace(b"Local module path, resolved from the working directory.",
                          b"Local module path relative to the current working directory.")
        if (len(old), len(new)) != (2540, 2545):
            raise RuntimeError("Unexpected Capsule fixture")
        path.write_bytes(new)
    else:
        path = next((p for p in sorted(tree.glob("*")) if p.name.lower().split(".")[0] == "readme"
                     and not p.is_symlink() and p.is_file()), tree / "README.md")
        if path.is_symlink():
            raise RuntimeError("Cannot edit a symlink")
        with path.open("ab") as out:
            out.write(b"\nOne local fabric-sync edit.\n")
    return str(path.relative_to(tree))


def contents(tree):
    entries = {}
    for path in tree.rglob("*"):
        if path.is_symlink():
            entries[path.relative_to(tree)] = (0, os.readlink(path))
        elif path.is_file():
            entries[path.relative_to(tree)] = (path.stat().st_size,
                                               hashlib.sha256(path.read_bytes()).digest())
    return entries


def cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def trial(root, binary, archive, commit, mode):
    # fabric-store clears inherited GIT_* before invoking git. Set the ceiling at exec.
    git = root / "git"
    git.write_text('#!/bin/sh\nexport GIT_CEILING_DIRECTORIES="$HOME"\nexec "$REAL_GIT" "$@"\n')
    git.chmod(0o700)
    ssh = root / "ssh"
    ssh.write_text('#!/bin/sh\nexec "$BIN" serve target\n')
    ssh.chmod(0o700)
    env = dict(HOME=str(root), PATH=f"{root}:/usr/bin:/bin", REAL_GIT=shutil.which("git"),
               BIN=str(binary), FABRIC_SYNC_SSH=str(ssh), LC_ALL="C",
               FABRIC_SYNC_INCREMENTAL="1" if mode == "incremental" else "0")
    tree = root / ("capsule" if commit == CAPSULE else "source")
    tree.mkdir()
    subprocess.run(["tar", "xf", "-", "-C", tree], input=archive, check=True)
    dest = root / "restored" / tree.name
    source = contents(tree)
    rows = []
    for phase in PHASES:
        if phase == "edit":
            changed = edit(tree, commit)
            source = contents(tree)
        pull = phase == "pull"
        env["FABRIC_SYNC_HOME"] = str(root / ("reader" if pull else "sender"))
        command = [binary, "pull" if pull else "push", "pipe:target",
                   "--tree", dest if pull else tree, "--json"]
        before = cpu()
        start = time.monotonic_ns()
        result = subprocess.run(command, cwd=root, env=env, capture_output=True, timeout=300)
        wall_us = (time.monotonic_ns() - start) // 1000
        cpu_us = round((cpu() - before) * 1e6)
        if result.returncode:
            raise RuntimeError((phase, result.stdout, result.stderr))
        report = json.loads(result.stdout)["sync"]
        wire = report["wire"]
        wire_mode = wire.pop("mode")
        if wire_mode != ("legacy" if pull else mode) or min(wire["sent_bytes"], wire["received_bytes"]) <= 0:
            raise RuntimeError((phase, mode, wire_mode, wire))
        # A Git archive has no index. Fabric's secret policy may omit e.g. names.env.
        if not pull:
            omitted = {Path(p) for p in report["left_behind"]}
            expected = {p: data for p, data in source.items() if p not in omitted}
        if report["files"] != len(expected) or (phase == "edit" and Path(changed) not in expected):
            raise RuntimeError(("Incomplete archive", report["files"], len(expected), omitted))
        if phase == "repeat" and report["objects_sent"]:
            raise RuntimeError("Unchanged push resent data objects")
        if pull and (rows[-1]["snapshot"] != report["snapshot"] or contents(dest) != expected):
            raise RuntimeError("Fresh pull differs from edited source")
        rows.append(dict(mode=mode, wire_mode=wire_mode, phase=phase,
                         files=len(expected), excluded=len(source) - len(expected),
                         source_bytes=sum(n for n, _ in expected.values()),
                         objects_sent=report["objects_sent"], snapshot=report["snapshot"],
                         wall_us=wall_us, cpu_us=cpu_us, **wire,
                         total_bytes=wire["sent_bytes"] + wire["received_bytes"]))
    return [dict(edit=changed, **row) for row in rows]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", type=Path, default=ROOT, help="Local Git checkout (default Fabric)")
    parser.add_argument("--ref", default="HEAD")
    parser.add_argument("--binary", type=Path, help="Existing fabric-sync (default build offline, release)")
    parser.add_argument("--pairs", type=int, default=3)
    args = parser.parse_args()
    if args.pairs < 1:
        parser.error("--pairs must be positive")
    binary = args.binary
    if not binary:
        subprocess.run(["cargo", "build", "--offline", "--locked", "--release", "-p", "fabric-sync"],
                       cwd=ROOT, check=True, stdout=sys.stderr)
        binary = ROOT / os.getenv("CARGO_TARGET_DIR", "target") / "release/fabric-sync"
    binary = binary.resolve()
    git = ["git", "-C", args.repo]
    env = dict(os.environ, GIT_NO_LAZY_FETCH="1", GIT_ALLOW_PROTOCOL="")
    commit = subprocess.check_output(git + ["rev-parse", "--verify", "--end-of-options",
                                            args.ref + "^{commit}"], env=env, text=True).strip()
    archive = subprocess.check_output(git + ["archive", "--format=tar", commit], env=env)
    ids = dict(commit=commit, archive_sha256=hashlib.sha256(archive).hexdigest(),
               binary_sha256=hashlib.sha256(binary.read_bytes()).hexdigest())
    rows = []
    for pair in range(1, args.pairs + 1):
        for position, mode in enumerate(MODES if pair % 2 else MODES[::-1], 1):
            with tempfile.TemporaryDirectory() as tmp:
                samples = trial(Path(tmp).resolve(), binary, archive, commit, mode)
            rows.extend(dict(**ids, pair=pair, position=position, **row) for row in samples)
    writer = csv.DictWriter(sys.stdout, fieldnames=rows[0].keys())
    writer.writeheader()
    writer.writerows(rows)
    print(f"{commit}, {rows[0]['files']} files, {rows[0]['excluded']} excluded, {args.pairs} pairs",
          file=sys.stderr)
    print("Median bytes including hello and bye, legacy -> incremental", file=sys.stderr)
    for phase in PHASES:
        legacy, incremental = (median(r["total_bytes"] for r in rows
                                      if r["phase"] == phase and r["mode"] == mode) for mode in MODES)
        print(f"{phase:6} {legacy:12,} -> {incremental:12,} ({incremental / legacy - 1:+.2%})",
              file=sys.stderr)


if __name__ == "__main__":
    main()
