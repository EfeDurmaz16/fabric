"""Typed operations shared by the three Rex blocks. No shell or model credentials."""

import fcntl
import hashlib
import json
import os
import re
import subprocess
import sys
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


def operate(repo, path, op, args):
    if op == "fleet":
        return fleet(repo)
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
        cmd = [
            "run",
            "--model",
            MODEL,
            "--harness",
            "codex",
            *["--goal=" + g for g in goals],
        ]
        plan = call(repo, *cmd, "--plan")
        batch = plan["batch"]
        if op == "plan":
            path = view.with_name(batch + ".json")
            if not path.exists():
                save(path, {"plan": batch, "goals": goals, "head": head})
            save(view, {"plan": batch})
            return {
                "batch": batch,
                "goals": goals,
                "head": head,
                "files": plan["files"],
                "capacity": plan.get("capacity"),
                "model": MODEL,
                "submitted": False,
            }
        check(batch == args["batch"], "Inputs changed. Plan again.")
        if state.get("batch") == batch:
            save(view, {"plan": batch})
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
        result = call(repo, *cmd)
        check(
            result["batch"] == batch,
            "Submitted snapshot changed. Inspect Fabric before retrying.",
        )
        state["batch"] = batch
        save(path, state)
        save(view, {"plan": batch})
        return {k: result[k] for k in ("jobs", "batch", "base")}
    batch = args.get("batch") or state.get("batch")
    if not batch and op == "jobs":
        return {
            "batch": state.get("plan"),
            "planned": "plan" in state,
            "goals": state.get("goals", []),
            "outcomes": [],
        }
    check(
        batch and batch == state.get("batch"), "Select this project's submitted batch"
    )
    if op == "jobs":
        status = call(repo, "ps", batch)
        return {"batch": batch, "outcomes": status["outcomes"], "goals": state["goals"]}
    if op == "diff":
        return call(repo, "diff", batch)
    check(op in ("preview", "accept"), "Unknown operation")
    check(state["head"] == clean_head(repo), "Checkout HEAD changed")
    cmd = ["accept", batch, "--all"]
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
