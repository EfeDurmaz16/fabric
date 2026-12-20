"""Stage only the requested executables from one Fabric release."""
import hashlib
import platform
import shutil
import subprocess
import tarfile
from pathlib import Path

TAG = 'v0.5.0'
RELEASE = 'https://github.com/EfeDurmaz16/fabric/releases/download/' + TAG
TARGETS = {
    'Darwin arm64': 'aarch64-apple-darwin',
    'Darwin x86_64': 'x86_64-apple-darwin',
    'Linux x86_64': 'x86_64-unknown-linux-gnu',
}
HOST = platform.system() + ' ' + platform.machine()


def fetch(url, path):
    subprocess.run(['curl', '-q', '-fsSL', '--proto', '=https', '--max-time', '120',
                    '-o', path, url], check=True)


def stage(tmp, tool, system=HOST):
    if tool not in ('fabric', 'fabric-sync') or system not in TARGETS:
        raise ValueError(f'Unsupported release binary: {tool} on {system}')
    directory = Path(tmp) / TARGETS[system]
    directory.mkdir(exist_ok=True)
    binary = directory / tool
    if binary.is_file():
        return binary
    stem = tool + '-' + TARGETS[system]
    archive = directory / (stem + '.tar.gz')
    checksum = directory / (archive.name + '.sha256')
    print(f'Downloading {tool} {TAG} for {system}...', flush=True)
    fetch(f'{RELEASE}/{checksum.name}', checksum)
    fetch(f'{RELEASE}/{archive.name}', archive)
    fields = checksum.read_text().split()
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    if fields not in ([digest, archive.name], [digest, '*' + archive.name]):
        raise ValueError(f'Checksum mismatch for {archive.name}. Nothing executed.')
    with tarfile.open(archive, 'r:gz') as package:
        member = package.getmember(stem + '/' + tool)
        if not member.isfile() or not 0 < member.size <= 256 * 1024 * 1024:
            raise ValueError('Invalid release archive')
        with package.extractfile(member) as source, binary.open('xb') as dest:
            shutil.copyfileobj(source, dest)
    binary.chmod(0o700)
    return binary
