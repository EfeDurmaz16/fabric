#!/usr/bin/env python3
"""Run two headless turns with an external ACP executable and one Fabric job."""

import argparse
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time


def run(command, env, cwd):
    result = subprocess.run(
        command, env=env, cwd=cwd, capture_output=True, text=True, timeout=90
    )
    if result.returncode != 0:
        raise RuntimeError(f"{command[:3]} failed:\n{result.stdout}{result.stderr}")
    return result.stdout.strip()


def turn(fabric, env, cwd, harness, command, job, prompt, expected):
    output = run([fabric, "job", command, job, "--headless", "--prompt", prompt], env, cwd)
    answer, _, last_line = output.rpartition("\n")
    prefix = f"{harness} session "
    if expected not in answer or not last_line.startswith(prefix) or last_line == prefix:
        raise RuntimeError(f"Expected the answer marker and an ACP session ID:\n{output}")
    return last_line.removeprefix(prefix)


def wait_for_node(fabric, node, env, cwd):
    deadline = time.monotonic() + 15
    while node.poll() is None and time.monotonic() < deadline:
        result = subprocess.run(
            [fabric, "node", "id"], env=env, cwd=cwd, capture_output=True, timeout=2
        )
        if result.returncode == 0:
            return
        time.sleep(0.1)
    raise RuntimeError("Fabric daemon did not become ready")


def scenario(args, home):
    repo = home / "repo"
    repo.mkdir()
    state = home / ".fabric"
    state.mkdir(mode=0o700)
    (state / "harness.toml").write_text(
        f'[acp."{args.agent}"]\nstate_dir = "{args.state_dir}"\n', encoding="utf-8"
    )

    env = os.environ.copy()
    env.update(
        HOME=str(home),
        FABRIC_HOME=str(state),
        GIT_CONFIG_NOSYSTEM="1",
        GIT_CONFIG_GLOBAL=os.devnull,
    )
    if args.agent == "fabric-fake-agent":
        env.update(FAKE_STATE_DIR=str(home / args.state_dir), FAKE_LOAD="1", FAKE_RESUME="0")
    harness = f"acp:{args.agent}"
    run(["git", "init", "-q"], env, repo)
    run(
        ["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@example.test",
         "commit", "-q", "--allow-empty", "-m", "fixture"],
        env, repo,
    )

    fabric = str(args.fabric.resolve(strict=True))
    with (home / "node.log").open("w+") as log:
        node = subprocess.Popen(
            [fabric, "serve", "--listen", "127.0.0.1:0"],
            env=env, cwd=repo, stdout=log, stderr=log,
        )
        try:
            wait_for_node(fabric, node, env, repo)
            job = run(
                [fabric, "job", "new", "--repo", str(repo), "--goal", "ACP integration check",
                 "--harness", harness],
                env, repo,
            )
            initial = turn(
                fabric, env, repo, harness, "run", job, args.first_prompt, args.first_answer
            )
            run([fabric, "job", "suspend", job], env, repo)
            resumed = turn(
                fabric, env, repo, harness, "resume", job, args.next_prompt, args.next_answer
            )
            if initial != resumed:
                raise RuntimeError(f"Session changed from {initial} to {resumed}")
            if args.agent == "fabric-fake-agent":
                # The fixture can reuse an ID on a fresh launch. Check that it
                # actually loaded its earlier state and kept both prompts.
                record = json.loads((home / args.state_dir / f"{initial}.json").read_text())
                prompts = [entry["text"] for entry in record["prompts"]]
                if prompts != [args.first_prompt, args.next_prompt] or not record["loaded_from"]:
                    raise RuntimeError("Fixture did not load and continue the first turn")
            print(f"Job {job} completed both turns with ACP session {initial}")
        except (OSError, RuntimeError, subprocess.SubprocessError):
            log.seek(0)
            print(log.read(), file=sys.stderr, end="")
            raise
        finally:
            node.terminate()
            try:
                node.wait(timeout=5)
            except subprocess.TimeoutExpired:
                node.kill()
                node.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fabric", type=Path, required=True, help="path to the Fabric executable")
    parser.add_argument("--agent", default="fabric-fake-agent", help="executable name on PATH")
    parser.add_argument("--state-dir", default=".fake-agent", help="agent state path under HOME")
    parser.add_argument("--first-prompt", default="first fixture turn")
    parser.add_argument("--first-answer", default="echo: first fixture turn")
    parser.add_argument("--next-prompt", default="second fixture turn")
    parser.add_argument("--next-answer", default="echo: second fixture turn")
    args = parser.parse_args()
    if (
        not re.fullmatch(r"[A-Za-z0-9_.-]+", args.agent)
        or args.agent.startswith("-")
        or args.agent in {".", ".."}
    ):
        parser.error("--agent must be an executable name")
    if not re.fullmatch(r"[A-Za-z0-9_.-]+(/[A-Za-z0-9_.-]+)*", args.state_dir) or any(
        part in {".", ".."} for part in args.state_dir.split("/")
    ):
        parser.error("--state-dir must be a relative path under HOME")
    if not args.first_answer or not args.next_answer:
        parser.error("answer markers must be non-empty")
    try:
        with tempfile.TemporaryDirectory(prefix="fabric-acp-", dir="/tmp") as root:
            scenario(args, Path(root).resolve())
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
