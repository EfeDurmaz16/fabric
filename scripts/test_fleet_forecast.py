import json
import os
from pathlib import Path
import time
import subprocess
import sys
import tempfile
import unittest

from fleet_forecast import forecast, observed, replay


CASE = dict(schema=1, private_remaining_ms=50000, trusted_slot_ms=50000,
            deadline_ms=55000, steady_wait_ms=5000, cloud_approved=True, comparable=True,
            local_ms=[14000, 15000, 14000], cloud_ms=[28000, 26000, 27000])


def timing(job, end):
    return {"timings": {"schema": 1, "job": job, "created_ms": 90, "attempts": [
        dict(attempt=job + "-1", generation=1, granted_ms=98, ended_ms=end),
    ]}}


class ForecastTest(unittest.TestCase):
    def setUp(self):
        self.sample = dict(CASE, observed_at_ms=10000, valid_for_ms=5000, model="demo",
                           estimated_cost_microusd=10, max_estimated_capsule_microusd=12)
        self.plan = dict(submitted=False, model="demo", batch="a" * 64,
                         goals=["private", "canary"], scope={"goals": [["a"], ["b"]]},
                         automatic=dict(model="demo", goal_indices=[1], max_starts=1,
                                        replay_safe=True))

    def test_publish_specific_eligible_goal_only(self):
        record = forecast(self.sample, self.plan, 2, 11000)
        self.assertEqual(record["goal_index"], 2)
        self.assertEqual(record["batch_id"], self.plan["batch"])
        self.assertNotIn("canary", json.dumps(record))
        self.assertNotIn("cloud_approved", record)
        for change in (dict(comparable=False), dict(local_ms=[1, 1]), dict(model="other"),
                       dict(estimated_cost_microusd=None), dict(cloud_approved=False),
                       dict(valid_for_ms=60001), dict(min_savings_ms=0)):
            with self.assertRaises(ValueError):
                forecast(dict(self.sample, **change), self.plan, 2, 11000)
        for goal, now in ((1, 10000), (0, 10000), (2, 9999), (2, 15000)):
            with self.assertRaises(ValueError):
                forecast(self.sample, self.plan, goal, now)

    def test_publish_replaces_only_private_file_and_rejects_stale(self):
        with tempfile.TemporaryDirectory() as folder:
            home = Path(folder)
            sample, plan = home / "sample", home / "plan"
            plan.write_text(json.dumps(self.plan))
            dest = home / "forecast.json"
            dest.symlink_to(plan)
            env = dict(os.environ, FABRIC_HOME=folder)
            cmd = [sys.executable, "-B", Path(__file__).with_name("fleet_forecast.py"),
                   sample, "--publish-for", plan, "--goal", "2"]
            for age, status in [(0, 0), (20000, 2)]:
                self.sample["observed_at_ms"] = time.time_ns() // 1_000_000 - age
                sample.write_text(json.dumps(self.sample))
                result = subprocess.run(cmd, env=env, capture_output=True, text=True)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertNotIn("canary", result.stdout + result.stderr)
                self.assertFalse(dest.is_symlink())
                self.assertEqual(dest.stat().st_mode & 0o777, 0o600)
                self.assertEqual(json.loads(plan.read_text()), self.plan)
                if age == 0:
                    approved = dest.read_bytes()
                self.assertEqual(dest.read_bytes(), approved)

    def test_only_change_the_next_slot(self):
        short = replay(dict(CASE, trusted_slot_ms=5000))
        self.assertEqual(short["choice"], "local")
        self.assertEqual(short["bounded_wait_route"], "local")
        self.assertEqual(short["estimated_ready_ms"],
                         dict(local=50000, burst=50000, bounded_wait=50000))
        long = replay(CASE)
        self.assertEqual(long["choice"], "burst")
        self.assertEqual(long["bounded_wait_route"], "burst")
        self.assertEqual(long["estimated_ready_ms"],
                         dict(local=65000, burst=50000, bounded_wait=50000))
        self.assertIsNone(long["estimated_cost_microusd"])

    def test_grace_can_burst_without_changing_when_the_pair_finishes(self):
        case = replay(dict(CASE, trusted_slot_ms=5001))
        self.assertEqual(case["choice"], "local")
        self.assertEqual(case["bounded_wait_route"], "burst")
        self.assertEqual(case["estimated_ready_ms"]["bounded_wait"], 50000)

    def test_compare_against_grace_and_keep_local_when_both_miss(self):
        case = dict(CASE, cloud_ms=[51000, 10000, 55000])
        self.assertEqual(replay(case)["estimated_ready_ms"]["bounded_wait"], 60000)
        self.assertEqual(replay(case)["choice"], "burst")
        self.assertEqual(replay(dict(case, deadline_ms=54999))["reason"], "deadline_unreachable")
        self.assertEqual(replay(dict(case, deadline_ms=65000))["choice"], "local")

    def test_missing_or_unmatched_history_defers_to_existing_policy(self):
        for change in (dict(private_remaining_ms=None), dict(trusted_slot_ms=None),
                       dict(deadline_ms=None), dict(comparable=False),
                       dict(cloud_ms=[90, 100]), dict(local_ms=[])):
            self.assertEqual(replay(dict(CASE, **change))["choice"], "bounded_wait")

    def test_budget_does_not_supply_consent_or_infer_cost(self):
        case = dict(CASE, max_estimated_capsule_microusd=5)
        self.assertEqual(replay(case)["reason"], "missing_estimate")
        self.assertEqual(replay(dict(case, estimated_cost_microusd=6))["reason"], "over_budget")
        case["estimated_cost_microusd"] = 5
        self.assertEqual(replay(case)["choice"], "burst")
        del case["cloud_approved"]
        report = replay(case)
        self.assertEqual(report["choice"], "local")
        self.assertIsNone(report["estimated_ready_ms"]["burst"])
        self.assertEqual(report["estimated_ready_ms"]["bounded_wait"], 65000)

    def test_reject_invalid_even_if_route_is_blocked(self):
        for change in (dict(schema=True), dict(steady_wait_ms=60001), dict(deadline_ms=-1),
                       dict(trusted_slot_ms=False), dict(comparable=1), dict(local_ms=[-1]),
                       dict(cloud_ms=[1.0]), dict(estimated_cost_microusd="0"),
                       dict(max_estimated_capsule_microusd=False), dict(extra=1)):
            with self.subTest(change=change), self.assertRaises(ValueError):
                replay(dict(CASE, cloud_approved=False, **change))

    def test_observed_is_separate_and_includes_retries(self):
        pair = [timing("x", 120), timing("y", 130)]
        pair[0]["timings"]["attempts"].append(
            dict(attempt="x-2", generation=2, granted_ms=122, ended_ms=151))
        self.assertIsNone(observed(pair, 100)["provider_microusd"])
        rows = [dict(job=j, attempt=j + "-" + str(g), generation=g, provider_microusd=5)
                for j, g in (("x", 1), ("y", 1), ("x", 2))]
        export = dict(schema=1, rows=rows, provider_bill_microusd=16)
        self.assertEqual(observed(pair, 100, export),
                         dict(attempts=3, pair_end_ms=51, model_microusd=None,
                              provider_microusd=15, provider_bill_minus_rows_microusd=1))
        for other in (timing("x", 125), timing("y", None), timing("y", 99), timing("y", 95)):
            with self.assertRaises(ValueError):
                observed([pair[0], other], 100)

    def test_cli_only_outputs_aggregates(self):
        with tempfile.TemporaryDirectory() as folder:
            files = [Path(folder) / str(i) for i in range(3)]
            for path, doc in zip(files, (CASE, timing("private-name", 110), timing("y", 170))):
                path.write_text(json.dumps(doc))
            cmd = [sys.executable, "-B", Path(__file__).with_name("fleet_forecast.py"),
                   files[0], "--observed", *files[1:], "--decision-ms", "100"]
            result = subprocess.run(cmd, check=True, capture_output=True, text=True)
            self.assertEqual(json.loads(result.stdout)["observed"]["pair_end_ms"], 70)
            self.assertNotIn("private-name", result.stdout + result.stderr)
            files[0].write_text('{"schema":1,"schema":1,"secret":"private-name"}')
            result = subprocess.run(cmd, capture_output=True, text=True)
            self.assertEqual(result.returncode, 2)
            self.assertNotIn("private-name", result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
