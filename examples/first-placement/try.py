"""One local placement using the installed CLI. No model, login or project."""
from contextlib import ExitStack
import json
from pathlib import Path
import shutil
import subprocess as sp
import sys
import tempfile
import time

# A disposable ACP stand-in acknowledges the prompt. It never calls a model.
AGENT = """
import json, sys
if '--version' in sys.argv:
    print('placement-demo 1')
    sys.exit()
answers = {
    'initialize': {'protocolVersion': 1, 'agentCapabilities': {}},
    'session/new': {'sessionId': 'first'},
    'session/prompt': {'stopReason': 'end_turn'},
}
for line in sys.stdin:
    msg = json.loads(line)
    if 'id' in msg:
        print(json.dumps(dict(jsonrpc='2.0', id=msg['id'], result=answers[msg['method']])), flush=True)
"""


def wait_for(read, label):
    for _ in range(150):
        result = read()
        if result:
            return result
        time.sleep(.1)
    raise RuntimeError('Timed out waiting for ' + label)


def stop(proc):
    proc.terminate()
    try:
        proc.wait(timeout=5)
    except sp.TimeoutExpired:
        proc.kill()
        proc.wait()


def run(root, stack):
    fabric = shutil.which('fabric')
    if not fabric:
        sys.exit('Install Fabric and check that fabric --version works.')
    agent = root / 'placement-demo'
    agent.write_text('#!' + sys.executable + '\n' + AGENT)
    agent.chmod(0o700)
    envs = {}

    def cli(worker, *args):
        return sp.check_output([fabric, '--json', *args], env=envs[worker], timeout=15)

    def start(name, capability):
        home = root / name
        state = home / 'state'
        state.mkdir(parents=True)
        (home / '.demo').mkdir()
        (state / 'harness.toml').write_text('[acp.placement-demo]\nstate_dir = ".demo"\n')
        envs[name] = {'HOME': str(home), 'FABRIC_HOME': str(state),
                      'PATH': str(root) + ':/usr/bin:/bin', 'FABRIC_SECRET_' + capability: 'fixture'}
        info = home / 'node.json'
        with info.open('w') as output:
            proc = sp.Popen([fabric, '--json', 'serve', '--listen', '127.0.0.1:0', '--wire', 'tcp-tls'],
                            env=envs[name], stdout=output, stderr=sp.DEVNULL)
        stack.callback(stop, proc)

        def ready():
            if proc.poll() is not None:
                raise RuntimeError(name + ' worker exited during startup')
            try:
                return json.loads(info.read_text())['node']
            except json.JSONDecodeError:
                return None
        return wait_for(ready, name)

    tests = start('tests', 'TEST_SERVICE')
    build = start('build', 'BUILD_CACHE')
    cli('tests', 'node', 'add', build['node'], build['listen'])
    cli('build', 'node', 'add', tests['node'])
    print('Two local workers ready: tests and build.', flush=True)
    created = cli('tests', 'managed', 'create', '--empty', '--goal', 'Check the build',
                  '--harness', 'acp:placement-demo', '--secret', 'BUILD_CACHE', '--operation-key', 'first')
    job = json.loads(created)['operation']['job']['job']

    def inspect():
        record = json.loads(cli('tests', 'managed', 'inspect', job))['job']
        attempts = record['job']['attempts']
        status = attempts[-1]['status'] if attempts else 'pending'
        if status in ('failed', 'cancelled'):
            raise RuntimeError('Demo job ' + status)
        return record['placements'][-1] if status == 'succeeded' else None

    placement = wait_for(inspect, 'job')
    excluded = next(c for c in placement['candidates'] if c['node'] == tests['node'])
    reasons = excluded['verdict']['excluded']['reasons']
    if placement['chosen'] != build['node'] or not any(
            r.get('secret', {}).get('name') == 'BUILD_CACHE' for r in reasons):
        raise RuntimeError('Unexpected placement')
    print('Job succeeded on build. Worker tests could not resolve BUILD_CACHE.', flush=True)


with tempfile.TemporaryDirectory(prefix='fp-', dir='/tmp') as directory, ExitStack() as stack:
    run(Path(directory), stack)
