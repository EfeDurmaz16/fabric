#!/usr/bin/env python3
"""Run the Fluid filter lab, optionally including Fabric's placement decision."""
import argparse
import json
import os
from pathlib import Path
import platform
import struct
import subprocess
import tempfile

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
CHECKSUMS = {100: "14a90c190a978180", 1000: "a0c05ef7244adb80", 10000: "bd7065eee6faa600"}


def emit(**fields):
    print(json.dumps(fields), flush=True)


def capture(*cmd, **kwargs):
    return subprocess.check_output(cmd, cwd=ROOT, text=True, **kwargs).strip()


def measure(binary):
    rows = [json.loads(line) for line in capture(binary).splitlines()]
    if not rows:
        raise ValueError(f"No results from {binary}")
    for method in {r["method"] for r in rows}:
        group = [r for r in rows if r["method"] == method]
        if len(group) != 3 or {r["jobs"]: r["checksum"] for r in group} != CHECKSUMS:
            raise ValueError(f"{method} failed kernel v1 checks")
    for row in rows:
        emit(**row)


def allocations(tmp, binary):
    # Reuse the existing A/B counters, which only count processes named fabric.
    dylib = tmp / "counters.dylib"
    capture("cc", "-dynamiclib", "-O2", "scripts/perf-ab/counters.c", "-o", dylib)

    def count(reps):
        out = tmp / str(reps)
        out.mkdir()
        env = dict(os.environ, FABRIC_AB_COUNTS=str(out), DYLD_INSERT_LIBRARIES=str(dylib))
        capture(binary, f"{reps:02}", env=env)
        page, = out.glob("*.page")
        words = struct.unpack("<512Q", page.read_bytes())
        if page.read_bytes()[:8] != b"FABAB\x01\0\0" or words[2] != 1:
            raise ValueError("Incomplete allocation counters")
        return words[13:15]

    before = count(1)
    after = count(11)
    calls, size = (a - b for a, b in zip(after, before))
    emit(method="fabric-place-allocations", jobs=1000, allocation_calls=calls,
         requested_bytes=size)


def placement(tmp):
    output = capture("cargo", "build", "--locked", "-p", "fabric-core",
                     "--release", "--message-format=json")
    artifacts = (json.loads(line) for line in output.splitlines())
    lib = next(Path(path) for a in artifacts if a.get("target", {}).get("name") == "fabric_core"
               for path in a["filenames"] if path.endswith(".rlib"))
    binary = tmp / "fabric"
    capture("rustc", "--edition=2024", "-O", "-Clto=fat", "-Ccodegen-units=1",
            HERE / "place.rs", "--extern", f"fabric_core={lib}",
            "-L", f"dependency={lib.parent / 'deps'}", "-o", binary)
    measure(binary)
    if platform.system() == "Darwin":
        allocations(tmp, binary)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--place", action="store_true", help="include fabric-core release")
    parser.add_argument("--zig", action="store_true", help="include Zig ReleaseFast")
    parser.add_argument("--metal", action="store_true", help="include Swift Metal")
    parser.add_argument("--simd", action="store_true", help="compile all Rust filters on nightly")
    args = parser.parse_args()
    rustc = ["rustc", "+nightly"] if args.simd else ["rustc"]
    emit(kernel=1, candidates=64, host=platform.platform(), cpu=platform.machine(),
         filter_rustc=capture(*rustc, "-V"), placement_rustc=capture("rustc", "-V"))
    with tempfile.TemporaryDirectory() as path:
        tmp = Path(path)
        features = ["--cfg", "simd"] if args.simd else []
        capture(*rustc, "--edition=2024", "-O", "-Ctarget-cpu=native", *features,
                HERE / "filter.rs", "-o", tmp / "filter")
        measure(tmp / "filter")
        if args.place:
            placement(tmp)
        if args.zig:
            emit(zig=capture("zig", "version"))
            target = []
            if platform.system() == "Darwin" and platform.machine() == "arm64":
                target = ["-target", "aarch64-macos", "-mcpu=native"]
            capture("zig", "build-exe", "-O", "ReleaseFast", *target, HERE / "compare.zig",
                    f"-femit-bin={tmp / 'compare'}")
            measure(tmp / "compare")
        if args.metal:
            emit(swift=capture("swiftc", "--version"))
            capture("swiftc", "-O", HERE / "metal.swift", "-o", tmp / "metal")
            measure(tmp / "metal")


if __name__ == "__main__":
    main()
