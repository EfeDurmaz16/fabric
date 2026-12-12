import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from fleet_capacity import recommend


def timing(job, created, wait):
    return {"timings": {"schema": 1, "job": job, "created_ms": created, "attempts": [
        {"generation": 1, "granted_ms": created + wait},
    ]}}


class CapacityTest(unittest.TestCase):
    def test_unsorted_simultaneous_and_boundary_arrivals(self):
        docs = [timing("a", 1100, 500), timing("b", 100, 201),
                timing("c", 100, 300), timing("d", 300, 200),
                timing("e", 1099, 400)]
        docs[1]["timings"]["attempts"].insert(0, {"generation": 2, "granted_ms": 4000})
        report = recommend(docs, 1200, 200, 2)
        self.assertEqual(report["late_jobs"], 4)
        self.assertEqual(report["arrival_windows"], 4)
        self.assertEqual(report["late_arrivals_peak"], 3)
        self.assertEqual(report["suggested_extra_warm_slots"], 2)
        self.assertTrue(report["capped"])

    def test_a_rare_spike_does_not_set_p95(self):
        docs = [timing(str(i), i, 0) for i in range(20)] + [timing("late", 40, 10)]
        report = recommend(docs, 5, 0, 5)
        self.assertEqual(report["late_arrivals_peak"], 1)
        self.assertEqual(report["suggested_extra_warm_slots"], 0)

    def test_no_head_start_needed_or_allowed(self):
        for startup, wait, cap in [(1, 1, 2), (1, 5, 1), (500, 5, 0)]:
            report = recommend([timing("a", 100, 10)], startup, wait, cap)
            self.assertEqual(report["suggested_extra_warm_slots"], 0)

    def test_invalid_inputs_fail_instead_of_suggesting_zero(self):
        doc = timing("a", 100, 50)
        for docs in [[], [doc, doc], [timing("b", 100, -1)], [timing("b", True, 1)]]:
            with self.assertRaises(ValueError):
                recommend(docs, 10, 2, 3)
        for attempts in [[], [{"generation": 2}], [{"generation": 1}] * 2]:
            doc["timings"]["attempts"] = attempts
            with self.assertRaises(ValueError):
                recommend([doc], 10, 2, 3)

    def test_cli_offline_no_identifiers(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "job.json"
            path.write_text(json.dumps(timing("private-job", 1, 120)))
            cmd = [sys.executable, Path(__file__).with_name("fleet_capacity.py"),
                   "--startup-ms", "100", "--wait-ms", "20", "--max-warm", "2", path]
            result = subprocess.run(cmd, check=True, capture_output=True, text=True)
            self.assertNotIn("private-job", result.stdout)
            self.assertEqual(json.loads(result.stdout)["suggested_extra_warm_slots"], 1)
            path.write_text('{"timings":null,"timings":null}')
            self.assertEqual(subprocess.run(cmd, capture_output=True).returncode, 2)


if __name__ == "__main__":
    unittest.main()
