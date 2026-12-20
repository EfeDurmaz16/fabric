import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import pair
import quickstart


class Demo(unittest.TestCase):
    def test_bad_archive_stops_before_transfer(self):
        with tempfile.TemporaryDirectory() as d, patch('quickstart.sp.run') as run:
            (Path(d)/'receiver.tar.gz').write_bytes(b'wrong')
            with self.assertRaisesRegex(ValueError, 'checksum'):
                quickstart.receiver('Darwin arm64', Path(d))
            run.assert_called_once()

    @patch('pair.build')
    @patch('pair.choose', return_value='desk')
    @patch('pair.missing', return_value=[])
    def test_check_only(self, missing, choose, build):
        with patch.dict(os.environ, dict(DAYTONA_API_KEY='dummy', VERCEL_OIDC_TOKEN='dummy',
                                         FABRIC_ALLOW_DAYTONA='one')):
            pair.main('desk', False)
        build.assert_not_called()
        for name in ('DAYTONA_API_KEY', 'VERCEL_OIDC_TOKEN', 'FABRIC_ALLOW_DAYTONA'):
            self.assertNotIn(name, choose.call_args.args[2])

    @patch('pair.choose', return_value='desk')
    @patch('pair.missing', return_value=[])
    def test_paired_command(self, missing, choose):
        with tempfile.TemporaryDirectory() as d:
            cli = Path(d)/'fabric'
            cli.write_text("""#!/bin/sh
set -eu
test "$1" = run
test "$2" = --herdr
test "$4" = --goal
test "$6" = --goal
test "$FABRIC_ALLOW_DAYTONA" = one
test -f "$3"
git diff | grep 'sum(set(prices))'
""")
            cli.chmod(0o700)
            with patch('pair.build', return_value={'fabric': cli, 'fabric-sync': cli}), \
                    patch.dict(os.environ, HERDR_CODEX='/bin/sh', DAYTONA_API_KEY='test', VERCEL_OIDC_TOKEN='test'):
                pair.main('desk', True)
