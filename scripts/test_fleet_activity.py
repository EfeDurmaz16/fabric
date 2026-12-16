import argparse
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from fleet_activity import Activity, STATES, live


JOB = "01JABCDEFGHJKMNPQRSTVWXYZ0"
ATTEMPT = "01JABCDEFGHJKMNPQRSTVWXYZ1"
URGENT = "01JABCDEFGHJKMNPQRSTVWXYZ2"
SCRIPT = Path(__file__).with_name("fleet_activity.py")


def sample(state="idle", seq=1, elapsed=70, *, background=0, children=None, grant=1):
    row = dict(attempt=ATTEMPT if grant == 1 else URGENT,
               generation=str(grant), status="running", task="primary")
    if state is not None:
        row["activity"] = dict(state=state, seq=seq, elapsed_ms=elapsed,
                               background=background, children=children or [])
    job = dict(job=JOB, state="active", generation=str(grant), primary_task="primary",
               goal="PRIVATE", tasks=[dict(task="primary", state="open")], attempts=[row])
    return dict(job=dict(job=job, parked=False, provider_operations=[], blockers=[], residuals=[]))


class ActivityTest(unittest.TestCase):
    def test_event_ranges_and_gaps_do_not_count_twice(self):
        stats = Activity()
        for doc in (sample("waiting_for_model"), sample("waiting_for_model"),
                    sample("executing_tool", 2, 90), sample("running", 3, 150, background=1),
                    sample("idle", 4, 200), sample("generating", 6, 250),
                    sample(None), sample("idle", 7, 330), sample("idle", 8, 350)):
            stats.observe(doc)
        report = stats.report()
        self.assertIsNone(report["observer_ms"])
        self.assertNotIn("PRIVATE", json.dumps(report))
        ms = report["attempts"][0]["runner_ms"]
        self.assertEqual({k: v for k, v in ms.items() if v}, {
            "waiting_for_model": 20, "executing_tool": 60, "background": 50,
            "unknown": 130, "idle": 20,
        })

    def test_heartbeat_does_not_erase_a_sampling_gap(self):
        stats = Activity()
        for i, doc in enumerate([sample(), sample(None), sample(), sample(),
                                 sample("running", seq=2, elapsed=270)]):
            stats.observe(doc, i * 1000)
        runner = stats.report()["attempts"][0]["runner_ms"]
        self.assertEqual(runner["unknown"], 200)
        self.assertEqual(runner["idle"], 0)

    def test_grants_and_stale_samples_break_idle(self):
        stats = Activity()
        for i, doc in [(0, sample()), (1000, sample()), (8000, sample()),
                       (9000, sample(grant=2)), (10000, sample(None, grant=2))]:
            stats.observe(doc, i)
        self.assertEqual(stats.observer["idle"], 1000)
        self.assertEqual(stats.observer["unknown"], 9000)
        self.assertEqual(stats.occupancy_ms, 2000)
        self.assertEqual(stats.idle_ms, 0)
        self.assertEqual(len(stats.report()["attempts"]), 2)

    def test_nonrunning_and_unknown_state_never_infer_idle(self):
        stats = Activity()
        stopped = sample()
        stopped["job"]["job"]["attempts"][0]["status"] = "checkpointed"
        for i, doc in enumerate([sample("PRIVATE"), sample("PRIVATE"), stopped]):
            stats.observe(doc["job"], i * 1000)
        self.assertEqual(stats.observer["unknown"], 2000)
        self.assertEqual(stats.occupancy_ms, 1000)
        self.assertNotIn("PRIVATE", json.dumps(stats.report()))

    def test_reject_regression_and_invalid_counts(self):
        for doc in (sample("idle", 1, 90), sample("idle", 2, 69),
                    sample("idle", 0, 70), sample(background=False), sample(seq=-1)):
            stats = Activity()
            stats.observe(sample(), 1)
            with self.assertRaises(ValueError):
                stats.observe(doc, 2)

    def test_cli_cost_estimates_require_distinct_evidence(self):
        with tempfile.TemporaryDirectory() as folder:
            files = []
            for i in (0, 1000):
                path = Path(folder) / str(i)
                path.write_text(json.dumps(dict(observed_ms=i, inspection=sample())))
                files.append(path)
            cmd = [sys.executable, "-B", SCRIPT, *files, "--rate-microusd-hour", "3600000"]
            result = json.loads(subprocess.check_output(cmd))
            self.assertIsNone(result["billable_compute_estimate_microusd"])
            self.assertEqual(result["observed_occupancy_estimate_microusd"], 1000)
            metered = json.loads(subprocess.check_output(cmd + ["--billable-ms", "2000"]))
            self.assertEqual(metered["billable_compute_estimate_microusd"], 2000)
            self.assertIsNone(metered["provider_microusd"])
            self.assertNotEqual(subprocess.run(cmd + ["--preempt-for", URGENT],
                                               capture_output=True).returncode, 0)


class YieldTest(unittest.TestCase):
    def invoke(self, doc, final=None, **options):
        args = dict(job=JOB, attempt=ATTEMPT, generation="1", preempt_for=URGENT,
                    samples=16, idle_ms=15000, trust_runner=True, replay_safe=True)
        args.update(options)
        samples = doc if isinstance(doc, list) else [doc] * 16
        replies = samples + [final or samples[-1], dict(outcome="requested")]
        self.commands = []

        def cli(*command):
            self.commands.append(command)
            return replies.pop(0)

        with patch("fleet_activity.managed", side_effect=cli), patch("time.sleep"), patch(
                "time.monotonic_ns", side_effect=[i * 10**9 for i in range(17)]):
            return live(argparse.Namespace(**args))

    def test_only_exact_idle_attempt_can_request_yield(self):
        outcome = self.invoke(sample())
        self.assertEqual(outcome["preemption"], "requested")
        self.assertEqual(self.commands, [("inspect", JOB)] * 17 + [
            ("preempt", JOB, "--attempt", ATTEMPT, "--urgent", URGENT, "--replay-safe")])

    def test_contiguous_idle_updates_count_but_final_read_must_match(self):
        samples = [sample(seq=1 + i // 3, elapsed=1000 * (i // 6)) for i in range(16)]
        result = self.invoke(samples)
        self.assertEqual(result["preemption"], "requested")
        self.assertEqual(result["observed_idle_streak_ms"], 16000)
        self.assertEqual(result["observer_ms"]["idle"], 16000)
        with self.assertRaises(ValueError):
            self.invoke(samples, final=sample(seq=7, elapsed=4000))
        self.assertEqual(self.commands, [("inspect", JOB)] * 17)

    def test_skipped_idle_event_or_unsafe_sample_resets_window(self):
        for middle in (sample(seq=3), sample("waiting_for_permission", seq=2),
                       sample(seq=2, background=1), sample(None)):
            with self.assertRaises(ValueError):
                self.invoke([sample()] * 8 + [middle] + [sample(seq=4)] * 7)
            self.assertEqual(self.commands, [("inspect", JOB)] * 16)

    def test_missing_approval_or_wrong_grant_never_yields(self):
        for options in (dict(trust_runner=False), dict(replay_safe=False), dict(preempt_for=JOB),
                        dict(attempt=URGENT), dict(generation="2"), dict(idle_ms=60000)):
            with self.assertRaises(ValueError):
                self.invoke(sample(), **options)
            self.assertTrue(all(cmd == ("inspect", JOB) for cmd in self.commands))

    def test_only_idle_without_other_work_is_eligible_including_last_read(self):
        blocked = sample()
        blocked["job"]["provider_operations"] = [{}]
        child = sample()
        child["job"]["job"]["tasks"].append(dict(task="worker"))
        pending = sample()
        pending["job"]["job"]["attempts"][0]["activity"]["permission"] = {"request": "PRIVATE"}
        plan = sample()
        plan["job"]["job"]["attempts"][0]["activity"].update(plan_done=1, plan_total=2)
        cases = [sample(s) for s in (STATES - {"idle"}) | {"future", None}]
        cases.extend([blocked, pending, plan, child, sample(background=1), sample(children=[{"id": "PRIVATE"}]),
                      sample(seq=2), sample(grant=2)])
        for final in cases:
            with self.assertRaises(ValueError):
                self.invoke(sample(), final)
            self.assertEqual(self.commands, [("inspect", JOB)] * 17)

    def test_no_implicit_preemption(self):
        report = self.invoke(sample(), preempt_for=None, attempt=None, generation=None,
                             replay_safe=False, trust_runner=False)
        self.assertNotIn("preemption", report)
        self.assertEqual(self.commands, [("inspect", JOB)] * 16)


if __name__ == "__main__":
    unittest.main()
