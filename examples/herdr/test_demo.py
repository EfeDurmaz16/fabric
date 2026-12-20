import base64
import json
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import demo


class HerdrDemo(unittest.TestCase):
    @patch('demo.platform.system', return_value='Darwin')
    @patch('demo.platform.machine', return_value='arm64')
    @patch('demo.shutil.which', return_value='/bin/tool')
    @patch('builtins.input', return_value='')
    @patch('demo.demo')
    def test_default_declines_before_setup(self, run, *_):
        demo.main()
        run.assert_not_called()

    @patch.dict(os.environ, {'VERCEL_OIDC_TOKEN': 'bad', 'DAYTONA_API_KEY': 'private'}, clear=True)
    def test_invalid_credentials_do_not_echo(self):
        with self.assertRaisesRegex(ValueError, '^Use a fresh Vercel project OIDC token'):
            demo.credentials()

    @patch.dict(os.environ, {}, clear=True)
    @patch('demo.shutil.which', return_value=None)
    @patch('demo.time.time', return_value=100)
    def test_hidden_credentials(self, *_):
        body = base64.urlsafe_b64encode(json.dumps({'exp': 1000}).encode()).decode()
        token = f'header.{body}.signature'
        with patch('demo.getpass.getpass', side_effect=[token, 'test']):
            self.assertEqual(demo.credentials(), dict(VERCEL_OIDC_TOKEN=token, DAYTONA_API_KEY='test'))

    @patch('demo.sp.check_output', return_value='codex-cli wrong')
    def test_reject_wrong_cli_before_paid_run(self, check):
        with self.assertRaisesRegex(RuntimeError, 'Unexpected local Codex'):
            demo.check_codex('/tmp/preview', {})
        check.assert_called_once_with(['/tmp/preview', '--version'], env={}, text=True, timeout=30)

    def test_profiles_use_disposable_homes(self):
        with tempfile.TemporaryDirectory() as tmp:
            a, b = (demo.profile(Path(tmp) / n, '/bin') for n in ('a', 'b'))
            for key in ('HOME', 'XDG_RUNTIME_DIR', 'XDG_STATE_HOME', 'XDG_CONFIG_HOME'):
                self.assertNotEqual(a[key], b[key])
                self.assertTrue(Path(a[key]).is_dir())
            self.assertNotIn('DAYTONA_API_KEY', a)
            self.assertNotIn('VERCEL_OIDC_TOKEN', b)
