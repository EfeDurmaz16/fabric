"""Provision a private node_modules from a worker's immutable dependency cache."""

import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import shutil
import stat
import subprocess
from tempfile import TemporaryDirectory
import time


INSTALL = {
    "npm": ("ci", "--ignore-scripts", "--no-audit", "--no-fund", "--no-update-notifier"),
    "bun": ("install", "--frozen-lockfile", "--ignore-scripts", "--backend=copyfile"),
}
LOCKS = {"npm": "package-lock.json", "bun": "bun.lock"}
SECRET = re.compile(
    r"\.env.*|\.netrc|\.npmrc|\.pypirc|\.git(?:-credentials)?|\.aws|\.ssh|\.gnupg|"
    r"\.docker|\.credentials.*|credentials(?:\..*)?|id_(?:rsa|dsa|ecdsa|ed25519).*|"
    r".*\.(?:env|pem|key|p12|pfx|jks|tfstate)(?:\..*)?", re.I
)


def require(condition, message):
    if not condition:
        raise ValueError(message)


def require_mandatory(metadata):
    # A successful install may have skipped a failed optional download.
    require(isinstance(metadata, dict), "expected package metadata")
    peers = metadata.get("peerDependenciesMeta", {})
    require(isinstance(peers, dict) and not any(
        metadata.get(field) for field in
        ("optionalDependencies", "optional", "devOptional", "optionalPeers")
    ) and all(isinstance(peer, dict) and not peer.get("optional") for peer in peers.values()),
        "optional dependencies require normal setup")


def inputs(workspace):
    managers = [name for name, lock in LOCKS.items() if os.path.lexists(workspace / lock)]
    require(len(managers) == 1, "expected one bun.lock or package-lock.json")
    manager, = managers
    data = {}
    for name in ("package.json", LOCKS[manager]):
        path = workspace / name
        info = path.lstat()
        require(stat.S_ISREG(info.st_mode) and info.st_nlink == 1, "unsafe input file")
        data[name] = path.read_bytes()

    manifest = json.loads(data["package.json"])
    require(isinstance(manifest, dict) and "workspaces" not in manifest
            and "patchedDependencies" not in manifest, "expected a standalone project")
    require_mandatory(manifest)
    for field in ("dependencies", "devDependencies", "peerDependencies"):
        deps = manifest.get(field, {})
        require(isinstance(deps, dict) and all(isinstance(version, str) and not
                re.search(r"[:/\\]", version) for version in deps.values()),
                "expected registry version ranges")
    lock = data[LOCKS[manager]].decode()
    if manager == "bun":
        # Bun's text lock permits trailing commas. Preserve quoted strings.
        lock = re.sub(r'"(?:[^"\\]|\\.)*"|,(?=\s*[}\]])',
                      lambda m: "" if m[0] == "," else m[0], lock)
    doc = json.loads(lock)
    require(isinstance(doc, dict) and isinstance(doc.get("packages"), dict),
            "expected a package map")
    if manager == "bun":
        workspaces = doc.get("workspaces")
        require(doc.get("lockfileVersion") == 1 and isinstance(workspaces, dict)
                and list(workspaces) == [""], "expected a standalone Bun v1 lock")
        require_mandatory(workspaces[""])
    else:
        require(doc.get("lockfileVersion") == 3 and "" in doc["packages"],
                "expected an npm v3 lock")
    for name, item in doc["packages"].items():
        if manager == "npm":
            require_mandatory(item)
            if not name:
                continue
            require(isinstance(item, dict) and not item.get("link") and re.fullmatch(
                r"https://registry\.npmjs\.org/[@\w./%+-]+\.tgz", item.get("resolved", "")),
                "expected a public npm tarball")
            integrity = item.get("integrity", "")
        else:
            require(isinstance(item, list) and len(item) == 4 and item[1] == ""
                    and re.fullmatch(r"(?:@[\w.-]+/)?[\w.-]+@\d[\w.+-]*", item[0]),
                    "expected a public Bun registry package")
            require_mandatory(item[2])
            integrity = item[3]
        require(re.fullmatch(r"sha512-[A-Za-z0-9+/]{86}==", integrity), "expected SHA512 pins")
    return manager, data


def toolchain(manager, home):
    node = shutil.which("node")
    tool = shutil.which(manager)
    require(node and tool and os.path.isabs(node) and os.path.isabs(tool),
            "node and package manager required on a trusted absolute PATH")
    env = {"PATH": os.pathsep.join([os.path.dirname(node), os.path.dirname(tool), os.defpath]),
           "HOME": str(home), "TMPDIR": str(home)}
    if manager == "npm":
        for name in ("globalconfig", "userconfig"):
            config = home / name
            config.touch()
            env["NPM_CONFIG_" + name.upper()] = str(config)

    def measure(*args):
        return subprocess.check_output(args, env=env, cwd=home,
                                       stderr=subprocess.DEVNULL, timeout=30).decode().strip()

    facts = [platform.system(), platform.release(), platform.machine(), platform.libc_ver(),
             measure(node, "-p", "[process.arch,process.version,process.versions.modules].join('/')"),
             manager, measure(tool, "--version"), INSTALL[manager]]
    return tool, env, facts


def cache_key(scope, facts, data):
    require(scope.strip(), "project trust scope required")
    hashes = {name: hashlib.sha256(value).hexdigest() for name, value in data.items()}
    return hashlib.sha256(json.dumps([1, scope, facts, hashes], sort_keys=True).encode()).hexdigest()


def copy_tree(source, dest, freeze):
    """Hash the exact bytes copied. Never follow source links or share inodes."""
    digest = hashlib.sha256()
    files = set()
    links = []
    directories = []

    def visit(relative):
        path = source / relative
        target = dest / relative
        info = path.lstat()
        mode = info.st_mode
        if stat.S_ISDIR(mode):
            target.mkdir(mode=0o700)
            for child in sorted(path.iterdir()):
                require(not SECRET.fullmatch(child.name), "sensitive name in dependency tree")
                visit(relative / child.name)
            directories.append(target)
            kind, value = "directory", ""
        elif stat.S_ISREG(mode) and info.st_nlink == 1:
            executable = bool(mode & 0o111)
            with path.open("rb") as src, target.open("xb") as out:
                content = hashlib.sha256()
                for chunk in iter(lambda: src.read(256 * 1024), b""):
                    out.write(chunk)
                    content.update(chunk)
            target.chmod((0o400 if freeze else 0o600) | (0o100 if executable else 0))
            files.add(relative)
            kind, value = "executable" if executable else "file", content.hexdigest()
        elif stat.S_ISLNK(mode) and relative.parent.name == ".bin":
            kind, value = "bin", os.readlink(path)
            ref = Path(value)
            require(not ref.is_absolute() and ref.parts[:1] == ("..",)
                    and ".." not in ref.parts[1:], "unsafe bin link")
            links.append((target, value, relative.parent.parent.joinpath(*ref.parts[1:])))
        else:
            raise ValueError("unexpected link or special file in dependency tree")
        digest.update(json.dumps([str(relative), kind, value]).encode())

    require(stat.S_ISDIR(source.lstat().st_mode), "expected a dependency directory")
    visit(Path("."))
    for target, value, ref in links:
        require(ref in files, "bin link must target a packaged file")
        target.symlink_to(value)
    if freeze:
        for directory in directories:
            directory.chmod(0o500)
    return digest.hexdigest()


def provision(workspace, cache, scope, package_cache=None, offline=False):
    start = time.monotonic()
    require(not workspace.is_symlink() and not cache.is_symlink(), "unsafe root")
    workspace = workspace.resolve(strict=True)
    cache = cache.resolve()
    roots = [workspace, cache]
    if package_cache:
        require(not package_cache.is_symlink(), "unsafe download cache")
        package_cache = package_cache.resolve(strict=True)
        info = package_cache.stat()
        require(stat.S_ISDIR(info.st_mode) and info.st_uid == os.getuid()
                and not info.st_mode & 0o022, "expected a trusted download directory")
        roots.append(package_cache)
    for index, root in enumerate(roots):
        for other in roots[:index]:
            require(root != other and root not in other.parents and other not in root.parents,
                    "cache directories and workspace must be separate")
    destination = workspace / "node_modules"
    require(not os.path.lexists(destination), "node_modules must be absent")
    manager, data = inputs(workspace)
    require(not offline or manager == "npm", "offline mode requires npm")
    cache.mkdir(mode=0o700, exist_ok=True)
    info = cache.stat()
    require(info.st_uid == os.getuid() and stat.S_IMODE(info.st_mode) == 0o700,
            "expected an owner-only cache directory")
    with TemporaryDirectory(dir=cache) as tmp:
        scratch = Path(tmp)
        tool, env, facts = toolchain(manager, scratch)
        key = cache_key(scope, facts, data)
        entry = cache / key
        fd = os.open(cache / (key + ".lock"), os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
        with os.fdopen(fd, "r+") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            hit = os.path.lexists(entry)
            if not hit:
                project = scratch / "project"
                project.mkdir()
                for name, content in data.items():
                    (project / name).write_bytes(content)
                cmd = [tool, *INSTALL[manager]]
                if package_cache:
                    cmd += ["--cache" if manager == "npm" else "--cache-dir",
                            str(package_cache)]
                if offline:
                    cmd.append("--offline")
                subprocess.run(cmd, env=env, cwd=project, check=True, timeout=300,
                               stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL)
                staged = scratch / "entry"
                staged.mkdir()
                tree = staged / "tree"
                digest = copy_tree(project / "node_modules", tree, freeze=True)
                tree.rename(staged / digest)
                staged.rename(entry)
                entry.chmod(0o500)
        require(stat.S_ISDIR(entry.lstat().st_mode), "unsafe cache entry")
        contents = list(entry.iterdir())
        require(len(contents) == 1 and re.fullmatch("[a-f0-9]{64}", contents[0].name),
                "invalid cache entry")
        tree, = contents
        with TemporaryDirectory(dir=workspace) as local:
            output = Path(local) / "tree"
            digest = copy_tree(tree, output, freeze=False)
            require(tree.name == digest, "cached dependency digest mismatch")
            require(inputs(workspace) == (manager, data), "dependency inputs changed")
            require(not os.path.lexists(destination), "node_modules appeared")
            output.rename(destination)
    return {"schema": 1, "key": key, "tree_sha256": digest, "manager": manager,
            "hit": hit, "installs": int(not hit),
            "elapsed_ms": round((time.monotonic() - start) * 1000)}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("workspace", type=Path)
    parser.add_argument("--cache", type=Path, required=True)
    parser.add_argument("--scope", required=True, help="operator-assigned project and trust domain")
    parser.add_argument("--package-cache", type=Path, help="trusted package manager download cache")
    parser.add_argument("--offline", action="store_true", help="require npm's offline install")
    try:
        print(json.dumps(provision(**vars(parser.parse_args()))))
    except (OSError, ValueError, TypeError, subprocess.SubprocessError) as exc:
        # Do not print installer command lines, environment or lock contents.
        reason = str(exc) if type(exc) is ValueError else type(exc).__name__
        parser.error(f"cache preparation failed ({reason}), see docs/fleet-cache.md")


if __name__ == "__main__":
    main()
