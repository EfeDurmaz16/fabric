import json
import os
from pathlib import Path
import time
import subprocess
import sys
import tempfile
import unittest

from fleet_forecast import forecast, ingest, observed, replay
from fleet_usage import read
from test_fleet_comparison import run_data, save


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

    def test_rate_limit_is_bound_to_model_route_and_longest_active_window(self):
        event = dict(status=429, model="demo", model_route="east", observed_at_ms=9000,
                     retry_after_ms=3000)
        case = dict(self.sample, model_route="east", quota=[
            event, dict(event, model="other", retry_after_ms=None),
            dict(event, model_route="west", retry_after_ms=20000),
            dict(event, observed_at_ms=9999, retry_after_ms=1)])
        report = replay(case)
        self.assertEqual((report["choice"], report["retry_in_ms"]), ("defer", 2000))
        self.assertTrue(all(t is None for t in report["estimated_ready_ms"].values()))
        denied = forecast(case, self.plan, 2, 11000)
        self.assertFalse(denied["comparable"])
        self.assertNotIn("east", json.dumps(denied))
        case["observed_at_ms"] = 12000
        self.assertEqual(replay(case)["choice"], "burst")
        self.assertEqual(forecast(case, self.plan, 2, 12000),
                         forecast(dict(self.sample, observed_at_ms=12000), self.plan, 2, 12000))
        del event["retry_after_ms"]
        self.assertIsNone(replay(case)["retry_in_ms"])
        self.assertFalse(forecast(case, self.plan, 2, 12000)["comparable"])
        for change in (dict(retry_after_ms=-1), dict(status=200), dict(observed_at_ms=12001),
                       dict(retry_after_ms=True), dict(credential="bad")):
            with self.assertRaises(ValueError):
                replay(dict(case, quota=[dict(event, **change)]))

    def test_rate_ceiling_uses_pair_finish_and_never_relaxes_live_price_checks(self):
        case = dict(self.sample, max_microusd_per_second_saved=3, estimated_cost_microusd=10,
                    trusted_slot_ms=38334)
        self.assertEqual(replay(case)["choice"], "local")  # local already meets the deadline
        del case["deadline_ms"]
        self.assertEqual(replay(case)["choice"], "burst")
        self.assertEqual(replay(dict(case, trusted_slot_ms=38333))["reason"], "insufficient_savings")
        data = forecast(case, self.plan, 2, 11000)
        self.assertEqual(data["min_savings_ms"], 3334)
        self.assertEqual(data["max_estimated_capsule_microusd"], 10)
        self.assertNotIn("max_microusd_per_second_saved", data)
        self.assertEqual(replay(dict(case, min_savings_ms=3335))["choice"], "local")
        self.assertEqual(replay(dict(case, estimated_cost_microusd=None))["choice"], "local")
        self.assertEqual(replay(dict(case, cloud_approved=False))["choice"], "local")
        with self.assertRaises(ValueError):
            forecast(dict(case, max_microusd_per_second_saved=0), self.plan, 2, 11000)

    def test_throttle_needs_only_fresh_evidence_and_an_eligible_target(self):
        event = dict(status=429, model="demo", model_route="east", observed_at_ms=9800,
                     retry_after_ms=3000)
        case = dict(schema=1, model="demo", model_route="east", observed_at_ms=10000,
                    valid_for_ms=5000, quota=[event])
        denied = forecast(case, self.plan, 2, 11000)
        self.assertFalse(denied["comparable"])
        self.assertEqual(denied["batch_id"], self.plan["batch"])
        for change in (dict(estimated_cost_microusd=None), dict(comparable=False),
                       dict(local_ms=[1]), dict(cloud_approved=False)):
            self.assertEqual(forecast(dict(case, **change), self.plan, 2, 11000), denied)
        for goal, now in ((1, 11000), (2, 9999), (2, 15000)):
            with self.assertRaises(ValueError):
                forecast(case, self.plan, goal, now)
        with self.assertRaises(ValueError):
            forecast(case, dict(self.plan, model="other"), 2, 11000)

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


class HistoryTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.home = Path(temp.name)
        self.history = self.home / "history"
        self.history.mkdir(mode=0o700)
        self.plan = dict(submitted=False, batch="a" * 64, model="m",
                         files=["private.txt", "public.txt"], goals=["private task", "public task"],
                         scope=dict(goals=[["private.txt"], ["public.txt"]]),
                         automatic=dict(model="m", goal_indices=[1], max_starts=1, replay_safe=True))
        profile = dict(head="same", files=self.plan["files"], goals=self.plan["goals"],
                       scope=self.plan["scope"], script_digest="check",
                       resources="2cpu", model_route="east", goal_index=2)
        self.case = dict(schema=1, model="m", observed_at_ms=1000, valid_for_ms=5000,
                         profile=profile, private_remaining_ms=200, trusted_slot_ms=100,
                         steady_wait_ms=50, cloud_approved=True, max_estimated_capsule_microusd=10,
                         max_microusd_per_second_saved=50)
        for i in range(6):
            folder = self.history / str(i)
            run_data(folder, str(i), 400)
            folder.chmod(0o700)
            self.replace(folder, "plan", scope=self.plan["scope"])
            job = str(i) + "2"
            route = "local" if i < 3 else "cloud"
            placement = dict(schema=1, job=job, batch=str(i), route=route, resources="2cpu",
                             model_route="east")
            usage = read(folder / "usage.json")
            for row in usage["rows"]:
                row["served_model"] = "m"
                row["provider_microusd"] = 0
            if route == "cloud":
                placement["requested_ms"] = 96
                usage["workers"] = [dict(job=job, allocation=f"vm{i}", cleanup="confirmed", vm_ms=220)]
                usage["rows"][1]["provider_microusd"] = 1
                usage["rows"][2]["provider_microusd"] = i - 2
            usage["provider_bill_microusd"] = sum(r["provider_microusd"] for r in usage["rows"])
            save(folder, "placement", placement)
            save(folder, "usage", usage)

    def replace(self, folder, name, **changes):
        save(folder, name, {**read(folder / (name + ".json")), **changes})

    def test_history_includes_capacity_request_and_retry_costs(self):
        case = ingest(self.case, self.history, self.plan, 2)
        self.assertEqual(case["local_ms"], [195] * 3)
        self.assertEqual(case["cloud_ms"], [199] * 3)
        self.assertEqual(case["estimated_cost_microusd"], 4)
        self.assertEqual(replay(case)["choice"], "burst")
        self.assertEqual(forecast(case, self.plan, 2, 1100)["min_savings_ms"], 80)
        self.replace(self.history / "4", "placement", resources="1cpu")
        case = ingest(self.case, self.history)
        self.assertFalse(case["comparable"])
        self.assertEqual(len(case["cloud_ms"]), 2)
        self.assertIsNone(case["estimated_cost_microusd"])
        with self.assertRaises(ValueError):
            forecast(case, self.plan, 2, 1100)

    def test_unreconciled_or_unknown_charges_never_trigger_burst(self):
        folder = self.history / "3"
        usage = read(folder / "usage.json")
        for change in (dict(provider_bill_microusd=100), dict(provider_bill_microusd=None),
                       dict(workers=[]), dict(workers=[dict(usage["workers"][0], cleanup="failed")])):
            save(folder, "usage", {**usage, **change})
            case = ingest(self.case, self.history)
            self.assertIsNone(case["estimated_cost_microusd"])
            self.assertEqual(replay(case)["reason"], "missing_estimate")
            with self.assertRaises(ValueError):
                forecast(case, self.plan, 2, 1100)

    def test_refuses_mixed_injected_or_reused_evidence(self):
        for plan, goal in ((self.plan, 1), (dict(self.plan, files=["q"]), 2)):
            with self.assertRaises(ValueError):
                ingest(self.case, self.history, plan, goal)
        with self.assertRaises(ValueError):
            ingest(dict(self.case, comparable=True), self.history)
        first = self.history / "0"
        other = self.history / "1"
        for path in first.iterdir():
            (other / path.name).write_bytes(path.read_bytes())
        with self.assertRaisesRegex(ValueError, "repeated run"):
            ingest(self.case, self.history)

    def test_refuses_unsafe_sources_and_bad_clock(self):
        folder = self.history / "4"
        folder.chmod(0o755)
        with self.assertRaises(ValueError):
            ingest(self.case, self.history)
        folder.chmod(0o700)
        link = folder / "link"
        link.symlink_to(folder / "usage.json")
        with self.assertRaises(ValueError):
            ingest(self.case, self.history)
        link.unlink()
        self.replace(folder, "placement", requested_ms=101)
        with self.assertRaises(ValueError):
            ingest(self.case, self.history)

    def test_rejects_missing_served_model_and_contradictory_route(self):
        folder = self.history / "0"
        usage = read(folder / "usage.json")
        rows = usage["rows"]
        for model in (None, "different"):
            rows[-1]["served_model"] = model
            save(folder, "usage", usage)
            with self.assertRaisesRegex(ValueError, "served model"):
                ingest(self.case, self.history)
        rows[-1]["served_model"] = "m"
        usage["workers"] = [dict(job="02", allocation="paid", cleanup="confirmed", vm_ms=20)]
        save(folder, "usage", usage)
        with self.assertRaisesRegex(ValueError, "paid worker"):
            ingest(self.case, self.history)

    def test_cli_history_replaces_previous_permit_on_throttle(self):
        save(self.home, "plan", self.plan)
        cmd = [sys.executable, "-B", Path(__file__).with_name("fleet_forecast.py"),
               self.home / "case.json", "--history", self.history,
               "--publish-for", self.home / "plan.json", "--goal", "2"]
        now = time.time_ns() // 1_000_000
        event = dict(status=429, model="m", model_route="east", observed_at_ms=now,
                     retry_after_ms=60000)
        def publish(quota, expected_status=0):
            save(self.home, "case", dict(self.case, observed_at_ms=now, quota=quota))
            result = subprocess.run(cmd, env=dict(os.environ, FABRIC_HOME=str(self.home)),
                                    capture_output=True, text=True)
            self.assertEqual(result.returncode, expected_status, result.stderr)
            wire = read(self.home / "forecast.json")
            if not expected_status:
                self.assertEqual(json.loads(result.stdout)["quota_blocked"], bool(quota))
                self.assertEqual(wire["comparable"], not quota)
                self.assertEqual(wire["min_savings_ms"], 0 if quota else 80)
            for secret in ("private task", "public.txt", "east", "sensitive"):
                self.assertNotIn(secret, result.stdout + result.stderr + json.dumps(wire))
            return wire

        folder = self.history / "4"
        for name, change in (("placement", dict(resources="other")),
                             ("usage", dict(provider_bill_microusd=999)),
                             ("usage", dict(rows=[]))):
            with self.subTest(change=change):
                permit = publish([])
                original = read(folder / (name + ".json"))
                self.replace(folder, name, **change)
                self.assertEqual(publish([dict(event, model_route="west")], 2), permit)
                denied = publish([event])
                self.assertEqual((denied["local_ms"], denied["cloud_ms"]), ([], []))
                self.assertEqual(denied["goal_index"], 2)
                self.assertEqual(denied["batch_id"], permit["batch_id"])
                save(folder, name, original)


if __name__ == "__main__":
    unittest.main()
