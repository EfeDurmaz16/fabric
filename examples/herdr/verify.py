"""Exercise Fabric over an already paired Herdr Network. No user checkout is read."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import subprocess
import tempfile
import time

HC = os.environ.get("FABRIC_SYNC_HC", "hc")
REMOTE = os.environ.get("FABRIC_SYNC_REMOTE", "fabric-sync")


def run(*args, cwd=None, env=None):
    return subprocess.run(args, cwd=cwd, env=env, stdout=subprocess.PIPE,
                          check=True, timeout=60).stdout


def git(root, *args):
    return run("git", *args, cwd=root)


def fixture(root):
    git(root, "init", "-q", "-b", "main")
    (root / ".gitignore").write_text(".env\n")
    (root / "price.py").write_text("def total(prices):\n    return sum(set(prices))\n")
    test = ("from price import total\n"
            "import unittest\n\n"
            "class Basket(unittest.TestCase):\n"
            "    def test_duplicates(self):\n"
            "        self.assertEqual(total([3, 3]), 6)\n")
    (root / "test_price.py").write_text(test)
    git(root, "add", ".")
    git(root, "-c", "user.name=Demo", "-c", "user.email=demo@example.invalid",
        "commit", "-qm", "Create a basket with a duplicate item bug")
    (root / "test_price.py").write_text(test +
        "    def test_receipt(self):\n"
        "        from pathlib import Path\n"
        "        items = Path('receipt.txt').read_text().split()\n"
        "        self.assertEqual(total(list(map(int, items))), 17)\n")
    git(root, "add", "test_price.py")
    (root / "price.py").write_text("def total(prices):\n    return sum(prices)\n")
    (root / "receipt.txt").write_text("5 5 7\n")
    (root / ".env").write_text("DEMO_ONLY=stay_here\n")


def view(root):
    return [
        git(root, "rev-parse", "HEAD"),
        git(root, "diff", "--cached", "--binary"),
        git(root, "diff", "--binary"),
        (root / "receipt.txt").read_bytes(),
    ]


def verify(machine, receiver_file=None):
    def stream(*args):
        return run(HC, "stream", "--on", machine, "--", *args)

    print(f"Source {platform.system()} {platform.machine()}", flush=True)
    print("Peer", stream("uname", "-sm").decode().strip(), flush=True)
    remote = stream("mktemp", "-d", "/tmp/fabric-herdr.XXXXXXXXXX").decode().strip()
    if not re.fullmatch(r"/tmp/fabric-herdr\.[A-Za-z0-9]{10}", remote):
        raise ValueError("Unexpected temporary directory")
    try:
        receiver = REMOTE
        if receiver_file:
            binary = receiver_file.read_bytes()
            receiver = remote + '/fabric-sync'
            install = """
import hashlib, os, sys
data = sys.stdin.buffer.read()
if hashlib.sha256(data).hexdigest() != sys.argv[2]:
    sys.exit('Receiver transfer corrupted')
with open(sys.argv[1], 'xb') as f:
    f.write(data)
os.chmod(sys.argv[1], 0o700)
"""
            subprocess.run([HC, 'stream', '--on', machine, '--', 'python3', '-I', '-c',
                            install, receiver, hashlib.sha256(binary).hexdigest()],
                           input=binary, check=True, timeout=90)
            stream(receiver, '--version')
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "basket"
            root.mkdir()
            fixture(root)
            before = view(root)
            print(git(root, "status", "--short").decode(), end="", flush=True)
            start = time.monotonic()
            pushed = json.loads(run("fabric-sync", "push", f"herdr://{machine}{remote}/store",
                                    "--tree", root, "--name", "basket", "--json",
                                    env=dict(os.environ, FABRIC_SYNC_REMOTE=receiver, FABRIC_SYNC_HOME=tmp + "/state")))["sync"]
            elapsed = time.monotonic() - start
            if ".env" not in pushed["left_behind"]:
                raise RuntimeError("Expected .env to be excluded")
            dest = remote + "/basket"
            pulled = json.loads(stream("env", "FABRIC_SYNC_HOME=" + remote + "/state", receiver,
                                       "pull", remote + "/store", "--name", "basket",
                                       "--tree", dest, "--json"))["sync"]
            if not pushed["snapshot"] or pulled["snapshot"] != pushed["snapshot"]:
                raise RuntimeError("Snapshot mismatch")
            print(f"Push {elapsed:.3f}s. Restored snapshot {pulled['snapshot']}", flush=True)
            after = [stream("git", "-C", dest, *args) for args in
                     [("rev-parse", "HEAD"), ("diff", "--cached", "--binary"), ("diff", "--binary")]]
            after.append(stream("cat", dest + "/receipt.txt"))
            if before != after or before != view(root) or not (root / ".env").is_file():
                raise RuntimeError("Git or file contents differ")
            stream("test", "!", "-e", dest + "/.env")
            print("HEAD, staged diff, unstaged diff and untracked receipt match. .env excluded.")
            print("Patch SHA256", hashlib.sha256(before[1] + before[2]).hexdigest())
            # Use the exact same tests and untracked input against both implementations.
            check = """
import pathlib, subprocess, sys, tempfile
with tempfile.TemporaryDirectory() as tmp:
    d = pathlib.Path(tmp)
    d.joinpath('price.py').write_bytes(subprocess.check_output(['git','show','HEAD:price.py']))
    for f in ['test_price.py', 'receipt.txt']:
        d.joinpath(f).write_bytes(pathlib.Path(f).read_bytes())
    cmd = [sys.executable, '-B', '-m', 'unittest', '-v', 'test_price']
    old = subprocess.run(cmd, cwd=d, capture_output=True, text=True)
    if old.returncode != 1 or 'FAILED (failures=2)' not in old.stderr:
        raise RuntimeError('Expected two assertion failures on HEAD: ' + old.stderr)
    print('HEAD implementation with identical tests: 2 expected failures', flush=True)
    subprocess.run(cmd, check=True, stderr=subprocess.STDOUT)
"""
            print(run(HC, "stream", "--on", machine, "--cwd", dest, "--",
                      "python3", "-B", "-c", check).decode().strip())
    finally:
        stream("rm", "-rf", "--", remote)
        stream("test", "!", "-e", remote)
        print("Removed peer scratch directory.")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("machine", type=str)
    parser.add_argument('--receiver', type=Path, help='Stage a trusted receiver executable temporarily')
    args = parser.parse_args()
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", args.machine):
        parser.error("Specify one Herdr Network peer")
    # Never inherit an editor or hook's checkout, index or alternate object store.
    for key in list(os.environ):
        if key.startswith("GIT_"):
            del os.environ[key]
    os.environ.update(GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM="1")
    verify(args.machine, args.receiver)
