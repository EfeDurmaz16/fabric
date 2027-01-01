"""Time the README install and first verified placement on a clean runner."""
import os
import pathlib
import re
import shutil
import subprocess
import sys
import tempfile
import time

home = pathlib.Path.home()
if shutil.which('fabric') or (home/'.fabric').exists() or (home/'.local/bin/fabric').exists():
    sys.exit('Expected a fresh runner')
recipes = re.findall(r'```sh\n(.*?)\n```', pathlib.Path('README.md').read_text(), re.S)
method = sys.argv[1]
found = [r for r in recipes if {'brew': 'brew install ', 'direct': '/install.sh | sh'}[method] in r]
if len(found) != 1 or 'fabric demo' not in recipes:
    sys.exit('Unexpected README')
install = found[0]
with tempfile.TemporaryDirectory() as work:
    os.chdir(work)
    start = time.monotonic()
    def elapsed():
        return round(time.monotonic() - start, 4)
    subprocess.run(['bash', '-eo', 'pipefail', '-c', install], check=True)
    installed = elapsed()
    binary = 'fabric' if method == 'brew' else str(home/'.local/bin/fabric')
    with subprocess.Popen([binary, 'demo'], stdout=subprocess.PIPE, text=True) as child:
        ready = result = None
        for line in child.stdout:
            if line.startswith('Two local workers ready:'):
                ready = elapsed()
            if line.strip() == 'Job succeeded on build. Worker tests could not resolve BUILD_CACHE.':
                result = elapsed()
            print(line, end='')
        if child.wait() or not ready or not result:
            sys.exit('Placement verification failed')
    end = elapsed()
    version = subprocess.check_output([binary, '--version'], text=True).strip()
    if version != '0.6.0':
        sys.exit(f'Unexpected release {version}')
    print('TIMING', method, version, installed, ready, result, end)
