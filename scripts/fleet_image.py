"""Check pinned Linux tools and emit a private Docker context for a Fabric worker."""

import argparse
from contextlib import nullcontext
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import tempfile


# Same base as the Daytona snapshot. No package-manager or registry access here.
DEFAULT_BASE = "node:24-bookworm@sha256:2d5b39aa633d9bf2eab1c6fcff0d76f19f9780a26a51b2619f7c7c65abbacb3d"
PLATFORMS = {"linux/amd64": (62, "x86_64"), "linux/arm64": (183, "aarch64")}
CODEX_FILES = ("bin/codex", "bin/codex-code-mode-host", "bin/codex-exec-server",
               "codex-path/rg", "codex-resources/bwrap")
BIN = "/usr/local/bin/"


def require(ok, message):
    if not ok:
        raise ValueError(message)


def unique(pairs):
    obj = dict(pairs)
    require(len(obj) == len(pairs), "duplicate JSON key")
    return obj


def sha(data):
    return hashlib.sha256(data).hexdigest()


def emit(context, name, data):
    if context:
        output = context / name
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_bytes(data)
        output.chmod(0o644)
        os.utime(output, (0, 0))


def read(path, limit):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as stream:
        info = os.fstat(fd)
        require(stat.S_ISREG(info.st_mode) and 0 < info.st_size <= limit, "invalid artifact")
        data = stream.read(info.st_size + 1)
        require(len(data) == info.st_size, "artifact changed size while reading")
        return data


def executable(path, platform, context, name):
    data = read(path, (160 if name == "bin/fabric-worker" else 512) * 1024**2)
    require(len(data) >= 64 and data[:7] == b"\x7fELF\x02\x01\x01"
            and int.from_bytes(data[16:18], "little") in (2, 3)
            and int.from_bytes(data[18:20], "little") == PLATFORMS[platform][0],
            f"{name} must be a {platform} ELF executable")
    emit(context, name, data)
    return sha(data)


def codex_files(path, context=None, platform=None):
    require(path.is_dir() and not path.is_symlink(), "expected unpacked Codex package")
    metadata = read(path / "codex-package.json", 4096)
    info = json.loads(metadata, object_pairs_hook=unique)
    expected = {"layoutVersion": 1, "entrypoint": "bin/codex", "execServer": "bin/codex-exec-server",
                "pathDir": "codex-path", "resourcesDir": "codex-resources"}
    require(isinstance(info, dict) and set(info) == set(expected) | {"version", "target", "variant"}
            and all(info[k] == value for k, value in expected.items())
            and re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+[-.a-z0-9]*", str(info["version"]))
            and re.fullmatch(r"[a-z0-9_-]{1,32}", str(info["variant"])), "invalid Codex metadata")
    candidates = [p for p, (_, arch) in PLATFORMS.items()
                  if info["target"] in (arch + "-unknown-linux-musl", arch + "-unknown-linux-gnu")]
    require(candidates and platform in (None, candidates[0]), "wrong Codex target")
    emit(context, "codex/codex-package.json", metadata)
    hashes = {"codex-package.json": sha(metadata)}
    for name in CODEX_FILES:
        source = path / name
        require(not source.parent.is_symlink(), "linked Codex helper directory")
        hashes[name] = executable(source, candidates[0], context, "codex/" + name)
    return hashes


def canonical_hash(value):
    return sha(json.dumps(value, sort_keys=True, separators=(",", ":")).encode())


def codex_bundle(path):
    return canonical_hash(codex_files(path))


def recipe(base, platform, tools, bundle):
    files = [("codex/" + name, "/opt/codex/" + name, digest) for name, digest in bundle.items()]
    files.extend(("bin/" + name, BIN + name, digest) for name, digest in tools.items() if name != "codex")
    copies = []
    checks = []
    for source, target, digest in sorted(files):
        mode = "0644" if source == "codex/codex-package.json" else "0755"
        copies.append(f"COPY --chmod={mode} {source} {target}")
        checks.append(f"'{digest}  {target}'")
    instructions = "\n".join(copies)
    return f"""FROM {base}
USER 0:0
RUN test "$(uname -m)" = "{PLATFORMS[platform][1]}" && mkdir -p /vercel/sandbox && chown 1000:1000 /vercel/sandbox
{instructions}
RUN printf '%s\\n' {" ".join(checks)} | /usr/bin/sha256sum -c -
RUN /usr/bin/ln -s /opt/codex/bin/codex {BIN}codex && /usr/bin/ln -s /opt/codex/codex-resources/bwrap {BIN}bwrap
USER 1000:1000
WORKDIR /vercel/sandbox
RUN test -w . && test -x {BIN}bwrap && command -v setpriv && node --version && git --version && fabric-worker --version && codex --version
""".encode()


def prepare(spec_path, output=None):
    spec = json.loads(read(spec_path, 65536), object_pairs_hook=unique)
    require(isinstance(spec, dict) and set(spec) <= {"base", "platform", "tools"}, "invalid spec")
    base = spec.get("base", DEFAULT_BASE)
    platform = spec.get("platform", "linux/amd64")
    require(isinstance(base, str) and re.fullmatch(
        r"[a-z0-9][a-z0-9./_-]*(?::[A-Za-z0-9_.-]+)?@sha256:[a-f0-9]{64}", base),
        "base must be digest-pinned")
    require(isinstance(platform, str) and platform in PLATFORMS, "unknown platform")
    entries = spec.get("tools")
    require(isinstance(entries, dict) and {"fabric-worker", "codex"} <= set(entries),
            "missing fabric-worker or codex")
    if output and (output.exists() or output.is_symlink()):
        raise ValueError("output must be a new directory")
    with tempfile.TemporaryDirectory(dir=output.parent) if output else nullcontext() as stage:
        context = Path(stage) if stage else None
        tools = {}
        for name, entry in sorted(entries.items()):
            require(re.fullmatch(r"[a-z][a-z0-9_+-]{0,63}", name) and name not in {"bwrap", "sh", "setpriv", "sha256sum"},
                    "invalid or reserved tool name")
            require(isinstance(entry, dict) and set(entry) == {"path", "sha256"}
                    and isinstance(entry["path"], str) and entry["path"], "invalid tool pin")
            path = spec_path.parent / entry["path"]
            if name == "codex":
                bundle = codex_files(path, context, platform)
                digest = canonical_hash(bundle)
            else:
                digest = executable(path, platform, context, "bin/" + name)
            require(digest == entry["sha256"], f"digest mismatch for {name}")
            tools[name] = digest
        dockerfile = recipe(base, platform, tools, bundle)
        emit(context, "Dockerfile", dockerfile)
        identity = {"schema": 1, "platform": platform, "dockerfile": sha(dockerfile), "tools": tools}
        fingerprint = canonical_hash(identity)
        if context:
            files = sorted(p.relative_to(context).as_posix() for p in context.rglob("*") if p.is_file())
            emit(context, ".dockerignore", ("**\n!" + "\n!".join(files) + "\n").encode())
            for directory in context.rglob("*"):
                if directory.is_dir():
                    directory.chmod(0o755)
                    os.utime(directory, (0, 0))
            context.rename(output)
    return {"fingerprint": "sha256:" + fingerprint, "platform": platform, "tools": sorted(tools),
            "preinstalledFabric": BIN + "fabric-worker", "sha256": tools["fabric-worker"],
            "codex": {"executable": BIN + "codex"}}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    inputs = parser.add_mutually_exclusive_group(required=True)
    inputs.add_argument("spec", type=Path, nargs="?", help="worker image JSON")
    inputs.add_argument("--codex-sha256", type=Path, metavar="DIRECTORY")
    parser.add_argument("--output", type=Path, help="new Docker context directory")
    args = parser.parse_args()
    try:
        if args.codex_sha256:
            require(not args.output, "--output requires a spec")
            print(codex_bundle(args.codex_sha256))
        else:
            print(json.dumps(prepare(args.spec, args.output), sort_keys=True))
    except (OSError, ValueError) as error:
        parser.error(error.strerror if isinstance(error, OSError) else str(error))


if __name__ == "__main__":
    main()
