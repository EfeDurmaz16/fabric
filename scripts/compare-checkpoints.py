#!/usr/bin/env python3
"""Compare two acknowledged Git outputs and optionally approve one reviewed candidate."""

import argparse
import base64
import json
import os
from pathlib import Path
import subprocess
import sys


def managed(*args):
    reply = subprocess.check_output(["fabric", "--json", "managed", *args])
    return json.loads(reply)


def preview(base, token):
    args = ["--base", base, "--target", base, "--input", token]
    review = managed("review-preview", *args)["preview"]
    print(f"review directory: {review['directory']}", file=sys.stderr)
    if review["format"] != "git" or review["status"] != "ready":
        raise ValueError(f"candidate needs manual review in {review['directory']}")
    candidate = review["candidate"]
    checkout = Path(review["directory"]) / "checkout"
    git_env = {key: value for key, value in os.environ.items() if not key.startswith("GIT_")}
    git_env.update(GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL=os.devnull)
    patch = subprocess.check_output([
        "git", "--no-replace-objects", "-C", str(checkout), "diff", "--no-ext-diff", "--no-textconv",
        "--no-color", "--binary", "--full-index", candidate["target_commit"],
        candidate["staged_tree"], "--",
    ], env=git_env)
    return {
        "input": token,
        "result": review["input"]["result"],
        "candidate": candidate["id"],
        "checkout": str(checkout),
        # Preserve arbitrary Git bytes, including non-UTF-8 file content.
        "patch_base64": base64.b64encode(patch).decode("ascii"),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base", required=True)
    parser.add_argument("--input", required=True, nargs=2, metavar=("A", "B"))
    parser.add_argument("--choose", help="exact candidate ID from a previous comparison")
    parser.add_argument("--operation-key", help="stable key for retrying this choice")
    args = parser.parse_args()
    if bool(args.choose) != bool(args.operation_key):
        parser.error("--choose and --operation-key must be supplied together")
    if args.input[0] == args.input[1]:
        parser.error("supply two distinct checkpoint inputs")
    candidates = [preview(args.base, token) for token in args.input]
    report = {"base": args.base, "candidates": candidates}
    if args.choose:
        selected = [item for item in candidates if item["candidate"] == args.choose]
        if len(selected) != 1:
            parser.error("--choose must match exactly one current reviewed candidate ID")
        choice = selected[0]
        approval = managed(
            "review-approve", "--base", args.base, "--target", args.base,
            "--input", choice["input"], "--candidate", args.choose,
            "--operation-key", args.operation_key,
        )
        report["selected"] = {
            "input": choice["input"], "result": choice["result"],
            "candidate": args.choose, "approval": approval["approval"]["approval"],
            "checkout": choice["checkout"],
        }
    print(json.dumps(report, ensure_ascii=True))


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as err:
        sys.exit(str(err))
