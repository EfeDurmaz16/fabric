import subprocess
import unittest
from unittest.mock import patch

from driver import wait_for_stream


class Readiness(unittest.TestCase):
    @patch("driver.time.sleep")
    @patch("driver.sp.run")
    def test_join_can_precede_stream(self, run, sleep):
        run.side_effect = [
            subprocess.CompletedProcess([], 1, stderr=b"hc: still connecting to box-b\n"),
            subprocess.CompletedProcess([], 0),
        ]
        wait_for_stream({})
        sleep.assert_called_once_with(.25)
        self.assertEqual(run.call_count, 2)
        for call in run.call_args_list:
            self.assertEqual(call.args[0][1:], ["stream", "--on", "box-b", "--", "true"])

    @patch("driver.sp.run")
    def test_denied_is_terminal(self, run):
        run.return_value = subprocess.CompletedProcess([], 1, stderr=b"access denied")
        with self.assertRaises(RuntimeError):
            wait_for_stream({})
        run.assert_called_once()

    @patch("driver.time.sleep")
    @patch("driver.sp.run")
    def test_bounded(self, run, sleep):
        run.return_value = subprocess.CompletedProcess([], 1, stderr=b"still connecting to box-b")
        with self.assertRaises(RuntimeError):
            wait_for_stream({})
        self.assertEqual(run.call_count, 40)


class Paired(unittest.TestCase):
    def test_one_requirement_per_goal(self):
        from driver import requirements
        for systems in (['Darwin'], ['Linux', 'Linux'], ['Darwin', 'Other']):
            with self.assertRaises(ValueError):
                requirements({'peers': ['desk'], 'os': systems}, 2)
        self.assertEqual(requirements({'peers': ['desk'], 'os': 'Darwin'}, 1), ['Darwin'])

    @patch('driver.review')
    def test_both_prepared_before_launch(self, review):
        from driver import dispatch
        seen = []
        def run(peer, goal, port, key, env, digest, barrier):
            seen.append((peer, goal, port))
            barrier.wait(timeout=2)
            self.assertEqual(len(seen), 2)
        review.side_effect = run
        dispatch(['a', 'b'], [('one',), ('two',)], [(1, 'x'), (2, 'y')], {}, 'same')
        self.assertCountEqual(seen, [('one', 'a', 1), ('two', 'b', 2)])


class Capture(unittest.TestCase):
    @patch('driver.invoke')
    def test_serial_capture_parallel_review(self, invoke):
        import driver
        import threading

        parallel = threading.Barrier(2)
        def run(*args, **kwargs):
            if 'mktemp' in args:
                return b'/tmp/fabric-herdr.abcdefghij'
            if 'push' in args:
                self.assertTrue(driver._capture_lock.locked())
            if 'push' in args or 'pull' in args:
                return b'{"sync":{"snapshot":"same"}}'
            if '--cwd' in args:
                parallel.wait(timeout=2)
            return b'ok'
        invoke.side_effect = run
        driver.dispatch(['a', 'b'], [('one', 'sync', 'cli'), ('two', 'sync', 'cli')],
                        [(1, 'x'), (2, 'y')], {}, 'same')

    def test_peer_hashes_raw_crlf(self):
        import driver
        import hashlib
        import io
        import json
        import runpy
        from pathlib import Path
        raw = b'+changed\r\n'
        data = ['codex', 1234, 'model', 'goal', 'key', hashlib.sha256(raw).hexdigest()]
        def fake(args, **kw):
            self.assertTrue(kw['input'].endswith(raw.decode()))
            Path(args[-2]).write_text('reviewed')
            return subprocess.CompletedProcess(args, 0)
        with patch('sys.stdin', io.StringIO(json.dumps(data))), \
                patch('subprocess.check_output', side_effect=['version', raw]), \
                patch('subprocess.run', side_effect=fake):
            runpy.run_path(str(driver.HERE/'peer.py'))
