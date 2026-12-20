"""Private, disposable Herdr build tools for Apple Silicon."""
import hashlib
import os
import platform
import subprocess
import tempfile
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

# Pinned from channel-rust-1.100.1.toml and ziglang.org/download/index.json.
RUST = 'https://static.rust-lang.org/dist/2026-11-27/'
ZIG = 'zig-aarch64-macos-0.16.0'
ARCHIVES = {
    'rustc-1.100.1-aarch64-apple-darwin': '48a4996564c1abca4cc127fb6c4a074fa3f30a5a4e28541352410507dd994201',
    'cargo-1.100.1-aarch64-apple-darwin': 'cac3f5071773bce283547d7077c6503762d416f30eaf6cfdb0fca7664bd1887f',
    'rust-std-1.100.1-aarch64-apple-darwin': '8095a1b29a4ea8cc9233515a47aacc7708c2ff79a5b9b914242ce4dff1627b84',
    'rust-std-1.100.1-x86_64-unknown-linux-musl': '077a34ee391534782ff4b33e7d47f9517f694b92ae7c60e2a8526cce043da8ad',
    ZIG: 'b23d70deaa879b5c2d486ed3316f7eaa53e84acf6fc9cc747de152450d401489',
}


def setup(directory: Path, env: dict) -> dict:
    if (platform.system(), platform.machine()) != ('Darwin', 'arm64'):
        raise RuntimeError('The Herdr demo build currently requires an Apple Silicon Mac.')
    root = Path(tempfile.mkdtemp(prefix='tools-', dir=directory)).resolve()
    prefix = root / 'rust'
    result = dict(env, PATH=os.pathsep.join([str(prefix / 'bin'), str(root / ZIG),
                                             env.get('PATH', os.defpath)]),
                  CARGO_HOME=str(root / 'cargo'), RUSTUP_HOME=str(root / 'rustup'),
                  ZIG_GLOBAL_CACHE_DIR=str(root / 'zig-cache'))
    build = dict(PATH='/usr/bin:/bin:/usr/sbin:/sbin', HOME=str(root), TMPDIR=str(root))

    def unpack(name):
        base = 'https://ziglang.org/download/0.16.0/' if name == ZIG else RUST
        archive = root / (name + '.tar.xz')
        subprocess.run(['curl', '-q', '-fsSL', '--proto', '=https', '--retry', '2',
                        '--max-time', '180', '-o', archive, base + archive.name],
                       env=build, check=True)
        digest = hashlib.sha256()
        with archive.open('rb') as source:
            for chunk in iter(lambda: source.read(1024 * 1024), b''):
                digest.update(chunk)
        if digest.hexdigest() != ARCHIVES[name]:
            raise ValueError(f'Checksum mismatch for {archive.name}')
        subprocess.run(['tar', '-xf', archive], cwd=root, env=build, check=True)
        archive.unlink()

    print('Preparing temporary Rust and Zig tools for Herdr...', flush=True)
    with ThreadPoolExecutor(max_workers=5) as pool:
        list(pool.map(unpack, ARCHIVES))
    for name in ARCHIVES:
        if name != ZIG:
            subprocess.run(['sh', 'install.sh', f'--prefix={prefix}', '--disable-ldconfig'],
                           cwd=root / name, env=build, stdout=subprocess.DEVNULL, check=True)
    return result
