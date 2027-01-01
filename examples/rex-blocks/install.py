#!/usr/bin/python3 -I
"""Install Fabric blocks for Rex on a Mac and preview two tasks without a model."""

import argparse
import hashlib
import json
import os
import platform
import select
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zipfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

HOME = Path.home()
ROOT = HOME / ".local/share/fabric-rex"
CLI = HOME / ".local/bin/fabric-rex"
SKILL = HOME / ".agents/skills/fabric-rex"
SOURCE = "b79e94fca13f3f60414d517e628378e6b29def0e"
REVISION = "5314a3b91496b3eb4a437b3b9417461b2d769e43"
# GitHub Actions Fleet preview run 53156327256. These assets expire.
PAIRS = {
    "arm64": (
        "aarch64",
        18409620056,
        "0cbd6d20b3b0c97208591aa918a5b64e8c181193fb1e0f7c5bfac2f0a2e29a29",
    ),
    "x86_64": (
        "x86_64",
        18409990849,
        "58163a86649e4b641ca10e5830c4fc9960bde47d6ceeaa717db5476f013f7742",
    ),
}
HELPER = Path("Rex Server.rex/Contents/MacOS/rex")
DMG = "https://blob.superlogical.com/public/rex-app/preview-arm64/Rex-1.0.2-2512.dmg"
DMG_SHA = "992514a20f335e9ee3fada32d923b14fcb10d0af8fe73ad0975e90603b4d49b2"


def require(ok, message):
    if not ok:
        raise ValueError(message)


def run(*args, cwd=None, timeout=60):
    try:
        return subprocess.check_output(
            args, cwd=cwd, timeout=timeout, text=True
        ).strip()
    except subprocess.CalledProcessError as exc:
        if args[0] == CLI and exc.stdout:
            raise ValueError(
                json.loads(exc.stdout).get("error", "Rex command failed")
            ) from exc
        raise


def verify(path, digest):
    require(
        hashlib.sha256(path.read_bytes()).hexdigest() == digest,
        "SHA256 mismatch for " + path.name,
    )


def source(tmp):
    if __file__ != "<stdin>":
        return Path(__file__).resolve().parent
    repo = tmp / "source"
    run("git", "init", "-q", repo)
    run(
        "git",
        "fetch",
        "-q",
        "--depth=1",
        "https://github.com/EfeDurmaz16/fabric.git",
        SOURCE,
        cwd=repo,
        timeout=180,
    )
    run(
        "git",
        "-c",
        "core.hooksPath=/dev/null",
        "checkout",
        "-q",
        "--detach",
        SOURCE,
        cwd=repo,
    )
    return repo / "examples/rex-blocks"


def compatible(binary):
    return all(
        flag in run(binary, command, "--help")
        for command, flag in (
            ("run", "--expect-batch"),
            ("run", "--no-restart"),
            ("accept", "--no-merge"),
        )
    )


def install_fabric(dest, tmp, src):
    candidate = os.getenv("FABRIC_REX_BIN")
    if candidate:
        shutil.copyfile(candidate, dest)
    else:
        arch, artifact, digest = PAIRS[platform.machine()]
        archive = tmp / "fleet.zip"
        if shutil.which("gh"):
            print("Downloading the Fabric preview from GitHub.", flush=True)
            with archive.open("wb") as out:
                result = subprocess.run(
                    [
                        "gh",
                        "api",
                        "--hostname",
                        "github.com",
                        f"repos/EfeDurmaz16/fabric/actions/artifacts/{artifact}/zip",
                    ],
                    stdout=out,
                    timeout=180,
                    check=False,
                )
            if result.returncode == 0:
                verify(archive, digest)
                name = f"fabric-fleet-{arch}-apple-darwin"
                with (
                    zipfile.ZipFile(archive) as z,
                    z.open(name + ".tar.gz") as data,
                    tarfile.open(fileobj=data, mode="r:gz") as bundle,
                ):
                    require(
                        bundle.extractfile(name + "/REVISION").read().decode().strip()
                        == REVISION,
                        "Unexpected Fabric revision",
                    )
                    dest.write_bytes(bundle.extractfile(name + "/fabric").read())
        if not dest.exists():
            require(
                shutil.which("cargo"),
                "Sign in with gh auth login, or set FABRIC_REX_BIN to a compatible build.",
            )
            print(
                "No preview bundle available. Building Fabric with Cargo.", flush=True
            )
            target = tmp / "target"
            run(
                "cargo",
                "build",
                "--locked",
                "--bin",
                "fabric",
                "--target-dir",
                target,
                cwd=src.parents[1],
                timeout=1200,
            )
            shutil.copyfile(target / "debug/fabric", dest)
    dest.chmod(0o700)
    require(
        compatible(dest),
        "Fabric needs --expect-batch, --no-restart and --no-merge. Use a build from this checkout.",
    )


def install_rex(stage, tmp):
    helpers = [
        p / "Rex.app/Contents/Helpers" / HELPER
        for p in (HOME / "Applications", Path("/Applications"))
    ]
    helpers = [p for p in helpers if p.is_file()]
    require(helpers, "Install Rex.app in /Applications or ~/Applications first.")
    for helper in helpers:
        if json.loads(run(helper, "version", "--json"))["api_revision"] >= 64:
            (stage / "bin/rex").symlink_to(helper)
            return
    require(
        platform.machine() == "arm64", "Install Rex with Lua blocks (API 64 or later)."
    )
    print(
        "Preparing the signed Rex preview helper separately from Rex.app.", flush=True
    )
    image = tmp / "rex.dmg"
    run(
        "/usr/bin/curl",
        "-qfsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        DMG,
        "-o",
        image,
        timeout=180,
    )
    verify(image, DMG_SHA)
    mount = tmp / "mount"
    mount.mkdir()
    run("hdiutil", "attach", "-readonly", "-nobrowse", "-mountpoint", mount, image)
    try:
        app = mount / "Rex.app"
        run(
            "codesign",
            "--verify",
            "--strict",
            "--deep",
            '-R=anchor apple generic and certificate leaf[subject.OU] = "AG92C3PT77"',
            app,
        )
        run("ditto", app / "Contents/Helpers/Rex Server.rex", stage / "Rex Server.rex")
    finally:
        run("hdiutil", "detach", mount)
    (stage / "bin/rex").symlink_to(Path("..") / HELPER)


def prepare(stage, tmp):
    (stage / "bin").mkdir()
    with ThreadPoolExecutor(max_workers=1) as executor:
        helper = executor.submit(install_rex, stage, tmp)
        src = source(tmp)
        install_fabric(stage / "bin/fabric", tmp, src)
        helper.result()
    module = stage / "fabric_rex"
    module.mkdir()
    for name in ("bridge.py", "fabric-rex", "SKILL.md"):
        shutil.copyfile(src / name, stage / name)
    (stage / "fabric-rex").chmod(0o700)
    shutil.copyfile(src / "blocks.lua", module / "blocks.lua")
    (module / "path.lua").write_text(
        "return " + json.dumps(str(ROOT / "bridge.py"), ensure_ascii=False) + "\n"
    )
    (stage / "init.lua").write_text(
        'rex.plugin{ name="fabric_rex", module="fabric_rex.blocks" }\n'
    )
    run(stage / "bin/rex", "config", "check", stage / "init.lua")
    node = stage / "node"
    node.mkdir()
    with subprocess.Popen(
        [
            stage / "bin/fabric",
            "--json",
            "serve",
            "--listen",
            "127.0.0.1:0",
            "--wire",
            "tcp-tls",
        ],
        env={"HOME": str(HOME), "PATH": "/usr/bin:/bin", "FABRIC_HOME": str(node)},
        cwd=stage,
        stdout=subprocess.PIPE,
    ) as proc:
        try:
            require(
                select.select([proc.stdout], [], [], 10)[0], "Node startup timed out"
            )
            identity = json.loads(proc.stdout.readline())["node"]["node"]
        finally:
            proc.terminate()
    (node / "authority.toml").write_text(f'[runner_slots]\n"{identity}" = 2\n')
    demo = stage / "sample"
    demo.mkdir()
    run("git", "init", "-q", cwd=demo)
    (demo / "README.md").write_text("# Example\n")
    (demo / "hello.py").write_text('print("Hello")\n')
    run("git", "add", "README.md", "hello.py", cwd=demo)
    run(
        "git",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "commit.gpgsign=false",
        "-c",
        "user.name=Fabric",
        "-c",
        "user.email=demo@example.invalid",
        "commit",
        "-qm",
        "Example",
        cwd=demo,
    )
    (stage / "installed").write_text(SOURCE)


def link(path, target):
    if path.is_symlink() and path.readlink() == target:
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    path.symlink_to(target)


def connect():
    rex = ROOT / "bin/rex"
    endpoint = "unix://" + str(ROOT / "rex.sock")
    for item in json.loads(run(rex, "hosts", "list", "--json"))["hosts"]:
        host = item["host"]
        if host["label"].lower() == "fabric":
            require(
                host["endpoints"] == [endpoint],
                "A different Rex host already uses Fabric. Kept it unchanged.",
            )
            return
    run(rex, "hosts", "add", "Fabric", endpoint)


def sample_plan(demo):
    current = json.loads(run(CLI, "jobs", cwd=demo))
    require(current["ok"], "Unable to read the sample batch")
    if current.get("batch"):
        return current, False
    plan = json.loads(
        run(
            CLI,
            "plan",
            "--goal",
            "Add a short description to README.md",
            "--goal",
            "Make hello.py greet the user by name",
            cwd=demo,
        )
    )
    require(plan["ok"] and not plan["submitted"], "Unexpected sample plan")
    return plan, True


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--connect", action="store_true", help="Add Fabric to your synced Rex host list"
    )
    args = parser.parse_args()
    os.umask(0o077)
    # Never inherit Git's target repository from the calling environment.
    for key in list(os.environ):
        if key.startswith("GIT_"):
            del os.environ[key]
    os.environ["GIT_TERMINAL_PROMPT"] = "0"
    require(not os.getenv("FABRIC_IN_JOB"), "Run outside a Fabric job.")
    require(
        platform.system() == "Darwin" and platform.machine() in PAIRS,
        "Rex for Mac required.",
    )
    for path in (CLI, SKILL / "SKILL.md"):
        require(
            not os.path.lexists(path)
            or (path.is_symlink() and path.readlink() == ROOT / path.name),
            f"Already exists: {path}. Nothing overwritten.",
        )
    if os.path.lexists(ROOT):
        require(
            not ROOT.is_symlink()
            and (ROOT / "installed").is_file()
            and (ROOT / "installed").read_text() == SOURCE,
            f"Existing setup in {ROOT}. Nothing overwritten.",
        )
    else:
        ROOT.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(dir=ROOT.parent) as scratch:
            tmp = Path(scratch)
            stage = tmp / "install"
            stage.mkdir()
            prepare(stage, tmp)
            stage.rename(ROOT)
    link(CLI, ROOT / "fabric-rex")
    link(SKILL / "SKILL.md", ROOT / "SKILL.md")
    demo = ROOT / "sample"
    opened = json.loads(run(CLI, "open", cwd=demo))
    plan, created = sample_plan(demo)
    if args.connect:
        connect()
    if created:
        print("Fabric ready. Two goals previewed. No agents started.")
    else:
        print("Fabric ready. Reopened the existing batch.")
    for i, goal in enumerate(plan["goals"], start=1):
        print(f"  {i}. {goal}")
    if args.connect:
        print("In Rex, choose Connect Host > Fabric.")
    print("Rex session:", opened["session"])
    print("Batch:", plan["batch"])
    print("In your own Git project, run ~/.local/bin/fabric-rex open")


if __name__ == "__main__":
    try:
        main()
    except (
        OSError,
        ValueError,
        KeyError,
        subprocess.SubprocessError,
        zipfile.BadZipFile,
        tarfile.TarError,
    ) as exc:
        sys.exit(f"Installation failed: {exc}")
