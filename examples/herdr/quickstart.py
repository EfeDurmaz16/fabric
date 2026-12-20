"""Run the disposable Fabric demo on one of the Herdr peers you trust."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tarfile
import tempfile

from route import choose

ROOT = Path(__file__).resolve().parents[2]
RELEASE = "https://github.com/EfeDurmaz16/fabric/releases/download/v0.3.0"
ASSETS = {
    "Darwin arm64": ("aarch64-apple-darwin", "f72e18b11e461ba591a965dabc141e5366534416ddbc7e4758e3aaebf2115655"),
    "Darwin x86_64": ("x86_64-apple-darwin", "2d6e8fd71b6df5252b79539d89004cd1a11e8f5baf6be7bf4c6ac72403c80583"),
    "Linux x86_64": ("x86_64-unknown-linux-gnu", "e02f5662bab5ad13a79c5c6901ed8e81e4852d0da6dc76f88b0aba248e90ce91"),
}


def receiver(system, tmp):
    if system not in ASSETS:
        raise ValueError(f"No receiver for {system}. Set FABRIC_SYNC_REMOTE to a compatible peer binary.")
    target, expected = ASSETS[system]
    name = 'fabric-sync-' + target
    archive = tmp / 'receiver.tar.gz'
    sp.run(['curl', '-q', '-fsSL', '--proto', '=https', '--max-time', '60',
            '-o', archive, f'{RELEASE}/{name}.tar.gz'], check=True)
    if hashlib.sha256(archive.read_bytes()).hexdigest() != expected:
        raise ValueError('Receiver checksum mismatch. Nothing uploaded.')
    with tarfile.open(archive, 'r:gz') as package:
        member = package.getmember(name + '/fabric-sync')
        if not member.isfile():
            raise ValueError('Invalid receiver archive')
        return package.extractfile(member).read()


def build(env, *names):
    flags = [flag for name in names for flag in ('-p', name)]
    output = sp.check_output(['cargo', 'build', '--locked', *flags,
                              '--message-format=json-render-diagnostics'], cwd=ROOT, env=env)
    paths = [Path(p) for line in output.splitlines() if (p := json.loads(line).get('executable'))]
    binaries = {p.name: p for p in paths}
    if not set(names) <= binaries.keys():
        raise RuntimeError('Missing native CLI from Cargo output')
    return binaries


def main(args):
    env = os.environ.copy()
    for key in ('DAYTONA_API_KEY', 'VERCEL_OIDC_TOKEN', 'FABRIC_ALLOW_DAYTONA'):
        env.pop(key, None)
    hc = env.get('FABRIC_SYNC_HC', 'hc')
    if not shutil.which(hc):
        raise ValueError('Install Herdr Core with hc stream or set FABRIC_SYNC_HC to its path.')
    env['FABRIC_SYNC_HC'] = str(Path(shutil.which(hc)).resolve())
    if not shutil.which('git'):
        raise ValueError('Install Git on this machine.')
    peer = choose(args.os, args.peers, env)
    if not peer:
        raise ValueError(f'No trusted {args.os} peer. Pass --os Darwin or --os Linux.')
    def stream(*cmd, data=b''):
        return sp.check_output([hc, 'stream', '--on', peer, '--', *cmd], input=data, timeout=60).decode().strip()

    system = stream('uname', '-sm')
    stream('python3', '-c', 'import sys; sys.exit(sys.version_info < (3, 9))')
    print(f'Selected {peer} ({system}) for the sample tests.', flush=True)
    with tempfile.TemporaryDirectory() as d:
        tmp = Path(d)
        binary = None
        if env.get('FABRIC_SYNC_REMOTE'):
            stream(env['FABRIC_SYNC_REMOTE'], '--version')
        elif system not in ASSETS or not shutil.which('curl'):
            raise ValueError(f'Need curl and a supported receiver for {system}, or set FABRIC_SYNC_REMOTE.')
        if not shutil.which('cargo'):
            raise ValueError('Install Rust with Cargo on the sending machine.')
        if args.check:
            print('Prerequisites found. No build, download or upload attempted.')
            return
        if not env.get('FABRIC_SYNC_REMOTE'):
            binary = receiver(system, tmp)
        print('Building the local sender from this checkout...', flush=True)
        sender = build(env, 'fabric-sync')['fabric-sync']
        env['PATH'] = str(sender.parent) + os.pathsep + env['PATH']
        cmd = [sys.executable, "-B", ROOT/"examples/herdr/verify.py", peer]
        if binary:
            local = tmp / 'receiver'
            local.write_bytes(binary)
            cmd.extend(['--receiver', local])
        sp.run(cmd, env=env, check=True)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('peers', nargs='+', help='Trusted paired peer names')
    parser.add_argument('--os', choices=['Darwin', 'Linux'], default='Linux')
    parser.add_argument('--check', action='store_true', help='Check prerequisites without transferring files')
    try:
        main(parser.parse_args())
    except (OSError, ValueError, RuntimeError, sp.SubprocessError) as error:
        sys.exit(f'Herdr demo stopped: {error}')
