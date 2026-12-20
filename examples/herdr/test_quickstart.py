import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import pair
import binaries


class Demo(unittest.TestCase):
    def test_bad_archive_stops_before_transfer(self):
        def corrupt(url, path):
            path.write_bytes(b'wrong')
        with tempfile.TemporaryDirectory() as d, patch('binaries.fetch', side_effect=corrupt):
            with self.assertRaisesRegex(ValueError, 'Checksum'):
                binaries.stage(d, 'fabric-sync', 'Darwin arm64')
            self.assertFalse((Path(d)/'aarch64-apple-darwin/fabric-sync').exists())

    @patch('pair.sp.check_output', return_value=b'other')
    def test_wrong_host(self, probe):
        with self.assertRaises(SystemExit):
            pair.check_host('other', {})

    @patch('pair.check_host')
    @patch('pair.stage')
    @patch('pair.choose', return_value='desk')
    @patch('pair.missing', return_value=[])
    def test_check_only(self, missing, choose, stage, host):
        with patch.dict(os.environ, dict(DAYTONA_API_KEY='dummy', VERCEL_OIDC_TOKEN='dummy',
                                         FABRIC_ALLOW_DAYTONA='one')):
            pair.main('desk', False)
        stage.assert_not_called()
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
            with patch('pair.check_host'), patch('pair.stage', return_value=cli), \
                    patch.dict(os.environ, HERDR_CODEX='/bin/sh', DAYTONA_API_KEY='test', VERCEL_OIDC_TOKEN='test'):
                pair.main('desk', True)
