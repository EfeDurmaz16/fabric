"""Opt-in, one or two job Fabric driver for trusted Herdr test networks."""
import contextlib
from concurrent.futures import ThreadPoolExecutor
import hashlib
import threading
import json
import os
from pathlib import Path
import re
import subprocess as sp
import sys
import tempfile
import time

from gate import gateway, MODEL
from route import choose

HERE = Path(__file__).resolve().parent
HC = os.environ.get('FABRIC_SYNC_HC', 'hc')


def invoke(*argv, data=b'', timeout=30, env=None):
    p = sp.run(argv, input=data, stdout=sp.PIPE, timeout=timeout, env=env)
    if p.returncode:
        raise RuntimeError(f'{argv[0]} exited {p.returncode}')
    return p.stdout


def wait_for_stream(env):
    """Membership can precede readiness. Never retry create or job execution."""
    for _ in range(40):
        probe = sp.run([HC, 'stream', '--on', 'box-b', '--', 'true'],
                       env=env, capture_output=True, timeout=10)
        if probe.returncode == 0:
            return
        if b'still connecting to box-b' not in probe.stderr:
            raise RuntimeError('New peer refused the readiness probe')
        time.sleep(.25)
    raise RuntimeError('Herdr stream did not become ready')


@contextlib.contextmanager
def overflow(env, model_port, daytona_key):
    if os.environ.get('FABRIC_ALLOW_DAYTONA') != 'one':
        raise RuntimeError('No eligible peer. Explicit cloud approval required.')
    relay = int(os.environ['HERDR_RELAY_PORT'])
    status = json.loads(invoke(HC, '--json', 'network', 'status'))
    owner = status['own_name']
    if not re.fullmatch('[A-Za-z0-9][A-Za-z0-9._-]*', owner) or any(
            m['name'] == 'box-b' for m in status['members']):
        raise RuntimeError('Expected a dedicated network with an unused box-b name')
    provider = {k: os.environ[k] for k in ('PATH', 'HOME',
                'HERDR_CAPSULE_ROOT', 'HERDR_CODEX_LINUX', 'HERDR_SYNC_LINUX', 'HERDR_HC_LINUX')}
    if not daytona_key:
        raise RuntimeError("Missing local Daytona credential")
    if 'HERDR_DAYTONA_SNAPSHOT' in env:
        provider['HERDR_DAYTONA_SNAPSHOT'] = env['HERDR_DAYTONA_SNAPSHOT']
    provider['DAYTONA_API_KEY'] = daytona_key
    provider['HERDR_MODEL_PORT'] = str(model_port)
    invite = json.loads(invoke(HC, '--json', 'invite', '--outbound', 'off',
                               '--inbound', owner, '--ttl', '10m'))['token']
    print('No Linux peer. Provisioning one private Capsule worker.', flush=True)
    proc = sp.Popen(['node', HERE/'daytona/provider.cjs'], stdin=sp.PIPE,
                    stdout=sp.PIPE, text=True, env=provider)
    try:
        print(json.dumps([relay, invite+'\n']), file=proc.stdin, flush=True)
        path = proc.stdout.readline().strip()
        if not re.fullmatch('/tmp/h[a-f0-9]+/fabric-sync', path):
            raise RuntimeError('Missing worker path')
        wait_for_stream(env)
        if choose('Linux', ['box-b'], env) != 'box-b':
            raise RuntimeError('Linux worker failed admission')
        yield 'box-b', path, str(Path(path).with_name('codex'))
    finally:
        proc.stdin.close()
        if proc.wait(timeout=100):
            raise RuntimeError('Provider failed. Check cleanup log.')


# Capture pins Git refs in the shared checkout. Serialize only the push,
# leaving restores and Codex execution independent.
_capture_lock = threading.Lock()


def review(peer, sync, codex, goal, port, key, env, digest, barrier):
    def stream(*args, **kw):
        return invoke(HC, 'stream', '--on', peer, '--', *args, **kw)

    root = stream('mktemp', '-d', '/tmp/fabric-herdr.XXXXXXXXXX').decode().strip()
    if not re.fullmatch(r'/tmp/fabric-herdr\.[A-Za-z0-9]{10}', root):
        raise RuntimeError('Invalid peer path')
    try:
        dest = root+'/work'
        with _capture_lock, tempfile.TemporaryDirectory() as state:
            sent = json.loads(invoke('fabric-sync', 'push', f'herdr://{peer}{root}/store',
                              '--tree', '.', '--name', 'review', '--json', timeout=90,
                              env=dict(env, FABRIC_SYNC_HOME=state, FABRIC_SYNC_REMOTE=sync)))['sync']
        restored = json.loads(stream('env', 'FABRIC_SYNC_HOME='+root+'/state', sync,
                              'pull', root+'/store', '--name', 'review', '--tree', dest,
                              '--json', timeout=90))['sync']
        if not sent['snapshot'] or restored['snapshot'] != sent['snapshot']:
            raise RuntimeError('Snapshot mismatch')
        print('Verified snapshot on', peer, sent['snapshot'][:12], flush=True)
        if barrier:
            barrier.wait(timeout=120)
        data = json.dumps([codex, port, MODEL, goal, key, digest]).encode()
        out = invoke(HC, 'stream', '--on', peer, '--cwd', dest, '--', 'python3',
                     '-I', '-c', (HERE/'peer.py').read_text(), data=data, timeout=120)
        print(f"[{peer}] {out.decode().strip()}", flush=True)
    finally:
        stream('rm', '-rf', '--', root)
        stream('test', '!', '-e', root)


def requirements(cfg, count):
    if set(cfg) != {'os', 'peers'} or not isinstance(cfg['peers'], list):
        raise ValueError('Expected os and peers')
    systems = cfg['os'] if isinstance(cfg['os'], list) else [cfg['os']]
    if len(systems) != count or count not in (1, 2) or not set(systems) <= {'Darwin', 'Linux'}:
        raise ValueError('Specify one OS per goal')
    if len(set(systems)) != count:
        raise ValueError('Paired review requires distinct operating systems')
    return systems


def dispatch(goals, workers, gates, env, digest):
    barrier = threading.Barrier(2) if len(goals) == 2 else None

    def execute(i):
        try:
            review(*workers[i], goals[i], *gates[i], env, digest, barrier)
        except BaseException:
            if barrier:
                barrier.abort()
            raise

    with ThreadPoolExecutor(max_workers=len(goals)) as pool:
        list(pool.map(execute, range(len(goals))))


def main(config, *goals):
    cfg = json.loads(Path(config).read_text())
    systems = requirements(cfg, len(goals))
    token = os.environ.pop('VERCEL_OIDC_TOKEN')
    daytona_key = os.environ.pop('DAYTONA_API_KEY', None)
    env = os.environ.copy()
    diff = invoke('git', 'diff', '--no-ext-diff', '--no-textconv', 'HEAD', '--')
    if not diff.strip() or len(diff) > 16000:
        raise RuntimeError('Review requires a tracked change of at most 16 KB')
    digest = hashlib.sha256(diff).hexdigest()
    peers = [choose(system, cfg['peers'], env) for system in systems]
    if 'Darwin' in systems and not peers[systems.index('Darwin')]:
        raise RuntimeError('No eligible Mac')
    intervals = [[] for _ in goals]
    with contextlib.ExitStack() as stack:
        gates = [stack.enter_context(gateway(token, log)) for log in intervals]
        workers = []
        for i, peer in enumerate(peers):
            if peer:
                workers.append((peer, env.get('FABRIC_SYNC_REMOTE', 'fabric-sync'),
                                env.get('HERDR_CODEX', 'codex')))
            else:
                workers.append(stack.enter_context(overflow(env, gates[i][0], daytona_key)))
        dispatch(goals, workers, gates, env, digest)
    if len(goals) == 2:
        for name, spans in zip(systems, intervals):
            print(name, 'gateway request intervals (monotonic seconds)', spans)
        overlaps = [min(b, d) - max(a, c) for a, b in intervals[0] for c, d in intervals[1]]
        print(f'Longest shared request interval: {max([0, *overlaps]):.3f}s')


if __name__ == '__main__':
    main(*sys.argv[1:])
