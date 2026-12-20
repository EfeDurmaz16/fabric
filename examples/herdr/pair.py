"""Check the Mac + Daytona setup. Only --run permits model and cloud calls."""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile

from route import choose
from binaries import stage

HERE = Path(__file__).resolve().parent
GOALS = ['Identify the regression in total in one short sentence.',
         'Give a single Python assert regression test for total that fails after this change. Only output the assert.']


def missing(env):
    problems = []
    for name in ('git', 'node', 'curl', env.get('FABRIC_SYNC_HC', 'hc'), env.get('HERDR_CODEX', 'codex')):
        if not shutil.which(name, path=env['PATH']):
            problems.append(f'Add {name} to PATH or configure its absolute path.')
    for key in ('VERCEL_OIDC_TOKEN', 'DAYTONA_API_KEY'):
        if not env.get(key):
            problems.append('Set ' + key + ' locally.')
    port = env.get('HERDR_RELAY_PORT', '')
    if not port.isdecimal() or not 1024 < int(port) < 65536:
        problems.append('Set HERDR_RELAY_PORT to the dedicated test relay port.')
    capsule = Path(env.get('HERDR_CAPSULE_ROOT', ''))
    if not capsule.is_absolute() or not all((capsule / f'packages/{p}/dist/index.js').is_file()
                                            for p in ['core', 'daytona']):
        problems.append('Set HERDR_CAPSULE_ROOT to a built Capsule checkout (core and daytona).')
    for key in ('HERDR_HC_LINUX', 'HERDR_CODEX_LINUX'):
        path = Path(env.get(key, ''))
        if not path.is_absolute() or not path.is_file():
            problems.append('Set ' + key + ' to an absolute Linux x86_64 binary path.')
    if env.get('HERDR_SYNC_LINUX'):
        path = Path(env['HERDR_SYNC_LINUX'])
        if not path.is_absolute() or not path.is_file():
            problems.append('Unset HERDR_SYNC_LINUX to use the published receiver.')
    return problems


def main(peer, run):
    env = {k: v for k, v in os.environ.items() if not k.startswith('GIT_')}
    for key in ('FABRIC_ALLOW_DAYTONA', 'HERDR_WARM_WORKER'):
        env.pop(key, None)
    problems = missing(env)
    if problems:
        sys.exit('Setup needed before the paired demo:\n  ' + '\n  '.join(problems))
    probe = env.copy()
    for key in ('DAYTONA_API_KEY', 'VERCEL_OIDC_TOKEN'):
        probe.pop(key)
    if not choose('Darwin', [peer], probe):
        sys.exit('Use a trusted Mac peer sharing this host and loopback interface.')
    check_host(peer, probe)
    if not run:
        print('Peer and local prerequisites found. Credentials, relay and Linux binaries are untested.')
        return
    with tempfile.TemporaryDirectory() as tmp:
        binaries = {tool: stage(tmp, tool) for tool in ('fabric', 'fabric-sync')}
        if not env.get('HERDR_SYNC_LINUX'):
            env['HERDR_SYNC_LINUX'] = str(stage(tmp, 'fabric-sync', 'Linux x86_64'))
        launch(peer, env, probe, binaries)


def check_host(peer, probe):
    # The Mac peer uses the same loopback gateway and temporary binaries.
    # Check shared filesystem access before authorizing paid provisioning.
    with tempfile.NamedTemporaryFile() as marker:
        marker.write(os.urandom(32))
        marker.flush()
        marker.seek(0)
        seen = sp.check_output([probe.get('FABRIC_SYNC_HC', 'hc'), 'stream', '--on', peer,
                                '--', 'cat', marker.name], env=probe, stdin=sp.DEVNULL, timeout=15)
        if seen != marker.read():
            sys.exit('The Mac peer must run on this host.')


def launch(peer, env, probe, binaries):
    def git(cwd, *args):
        return sp.check_output(['git', *args], cwd=cwd,
                               env=dict(probe, GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1'))

    env.update(FABRIC_HERDR_DRIVER=str(HERE/'driver.py'), FABRIC_SYNC_REMOTE=str(binaries['fabric-sync']),
               HERDR_CODEX=shutil.which(env.get('HERDR_CODEX', 'codex')),
               PATH=str(binaries['fabric-sync'].parent) + os.pathsep + env['PATH'],
               GIT_CONFIG_GLOBAL=os.devnull, GIT_CONFIG_NOSYSTEM='1')
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / 'cart'
        root.mkdir()
        config = Path(tmp) / 'pair.json'
        config.write_text(json.dumps(dict(os=['Darwin', 'Linux'], peers=[peer])))
        git(root, 'init', '-q')
        source = root/'basket.py'
        source.write_text('def total(prices):\n    return sum(prices)\n')
        git(root, 'add', 'basket.py')
        git(root, '-c', 'user.name=Demo', '-c', 'user.email=demo@example.invalid', '-c',
            'commit.gpgsign=false', 'commit', '-qm', 'base')
        source.write_text('def total(prices):\n    return sum(set(prices))\n')
        before = git(root, 'diff')
        sp.run([binaries['fabric'], 'run', '--herdr', config, '--goal', GOALS[0], '--goal', GOALS[1]],
               cwd=root, env=dict(env, FABRIC_ALLOW_DAYTONA='one'), check=True)
        if not before or git(root, 'diff') != before:
            raise RuntimeError('Unexpected change to the original diff')
        print('Original diff unchanged.')


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('peer', help='Trusted Mac peer on this host')
    parser.add_argument('--run', action='store_true', help='Pay for one Daytona sandbox and two Codex reviews')
    args = parser.parse_args()
    try:
        main(args.peer, args.run)
    except (ValueError, RuntimeError, OSError, sp.SubprocessError) as error:
        sys.exit(f'Paired demo stopped: {error}')
