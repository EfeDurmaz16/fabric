import json
import unittest
from unittest.mock import Mock, patch

import route


class Routing(unittest.TestCase):
    def setUp(self):
        self.peers = {'a': ['Darwin', 0.1, True], 'b': ['Linux', 0.6, True]}
        self.launch = Mock()
        check = patch('route.subprocess.check_output', self.read)
        execute = patch('route.subprocess.run')
        check.start()
        self.execute = execute.start()
        self.addCleanup(check.stop)
        self.addCleanup(execute.stop)

    def read(self, argv, **kw):
        if argv[1] == '--json':
            return json.dumps(dict(sync_state='connected', members=[
                dict(name=name, blocked=False, is_self=False) for name in self.peers]))
        return json.dumps(self.peers[argv[3]])

    def run_job(self):
        route.run('Linux', ['a', 'b'], {}, self.launch)

    def test_filter_before_load(self):
        self.run_job()
        self.launch.assert_not_called()
        self.assertEqual(self.execute.call_args.args[0][-1], 'b')

    def test_rank(self):
        self.peers['a'][0] = 'Linux'
        self.run_job()
        self.assertEqual(self.execute.call_args.args[0][-1], 'a')

    def test_unreachable_is_not_a_purchase(self):
        del self.peers['b']
        with self.assertRaises(RuntimeError):
            self.run_job()
        self.launch.assert_not_called()

    def test_reprobe(self):
        self.peers['b'][0] = 'Darwin'
        self.peers['new'] = ['Darwin', 0.2, True]
        self.launch.return_value = ('new', {})
        with self.assertRaises(RuntimeError):
            self.run_job()
        self.launch.assert_called_once()
        self.execute.assert_not_called()

    def test_overflow_once(self):
        self.peers['b'][0] = 'Darwin'
        self.peers['new'] = ['Linux', 0.2, True]
        self.launch.return_value = ('new', {})
        self.run_job()
        self.launch.assert_called_once()
        self.assertEqual(self.execute.call_args.args[0][-1], 'new')
