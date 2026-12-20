"""Stage native Codex CLIs from the official @openai/codex npm archives."""
import base64
from concurrent.futures import ThreadPoolExecutor
import hashlib
from pathlib import Path
import platform
import shutil
import subprocess
import tarfile
import tempfile

VERSION = '0.172.0'
# dist.integrity (SHA512) for the platform packages named by @openai/codex.
PACKAGES = {
    'darwin-arm64': ('aarch64-apple-darwin',
                     'B239wE7pGeOmjylfqLymDIwuL4QgQR7pQZc5phHpZ3t8UVkno9AS3dNPEprm7AzZHw3kf2I6Uf+uOFfjGegELQ=='),
    'darwin-x64': ('x86_64-apple-darwin',
                   'hrL9NQwH9E0WqK8Yofqe6fipE1XDSXx/C2fwSOagXdTRcjYXOrfQ9fSCKaKZXr/xm43ATdsRSjGGAn8IJhGmhA=='),
    'linux-x64': ('x86_64-unknown-linux-musl',
                  'YJq6Wz3PFXV5LZ0OQc3/o+gpM3pLmQ/8n8uM2zF/m0O/8zED+uSPT8Ln1KGRrqR8Q6eon9YdWlhueAunVTZ+eg=='),
}


def _stage(directory, env, target):
    triple, expected = PACKAGES[target]
    url = f'https://registry.npmjs.org/@openai/codex/-/codex-{VERSION}-{target}.tgz'
    dest = directory / target / 'codex'
    dest.parent.mkdir(mode=0o700)
    with tempfile.NamedTemporaryFile(dir=directory) as archive:
        subprocess.run(['curl', '-q', '-fsSL', '--proto', '=https', '--max-time', '180',
                        '-o', archive.name, url], env=env, check=True)
        digest = hashlib.sha512()
        with open(archive.name, 'rb') as stream:
            for block in iter(lambda: stream.read(1024 * 1024), b''):
                digest.update(block)
        if digest.digest() != base64.b64decode(expected):
            raise ValueError(f'Codex checksum mismatch for {target}')
        with tarfile.open(archive.name, 'r:gz') as package:
            paths = {f'package/vendor/{triple}/{folder}/codex' for folder in ('codex', 'bin')}
            for member in package:
                if member.name in paths and member.isfile() and 0 < member.size <= 512 * 1024 * 1024:
                    with package.extractfile(member) as source, dest.open('xb') as out:
                        shutil.copyfileobj(source, out)
                    dest.chmod(0o700)
                    return dest
    raise ValueError(f'Codex binary missing for {target}')


def prepare(directory: Path, env: dict) -> tuple[Path, Path]:
    """Return the host and Linux worker binaries in a fresh private directory."""
    host = {'arm64': 'darwin-arm64', 'x86_64': 'darwin-x64'}.get(platform.machine())
    if platform.system() != 'Darwin' or not host:
        raise ValueError('This paired demo requires an Intel or Apple Silicon Mac.')
    root = Path(tempfile.mkdtemp(dir=directory.resolve(), prefix='codex-'))
    with ThreadPoolExecutor(max_workers=2) as pool:
        mac = pool.submit(_stage, root, env, host)
        linux = pool.submit(_stage, root, env, 'linux-x64')
        return mac.result(), linux.result()
