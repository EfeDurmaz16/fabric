"""Failure fixtures for the release CPU gate."""
from contextlib import ExitStack, redirect_stdout
import io
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import fluid_regression as gate


def fixture():
    return [
        dict(kernel=1, candidates=64, host="test", cpu="test", placement_rustc="test"),
        *(dict(method=m, jobs=n, checksum=c, samples=101, warmups=5,
               p50_ns=n, p95_ns=2 * n, p99_ns=10**12)
          for m in gate.LIMITS for n, c in gate.CHECKSUMS.items()),
    ]


class Regression(unittest.TestCase):
    def setUp(self):
        self.stack = ExitStack()
        self.addCleanup(self.stack.close)
        self.stack.enter_context(redirect_stdout(io.StringIO()))

    def test_full_matrix_and_noisy_tail(self):
        self.assertEqual(gate.check(fixture(), macos=False), set())
        for rows in [fixture()[:-1], fixture() + [fixture()[1]]]:
            with self.assertRaises(ValueError):
                gate.check(rows, macos=False)

    def test_bad_results_fail_immediately(self):
        for change in (dict(checksum="bad"), dict(samples=1), dict(warmups=0),
                       dict(p50_ns=0), dict(p95_ns=1), dict(p99_ns=float("nan"))):
            rows = fixture()
            rows[-1].update(change)
            with self.assertRaises(ValueError):
                gate.check(rows, macos=False)

    def test_allocation_budget(self):
        counters = dict(method="fabric-place-allocations", jobs=1000,
                        allocation_calls=71710, requested_bytes=41549760)
        self.assertFalse(gate.check(fixture() + [counters], macos=True))
        for change in (dict(allocation_calls=90000), dict(requested_bytes=64000000)):
            with self.assertRaises(ValueError):
                gate.check(fixture() + [dict(counters, **change)], macos=True)

    def test_only_repeated_median_failures_block(self):
        rows = fixture()
        rows[-1].update(p50_ns=1000000000, p95_ns=1000000000)
        bad = gate.check(rows, macos=False)
        self.assertEqual(len(bad), 2)
        directory = Path(self.stack.enter_context(tempfile.TemporaryDirectory()))
        with patch.object(gate, "measure", side_effect=[bad, set()]):
            gate.gate(directory)
        with patch.object(gate, "measure", side_effect=[bad, {"other metric"}]):
            gate.gate(directory)
        with patch.object(gate, "measure", side_effect=[bad, bad]):
            with self.assertRaisesRegex(SystemExit, "Confirmed regression"):
                gate.gate(directory)


if __name__ == "__main__":
    unittest.main()
