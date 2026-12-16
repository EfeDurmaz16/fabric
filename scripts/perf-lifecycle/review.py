"""Time local fabric diff on pinned public source trees with identical fixture snapshots."""
import argparse
from contextlib import contextmanager
import hashlib
import json
import os
from pathlib import Path
import resource
import selectors
import signal
import subprocess as sp
import tempfile

from bench import HERE, digest, dist, mono, ms, require


def project(repo, rev, src, env):
    def git(root, *args, data=None):
        return sp.check_output(['git', *args], cwd=root, env=env, input=data)

    commit = git(repo, 'rev-parse', '--verify', '--end-of-options', rev+'^{commit}').decode().strip()
    objects = git(repo, 'rev-parse', '--path-format=absolute', '--git-path', 'objects')
    entries = git(repo, 'ls-tree', '-rz', commit).split(b'\0')
    regular = [row for row in entries if row.startswith((b'100644 ', b'100755 '))]
    require(regular and objects.startswith(b'/') and objects.count(b'\n') == 1, 'invalid source')
    src.mkdir()
    git(src, 'init', '-q')
    # Keep source object IDs and file modes. Write new objects only in the temporary repository.
    (src/'.git/objects/info/alternates').write_bytes(objects)
    (src/'.git/info/attributes').write_text('* -text -filter -ident -working-tree-encoding\n')
    git(src, 'update-index', '-z', '--index-info', data=b'\0'.join(regular)+b'\0')
    git(src, 'checkout-index', '--all')
    with (src/'input.txt').open('xb') as f:
        f.write(b'fixture\n')
    git(src, 'add', '-f', 'input.txt')
    git(src, '-c', 'user.name=Demo', '-c', 'user.email=demo@example.invalid', 'commit', '-qm', 'base')
    return dict(commit=commit, regular=len(regular), tree=git(src, 'write-tree').decode().strip())


@contextmanager
def daemon(binary, home, env):
    def cli(*args):
        timeout = 1200 if args[0] == 'ps' and '--watch' in args else 300
        return sp.check_output([binary, '--json', *args], cwd=home, env=env, timeout=timeout)
    with sp.Popen([binary, '--json', 'serve', '--listen', '127.0.0.1:0', '--wire', 'tcp-tls'],
                  cwd=home, env=env, stdout=sp.PIPE, start_new_session=True) as p:
        try:
            with selectors.DefaultSelector() as selector:
                selector.register(p.stdout, selectors.EVENT_READ)
                require(selector.select(15), 'daemon timeout')
            node = json.loads(p.stdout.readline())['node']
            require(node['listen'].startswith('127.0.0.1:'), 'expected loopback')
            yield cli, node['node']
        finally:
            if p.poll() is None:
                os.killpg(p.pid, signal.SIGTERM)
                try:
                    p.wait(timeout=10)
                except sp.TimeoutExpired:
                    os.killpg(p.pid, signal.SIGKILL)
                    raise
    require(p.returncode == 0, 'unclean shutdown')


def verify(output, adm, result, goals, node):
    diff = json.loads(output)
    require(diff['base'] == adm['base'] and diff['batch'] == adm['batch'], 'batch mismatch')
    rows = [adm['jobs'], diff['alternatives'], result['outcomes']]
    require(all(len(row) == len(goals) for row in rows), 'wrong count')
    for goal, job, alt, out in zip(goals, *rows):
        require(out['runner'] == node and job == alt['job'] == out['job']
                and alt['input']['attempt'] == out['attempt'], 'wrong attempt')
        change, = alt['changes']
        require(change['path'] == 'result.txt' and change['before'] is None, 'wrong file')
        payload = change['edit']['added']
        _, stamp = payload.rstrip().split(':')
        require(payload == f'{goal}:{int(stamp)}\n', 'wrong fixture diff')


def environment(home):
    return dict(HOME=str(home), FABRIC_HOME=str(home/'state'), PATH=str(home/'bin')+':/usr/bin:/bin',
                GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL='/dev/null', GIT_NO_LAZY_FETCH='1')


def prepare(a, home):
    require(os.access(HERE/'codex', os.X_OK), 'compile fixture.c first')
    (home/'bin').mkdir()
    (home/'bin/codex').symlink_to(HERE/'codex')
    env = environment(home)
    src = home/'src'
    source = project(a.repo, a.rev, src, env)
    goals = [f'fixture-{i}' for i in range(a.jobs)]
    with daemon(a.before, home, env) as (cli, node):
        args = ['run', '--repo', src, '--operation-key', f'batch-{a.jobs}']
        for goal in goals:
            args.extend(['--goal', goal])
        plan = json.loads(cli(*args, '--plan'))
        staged = [src/name for name in plan['files'] if name != 'input.txt']
        require(staged and 'input.txt' in plan['files'], 'missing fixture input or source')
        source.update(files=len(staged), bytes=sum(path.stat().st_size for path in staged))
        print(source, flush=True)
        adm = json.loads(cli(*args))
        result = json.loads(cli('ps', adm['batch'], '--watch'))
        require(result['jobs'] == adm['jobs'] and result['succeeded'] == a.jobs, 'fixture failed')
    return source, goals, adm, result, node


def child_cpu():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def run(a, home, prepared=None):
    env = environment(home)
    src = home/'src'
    binaries = {'before': a.before, 'after': a.after}
    hashes = {k: digest(binary) for k, binary in binaries.items()}
    fixture = digest(HERE/'codex')
    source, goals, adm, result, node = prepared or prepare(a, home)
    raw = None
    samples = []
    sessions = []
    for i in range(a.pairs):
        for key in list(binaries)[::(-1)**i]:
            start_cpu = child_cpu()
            with daemon(binaries[key], home, env) as (cli, runner):
                require(runner == node, 'runner changed')
                for j in range(a.repeats):
                    start = mono()
                    output = cli('diff', adm['batch'])
                    elapsed = ms(start)
                    print(key, i+1, j+1, elapsed, flush=True)
                    if raw is None:
                        raw = output
                        verify(raw, adm, result, goals, node)
                    require(raw == output, 'diff output differs')
                    samples.append(dict(binary=key, pair=i+1, repeat=j+1, ms=elapsed))
            # Reaping the daemon makes its CPU usage visible here, including startup and shutdown.
            sessions.append(dict(binary=key, pair=i+1, cpu_ms=round(1000*(child_cpu()-start_cpu), 3)))
    require(not sp.check_output(['git', 'status', '--porcelain', '--untracked-files=all', '--ignored'], cwd=src, env=env),
            'checkout changed')
    require(sp.check_output(['git', 'rev-parse', 'HEAD^{tree}'], cwd=src, env=env).decode().strip()
            == source['tree'], 'source tree changed')
    require(digest(HERE/'codex') == fixture, 'fixture changed')
    require(hashes == {k: digest(binary) for k, binary in binaries.items()}, 'binary changed')

    def timings(rows):
        return {k: dist([s['ms'] for s in rows if s['binary'] == k]) for k in binaries}

    return dict(source=source, jobs=len(goals), samples=samples, diff_sha256=hashlib.sha256(raw).hexdigest(),
                fixture_sha256=fixture, binaries=hashes, sessions=sessions, timings_ms=timings(samples),
                first_ms=timings([s for s in samples if s['repeat'] == 1]),
                warm_ms=timings([s for s in samples if s['repeat'] > 1]) if a.repeats > 1 else None)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for key in ['before', 'after', 'repo', 'output']:
        parser.add_argument(key, type=Path)
    parser.add_argument('--rev', default='HEAD')
    parser.add_argument('--pairs', type=int, default=2)
    parser.add_argument('--repeats', type=int, default=2)
    parser.add_argument('--jobs', type=int, default=1)
    a = parser.parse_args()
    require(not a.output.exists() and a.pairs > 0 and a.repeats > 0 and 1 <= a.jobs <= 100, 'check arguments')
    a.before, a.after = a.before.resolve(), a.after.resolve()
    with tempfile.TemporaryDirectory(dir='/tmp', prefix='fabric-review-') as temp:
        report = run(a, Path(temp))
    with a.output.open('x') as f:
        json.dump(report, f, indent=2)
        f.write('\n')
    print('First diff', report['first_ms'])
    print('Repeated diffs', report['warm_ms'])


if __name__ == '__main__':
    main()
