"""Standalone paired review with disposable Herdr identities and a loopback relay."""
import base64
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import getpass
import json
import os
from pathlib import Path
import platform
import re
import shutil
import subprocess as sp
import sys
import tempfile
import time

import capsule_setup
import codex_setup
import hc_setup
import pair
from binaries import stage


def profile(home, path):
    home.mkdir()
    env = dict(PATH=path, HOME=str(home), SHELL='/bin/sh', HC_SESSION='demo',
               HC_TEST_ISOLATED='1', PYTHONDONTWRITEBYTECODE='1')
    for kind in ('runtime', 'state', 'config'):
        (home / kind).mkdir()
        env['XDG_' + kind.upper() + ('_DIR' if kind == 'runtime' else '_HOME')] = str(home / kind)
    return env


@contextmanager
def network(root, hc, relay, path):
    owner, desk = (profile(root / n, path) for n in ('a', 'b'))

    def call(env, *args, data=b''):
        try:
            result = sp.run([hc, *args], cwd=env['HOME'], env=env, capture_output=True,
                            input=data, timeout=30)
        except sp.TimeoutExpired:
            raise RuntimeError('Herdr timed out during ' + ' '.join(args[:2])) from None
        if result.returncode:
            raise RuntimeError('Herdr failed during ' + ' '.join(args[:2]))
        return result.stdout

    proc = sp.Popen([relay, '--ignored', '--exact', 'isolated_bridge'], cwd=root,
                    env=dict(owner, LAB_HOME=str(root)), stdout=sp.DEVNULL)
    try:
        boot = root / 'boot.json'
        for _ in range(150):
            if boot.exists():
                break
            time.sleep(.1)
        url, pin, claim = json.loads(boot.read_text())
        boot.unlink()
        call(owner, '--json', 'network', 'new', '--relay', url, '--ca-sha256', pin,
             '--claim', claim, '--name', 'mac-a')
        call(owner, 'server', 'status')
        for _ in range(100):
            if json.loads(call(owner, '--json', 'network', 'status'))['sync_state'] == 'connected':
                break
            time.sleep(.1)
        else:
            raise RuntimeError('Herdr owner did not connect')
        invite = json.loads(call(owner, '--json', 'invite', '--outbound', 'off',
                                 '--inbound', 'mac-a', '--ttl', '10m'))['token']
        call(desk, 'join', '--name', 'desk', data=(invite + '\n').encode())
        call(desk, 'server', 'status')
        for _ in range(50):
            try:
                call(owner, 'stream', '--on', 'desk', '--', 'true')
                break
            except RuntimeError:
                time.sleep(.2)
        else:
            raise RuntimeError('Mac peer did not become ready')
        yield dict(owner, FABRIC_SYNC_HC=str(hc), HERDR_RELAY_PORT=url.rsplit(':', 1)[1])
    finally:
        for peer in (desk, owner):
            try:
                call(peer, 'server', 'stop')
            except (RuntimeError, OSError, sp.TimeoutExpired):
                print('Check Herdr shutdown for', peer['HOME'], file=sys.stderr)
        (root / 'stop').touch()
        try:
            proc.wait(timeout=8)
        except sp.TimeoutExpired:
            proc.kill()
            proc.wait()


def credentials():
    token = os.environ.get('VERCEL_OIDC_TOKEN', '').strip()
    if not token and shutil.which('vercel'):
        project = input('Vercel project for AI Gateway (Enter to paste an OIDC token): ').strip()
        if project:
            if not re.fullmatch('[a-zA-Z0-9][a-zA-Z0-9._-]*', project):
                raise ValueError('Invalid Vercel project name')
            result = sp.run(['vercel', 'project', 'token', project, '--format=json',
                             '--non-interactive'], capture_output=True, text=True, timeout=60)
            match = re.search(r'\b[\w-]{16,}\.[\w-]{16,}\.[\w-]{16,}\b', result.stdout)
            if result.returncode or not match:
                raise RuntimeError('Run vercel login and check access to the project.')
            token = match.group()
    if not token:
        token = getpass.getpass('Vercel project OIDC token (hidden): ').strip()
    try:
        expiry = json.loads(base64.urlsafe_b64decode(token.split('.')[1] + '==='))['exp']
        if float(expiry) < time.time() + 660:
            raise ValueError()
    except (IndexError, KeyError, TypeError, ValueError):
        raise ValueError('Use a fresh Vercel project OIDC token valid for at least 11 minutes.') from None
    key = os.environ.get('DAYTONA_API_KEY', '').strip() or getpass.getpass(
        'Daytona API key from app.daytona.io (hidden): ').strip()
    if not key:
        raise ValueError('Daytona API key required')
    return dict(VERCEL_OIDC_TOKEN=token, DAYTONA_API_KEY=key)


def check_codex(mac, env):
    # First execution of a freshly downloaded Mac binary can take seconds.
    # Fail before provisioning Linux if the host cannot run this build.
    started = time.monotonic()
    version = sp.check_output([mac, '--version'], env=env, text=True, timeout=30).strip()
    if version != 'codex-cli ' + codex_setup.VERSION:
        raise RuntimeError('Unexpected local Codex version')
    print(f'Mac {version} ready in {time.monotonic() - started:.2f}s', flush=True)


def demo(root):
    path = os.environ['PATH']
    env = dict(PATH=path, HOME=str(root), TMPDIR=str(root), GIT_TERMINAL_PROMPT='0')
    with ThreadPoolExecutor(3) as pool:
        core = pool.submit(hc_setup.prepare, root, env)
        adapter = pool.submit(capsule_setup.prepare, root, env)
        codex = pool.submit(codex_setup.prepare, root, env)
        sync = stage(root, 'fabric-sync')
        linux = stage(root, 'fabric-sync', 'Linux x86_64')
        mac, remote = codex.result()
        check_codex(mac, env)
        capsule = adapter.result()
        hc, worker, relay = core.result()
    auth = credentials()
    print('Connecting a temporary Herdr network on this Mac...', flush=True)
    with network(root, hc, relay, path) as peer:
        probe = dict(peer, HERDR_CAPSULE_ROOT=str(capsule), HERDR_HC_LINUX=str(worker),
                     HERDR_SYNC_LINUX=str(linux), HERDR_CODEX=str(mac), HERDR_CODEX_LINUX=str(remote))
        if not pair.choose('Darwin', ['desk'], probe):
            raise RuntimeError('Expected a Mac peer')
        pair.check_host('desk', probe)
        pair.launch('desk', dict(probe, **auth), probe,
                    {'fabric': Path(os.environ['FABRIC_DEMO_CLI']), 'fabric-sync': sync})


def main():
    if (platform.system(), platform.machine()) != ('Darwin', 'arm64'):
        sys.exit('Use an Apple Silicon Mac with Xcode Command Line Tools.')
    for tool in ('node', 'npm', 'clang', 'curl', 'git', 'tar'):
        if not shutil.which(tool):
            sys.exit(f'Missing {tool}. Install Xcode Command Line Tools and Node 22+ with npm.')
    print('Two Codex reviews of a sample diff on this Mac and one private Daytona EU sandbox.\n'
          'Temporary downloads and builds take several minutes. No personal Herdr network needed.\n'
          'Daytona and Vercel AI Gateway may charge you (up to four requests per agent).')
    if input('Prepare and run this paid demo? [y/N] ').strip().lower() not in ('y', 'yes'):
        return
    with tempfile.TemporaryDirectory(prefix='fh-', dir='/tmp') as tmp:
        demo(Path(tmp))


if __name__ == '__main__':
    try:
        main()
    except (EOFError, RuntimeError, ValueError, OSError, sp.SubprocessError) as error:
        sys.exit(f'Herdr demo stopped: {error}')
