"""Route the disposable Fabric verification job across trusted Herdr peers."""
import concurrent.futures
import json
import math
import os
import re
import subprocess
import sys
from pathlib import Path

PROBE = """import json, os, platform, shutil
print(json.dumps([platform.system(), os.getloadavg()[0] / (os.cpu_count() or 1),
                  bool(shutil.which('git'))]))"""


def choose(required, trusted, env):
    if required not in ('Darwin', 'Linux') or not trusted or len(trusted) > 16:
        raise ValueError('Specify an OS and up to 16 trusted peer names')
    if any(not re.fullmatch(r'[A-Za-z0-9][A-Za-z0-9._-]*', n) for n in trusted):
        raise ValueError('Invalid peer')

    def read(*args):
        return json.loads(subprocess.check_output(
            [env.get('FABRIC_SYNC_HC', 'hc'), *args], env=env, timeout=15))

    status = read('--json', 'network', 'status')
    if status['sync_state'] != 'connected' or status.get('equivocated'):
        raise RuntimeError('Cannot establish network membership')
    peers = [m['name'] for m in status['members'] if m['name'] in trusted
             and not m['is_self'] and not m['blocked']]
    if sorted(peers) != sorted(set(trusted)):
        raise RuntimeError('Missing, blocked or ambiguous trusted peer')

    def probe(name):
        system, load, git = read('stream', '--on', name, '--', 'python3', '-c', PROBE)
        if not math.isfinite(load) or load < 0 or not git or not system:
            raise RuntimeError('Invalid peer capabilities')
        print(f'{name}: {system}, load per CPU {load:.2f}', file=sys.stderr)
        return system, load, name

    with concurrent.futures.ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(probe, peers))
    eligible = [(load, name) for system, load, name in results if system == required]
    return min(eligible)[1] if eligible else None


def run(required, trusted, env, provision=None):
    peer = choose(required, trusted, env)
    if peer is None:
        if required != 'Linux' or provision is None:
            raise RuntimeError('No eligible peer and no approved provider')
        name, env = provision()
        if name in trusted or choose(required, [name], env) != name:
            raise RuntimeError('New worker failed capability check')
        peer = name
    print(f'Selected {peer} for {required}', file=sys.stderr)
    subprocess.run([sys.executable, str(Path(__file__).with_name('verify.py')), peer],
                   env=env, check=True, timeout=150)


if __name__ == '__main__':
    run(sys.argv[1], sys.argv[2:], os.environ.copy())
