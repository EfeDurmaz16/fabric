"""Build the pinned Herdr adapter in a disposable directory, without user credentials."""
from pathlib import Path
import subprocess

REVISION = '8e823ef0c0563224eb2f03cc8b373582d8e3971f'
SOURCE = 'https://github.com/EfeDurmaz16/capsule.git'


def prepare(directory: Path, env: dict) -> Path:
    """Return a private Capsule root. Caller owns the enclosing directory."""
    root = directory.resolve() / 'capsule'
    root.mkdir(mode=0o700)
    home = root / '.demo-home'
    home.mkdir(mode=0o700)
    clean = dict(HOME=str(home), PATH=env['PATH'], GIT_CONFIG_NOSYSTEM='1',
                 GIT_TERMINAL_PROMPT='0', CI='true', npm_config_audit='false',
                 npm_config_fund='false', npm_config_ignore_scripts='true',
                 npm_config_loglevel='error', NO_COLOR='1')

    def run(*args):
        subprocess.run(args, env=clean, cwd=root, check=True, timeout=240,
                       stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)

    print('Preparing the pinned Capsule Daytona adapter...', flush=True)
    run('git', 'init', '-q')
    run('git', 'fetch', '--quiet', '--depth=1', '--no-tags', SOURCE, REVISION)
    run('git', 'checkout', '--quiet', '--detach', REVISION)
    pnpm = ['npm', 'exec', '--yes', '--package=pnpm@10.32.1', '--', 'pnpm']
    run(*pnpm, '--filter', '@capsule-sdk/core',
        '--filter', '@capsule-sdk/daytona', 'install', '--ignore-scripts',
        '--frozen-lockfile', '--reporter=silent')
    for package in ('core', 'daytona'):
        run(*pnpm, '--filter', '@capsule-sdk/' + package, 'exec', 'tsup',
            'src/index.ts', '--format', 'esm', '--silent')
    run('node', '--input-type=module', '-e', """
import { Capsule } from './packages/core/dist/index.js';
import { daytona } from './packages/daytona/dist/index.js';
import { createRequire } from 'node:module';
const {Daytona, Image} = createRequire(import.meta.url)('./packages/daytona/node_modules/@daytona/sdk');
if (![Capsule, daytona, Daytona, Image].every(x => typeof x === 'function')) process.exit(1);
""")
    return root
