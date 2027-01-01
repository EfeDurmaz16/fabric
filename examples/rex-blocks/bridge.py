"""Typed operations shared by the three Rex blocks. No shell or model credentials."""

import fcntl
import hashlib
import json
import os
import re
import subprocess
import sys
import time
from pathlib import Path

ROOT = Path.home() / ".local/share/fabric-rex"
MODEL = "gpt-6.2-sol"
BIN = ROOT / "bin/fabric"
ENV = {
    "HOME": str(Path.home()),
    "PATH": "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin",
    "FABRIC_HOME": str(ROOT / "node"),
    "GIT_TERMINAL_PROMPT": "0",
}


def check(condition, message):
    if not condition:
        raise ValueError(message)


def project_id(path):
    return hashlib.sha256(os.fsencode(path)).hexdigest()[:24]


def save(file, data):
    tmp = file.with_suffix(".new")
    tmp.write_text(json.dumps(data))
    tmp.replace(file)


def call(repo, *args):
    p = subprocess.run(
        [BIN, "--non-interactive", "--json", *args],
        cwd=repo,
        check=False,
        capture_output=True,
        timeout=12,
        env=ENV,
    )
    if p.returncode:
        err = json.loads(p.stderr.splitlines()[-1]) if p.stderr else {}
        raise ValueError(
            f"{err.get('reason', 'fabric_error')}: {err.get('message', 'Command failed')}"
        )
    return json.loads(p.stdout)


def git(repo, *args):
    return (
        subprocess.check_output(
            ["git", *args], cwd=repo, env=ENV, timeout=5, stderr=subprocess.DEVNULL
        )
        .decode()
        .strip()
    )


def clean_head(repo):
    check(
        not git(repo, "status", "--porcelain", "--untracked-files=normal"),
        "Dirty checkout",
    )
    return git(repo, "rev-parse", "--verify", "HEAD")


def fleet(repo):
    report = call(repo, "doctor", "--model", MODEL)["report"]
    facts = {f["name"]: f["value"] for f in report["facts"]}
    node = call(repo, "node", "id")["node"]
    peers = call(repo, "node", "ls")["peers"]
    active = [
        {
            "job": j["job"],
            "state": j["state"],
            "runner": j.get("runner_name") or j.get("runner"),
        }
        for j in call(repo, "ps")["outcomes"]
        if j["state"] not in ("failed", "succeeded", "cancelled")
    ]
    return {
        "active": active,
        "node": node["node"],
        "name": node.get("name"),
        "os": facts.get("os"),
        "slots": facts.get("authority.runner_slots"),
        "free": facts.get("authority.estimated_available_slots"),
        "codex": facts.get("codex.login"),
        "model": MODEL,
        "peers": [str(p.get("node", p.get("id", "?"))) for p in peers],
    }


def command(goals, overflow):
    return [
        "run",
        "--model",
        MODEL,
        "--harness",
        "codex",
        *(["--no-restart"] if overflow else []),
        *["--goal=" + g for g in goals],
    ]


def cloud():
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import burst

    return burst


def progress(path):
    data = json.loads((cloud().home_for(path) / "status.json").read_text())
    if (
        data["phase"] not in ("finished", "failed")
        and time.time() - data["updated"] > 600
    ):
        raise ValueError(
            "Supervisor stopped responding. Check Daytona before retrying."
        )
    return data


def operate(repo, path, op, args):
    # Keep the view's most recent selection separate from immutable batch IDs.
    view = path
    latest = json.loads(view.read_text()) if view.exists() else {}
    selected = args.get("batch") or latest.get("plan")
    state = {}
    if selected:
        check(re.fullmatch("[0-9a-f]{64}", selected), "Invalid batch")
        path = view.with_name(selected + ".json")
        if path.exists():
            state = json.loads(path.read_text())
        elif latest.get("plan") == selected:
            state = latest
    check(
        op == "plan" or not args.get("batch") or state, "Unknown batch in this project"
    )
    if op == "fleet":
        data = fleet(repo)
        if state.get("overflow") and state.get("batch"):
            run = progress(path)
            data["cloud"] = {
                k: run[k]
                for k in ("phase", "mac", "daytona", "deleted", "failure")
                if k in run
            }
        return data
    if op in ("plan", "start"):
        head = clean_head(repo)
        if op == "plan":
            goals = json.loads(args["goals"])
            check(
                isinstance(goals, list)
                and 1 <= len(goals) <= 8
                and all(
                    isinstance(g, str) and 0 < len(g.strip()) <= 2048 and "\0" not in g
                    for g in goals
                ),
                "Expected 1 to 8 text goals",
            )
        else:
            check(
                args["batch"] == state.get("plan") and head == state.get("head"),
                "Plan changed. Preview the goals again.",
            )
            goals = state["goals"]
        overflow = (
            args.get("overflow") == "daytona"
            if op == "plan"
            else state.get("overflow", False)
        )
        if overflow:
            check(len(goals) <= 2, "One Mac slot and at most one Daytona worker")
            overflow = len(goals) > 1
        cmd = command(goals, overflow)
        plan = call(repo, *cmd, "--plan")
        batch = plan["batch"]
        if op == "plan":
            path = view.with_name(batch + ".json")
            # Fabric hashes the staged files, not the commit. An explicit
            # replan on an equivalent HEAD needs a fresh review, never a rerun.
            saved = json.loads(path.read_text()) if path.exists() else {}
            if saved.get("head") != head:
                saved.update(plan=batch, goals=goals, head=head, overflow=overflow)
                saved.pop("digest", None)
                save(path, saved)
            save(view, {"plan": batch})
            return {
                "batch": batch,
                "goals": goals,
                "head": head,
                "files": plan["files"],
                "capacity": {"local_slot_ceiling": 1, "daytona_limit": 1, "minutes": 10}
                if overflow
                else plan.get("capacity"),
                "overflow": overflow,
                "model": MODEL,
                "submitted": saved.get("batch") == batch,
            }
        check(batch == args["batch"], "Inputs changed. Plan again.")
        if state.get("batch") == batch:
            save(view, {"plan": batch})
            if state.get("overflow"):
                info = progress(path)
                return {
                    "batch": batch,
                    "jobs": info.get("jobs", []),
                    "phase": info["phase"],
                    "reused": True,
                }
            return {
                "batch": batch,
                "jobs": call(repo, "ps", batch)["jobs"],
                "reused": True,
            }
        login = subprocess.run(
            ["codex", "login", "status"],
            env=ENV,
            check=False,
            capture_output=True,
            timeout=4,
        )
        check(
            login.returncode == 0 and b"ChatGPT" in login.stdout + login.stderr,
            "Sign in to Codex with ChatGPT first",
        )
        if overflow:
            check(
                args.get("allow") == "daytona",
                "Review the cloud plan and pass --allow-daytona",
            )
            cloud().launch(path)
            state["batch"] = batch
            save(path, state)
            save(view, {"plan": batch})
            return {"batch": batch, "jobs": [], "phase": "starting"}
        result = call(repo, *cmd, "--expect-batch", batch)
        check(
            result["batch"] == batch,
            "Submitted snapshot changed. Inspect Fabric before retrying.",
        )
        state["batch"] = batch
        save(path, state)
        save(view, {"plan": batch})
        return {k: result[k] for k in ("jobs", "batch", "base")}
    batch = args.get("batch") or state.get("batch")
    if op == "jobs" and not state.get("batch"):
        return {
            "batch": state.get("plan"),
            "planned": "plan" in state,
            "overflow": state.get("overflow", False),
            "goals": state.get("goals", []),
            "outcomes": [],
        }
    check(
        batch and batch == state.get("batch"), "Select this project's submitted batch"
    )
    if state.get("overflow"):
        info = progress(path)
        if op == "jobs":
            return {
                "batch": batch,
                "goals": state["goals"],
                "outcomes": info.pop("outcomes", []),
                "cloud": info,
            }
        check(
            info["phase"] == "finished"
            and info.get("deleted")
            and len(info["outcomes"]) == 2
            and all(i["state"] == "succeeded" for i in info["outcomes"]),
            "Wait for successful jobs and confirmed cleanup",
        )
        if op != "diff" and "edits" in info:
            check(
                set(info["edits"]) == set(info["jobs"]) and all(info["edits"].values()),
                "At least one agent produced no edit. Inspect diff before a new plan.",
            )
        home = cloud().home_for(path)
        with cloud().authority(home):
            previous = ENV["FABRIC_HOME"]
            ENV["FABRIC_HOME"] = str(home)
            try:
                return review(repo, op, args, batch, state, path)
            finally:
                ENV["FABRIC_HOME"] = previous
    if op == "jobs":
        status = call(repo, "ps", batch)
        return {"batch": batch, "outcomes": status["outcomes"], "goals": state["goals"]}
    return review(repo, op, args, batch, state, path)


def review(repo, op, args, batch, state, path):
    if op == "diff":
        return call(repo, "diff", batch)
    check(op in ("preview", "accept"), "Unknown operation")
    check(state["head"] == clean_head(repo), "Checkout HEAD changed")
    # Preview must never spend a third model turn on conflict resolution.
    cmd = ["accept", batch, "--all", "--no-merge"]
    preview = call(repo, *cmd)
    check(
        preview.get("patch") and preview["head"] == state["head"],
        "No complete patch for this HEAD. Review with Fabric CLI.",
    )
    if op == "preview":
        state["digest"] = preview["digest"]
        save(path, state)
        return preview
    check(
        args["digest"] == state.get("digest") == preview["digest"],
        "Preview digest mismatch",
    )
    check(
        not preview.get("verification")
        or preview["verification"]["status"] == "passed",
        "Owner verification required. Use the trusted Fabric CLI.",
    )
    result = call(repo, *cmd, "--apply", args["digest"])
    check(
        result["applied"] and result["patch_digest"] == preview["patch_digest"],
        "Unexpected apply receipt. Inspect the checkout.",
    )
    return result


def dispatch(project, op, args):
    check(
        len(project) == 24 and all(c in "0123456789abcdef" for c in project),
        "Invalid project",
    )
    folder = ROOT / "projects" / project
    repo = Path((folder / "root").read_text()).resolve(strict=True)
    check(
        project_id(repo) == project
        and git(repo, "rev-parse", "--show-toplevel") == str(repo),
        "Project moved",
    )
    with (folder / "lock").open("a") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        result = operate(repo, folder / "batch.json", op, args)
        # Fabric's suggested shell commands target the default node, not ours.
        result.pop("next", None)
    return {**result, "ok": True, "project": repo.name}


if __name__ == "__main__":
    os.umask(0o077)
    try:
        response = dispatch(sys.argv[1], sys.argv[2], json.load(sys.stdin))
    except (
        ValueError,
        OSError,
        KeyError,
        TypeError,
        IndexError,
        subprocess.SubprocessError,
    ) as exc:
        response = {
            "ok": False,
            "error": str(exc)[:350]
            if isinstance(exc, ValueError)
            else type(exc).__name__,
        }
    print(json.dumps(response, ensure_ascii=False))
