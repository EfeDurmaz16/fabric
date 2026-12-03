import json
from pathlib import Path
import subprocess
import sys
import unittest


HERE = Path(__file__).resolve().parent
FIXTURE = HERE.parents[1] / "protocol/fixtures/reply/managed_placement_plan.json"


class ShadowPlacementTest(unittest.TestCase):
    def setUp(self):
        self.plan = json.loads(FIXTURE.read_text())
        self.plan.pop("kind")

    def run_cli(self, assigned, job=None):
        return subprocess.run(
            [sys.executable, str(HERE / "compare.py"), job or self.plan["job"], assigned],
            input=json.dumps({"placement_plan": self.plan}),
            text=True, capture_output=True,
        )

    def report(self, assigned):
        result = self.run_cli(assigned)
        self.assertEqual(result.returncode, 0, result.stderr)
        return json.loads(result.stdout)

    def test_match_and_difference(self):
        selected, _, excluded = self.plan["candidates"]
        self.assertEqual(self.report(selected["node"])["comparison"], "match")
        report = self.report(excluded["node"])
        self.assertEqual(report["comparison"], "different")
        self.assertEqual(report["operator_assignment"]["verdict"], excluded["verdict"])
        self.assertEqual(report["operator_assignment"]["observation_age_ms"], 10)
        self.assertEqual(report["would_select"]["verdict"], selected["verdict"])
        self.assertEqual(report["would_select"]["observation_age_ms"], 0)

    def test_missing_measurement_and_candidate(self):
        silent = self.plan["candidates"][1]
        row = self.report(silent["node"])["operator_assignment"]
        self.assertIsNone(row["observation_age_ms"])
        self.assertEqual(row["verdict"], silent["verdict"])
        row = self.report("outside-preview")["operator_assignment"]
        self.assertIsNone(row["verdict"])
        self.assertIsNone(row["observation_age_ms"])

    def test_no_recommendation(self):
        self.plan["recommended"] = None
        report = self.report("operator-node")
        self.assertEqual(report["comparison"], "no_recommendation")
        self.assertIsNone(report["would_select"])

    def test_mismatched_job(self):
        result = self.run_cli("operator-node", "another-job")
        self.assertNotEqual(result.returncode, 0)
        self.assertFalse(result.stdout)


if __name__ == "__main__":
    unittest.main()
