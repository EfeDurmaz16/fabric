"""Run the disposable Fabric demo on one of the Herdr peers you trust."""
import argparse
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile

from binaries import HOST, TARGETS, stage
from route import choose

ROOT = Path(__file__).resolve().parents[2]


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
        if HOST not in TARGETS or not shutil.which('curl'):
            raise ValueError(f'Need curl and a supported sender for {HOST}.')
        if env.get('FABRIC_SYNC_REMOTE'):
            stream(env['FABRIC_SYNC_REMOTE'], '--version')
        elif system not in TARGETS:
            raise ValueError(f'Need a supported receiver for {system}, or set FABRIC_SYNC_REMOTE.')
        if args.check:
            print('Prerequisites found. No build, download or upload attempted.')
            return
        sender = stage(tmp, 'fabric-sync')
        env['PATH'] = str(sender.parent) + os.pathsep + env['PATH']
        cmd = [sys.executable, "-B", ROOT/"examples/herdr/verify.py", peer]
        if not env.get('FABRIC_SYNC_REMOTE'):
            cmd.extend(['--receiver', stage(tmp, 'fabric-sync', system)])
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
