"""Run after building the Fabric CLI. No daemon or worker required."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import tomllib
import unittest

from fleet_schedule import run, schedule, template


A, B, C = ("fab1" + c * 51 + "a" for c in "abc")
ROOT = Path(__file__).resolve().parents[1]
os.environ.setdefault("FABRIC_BIN", str(ROOT / "target/debug/fabric"))
SOURCE = f"""version = 1
operation_key = "private-key"
base = "{'ab' * 32}"
harness = "codex"
goals = ["private-goal", "b", "c", "d", "e"]
"""


def inputs(count):
    routes = [dict(goal_index=i, node=None, mode="automatic") for i in range(count)]
    state = template("digest", routes)
    state["free_slots"]["automatic"] = 1
    for g in state["goals"]:
        g.update(estimate_ms=1, state="approved")
    return state, routes


class Schedule(unittest.TestCase):
    def test_join_ties_and_blocked_branches(self):
        state, routes = inputs(6)
        a, b, c, d, e, f = state["goals"]
        a.update(estimate_ms=8)
        c.update(estimate_ms=4, after=[1])
        d.update(estimate_ms=4, after=[1])
        e.update(estimate_ms=4, after=[2, 3])
        f.update(estimate_ms=100, after=[0], state="held")
        report = schedule(state, "digest", routes)
        self.assertEqual(report["dispatch_order"], [1])
        rows = report["goals"]
        self.assertEqual(rows[0]["reason"], "slots_taken")
        self.assertEqual(rows[1]["path_ms"], 9)
        self.assertEqual(rows[1]["next_goal"], 2)
        self.assertEqual(rows[4]["waiting_for"], [2, 3])
        self.assertEqual(rows[5]["reason"], "held")
        b.update(state="done")
        a.update(state="failed")
        self.assertEqual(schedule(state, "digest", routes)["dispatch_order"], [2])
        c.update(state="running")
        d.update(state="done")
        self.assertEqual(schedule(state, "digest", routes)["dispatch_order"], [])
        c.update(state="done")
        self.assertEqual(schedule(state, "digest", routes)["dispatch_order"], [4])

    def test_deep_chain(self):
        state, routes = inputs(1000)
        for i in range(1, 1000):
            state["goals"][i]["after"] = [i - 1]
        self.assertEqual(schedule(state, "digest", routes)["goals"][0]["path_ms"], 1000)

    def test_invalid_state_fails_closed(self):
        for change in [dict(after=[0]), dict(after=[2]), dict(after=[1, 1]), dict(after=[False]),
                       dict(after=[1], state="done"), dict(estimate_ms=True), dict(estimate_ms=0),
                       dict(state="success"), dict(approved=True)]:
            state, routes = inputs(2)
            state["goals"][0].update(change)
            with self.assertRaises(ValueError):
                schedule(state, "digest", routes)
        state, routes = inputs(2)
        for slots in ({}, {"automatic": True}, {"automatic": -1}):
            with self.assertRaises(ValueError):
                schedule(dict(state, free_slots=slots), "digest", routes)


class Native(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.source = self.root / "fleet.toml"
        self.snapshot = self.root / "state.json"

    def plan(self, text):
        self.source.write_text(text)
        self.state = run(self.source)
        for g in self.state["goals"]:
            g.update(estimate_ms=1, state="approved")
        self.state["free_slots"] = dict.fromkeys(self.state["free_slots"], 1)
        return self.state["goals"]

    def export(self, name):
        self.snapshot.write_text(json.dumps(self.state))
        review = run(self.source, self.snapshot)
        target = self.root / name
        self.assertEqual(run(self.source, self.snapshot, target, review["review_sha256"]), review)
        self.assertEqual(target.stat().st_mode & 0o777, 0o700)
        for p in target.iterdir():
            self.assertEqual(p.stat().st_mode & 0o777, 0o600)
        return review

    def test_pins_primary_limits_and_retry(self):
        goals = self.plan(SOURCE + f"""runners = ["{A}", "{B}"]
max_capsule_goals = 1
max_estimated_capsule_microusd = 20
[[capsule]]
goal_index = 3
primary = "{C}"
replay_safe = true
estimated_cost_microusd = 20
""")
        goals[4].update(after=[2], estimate_ms=20)
        self.state["free_slots"][B] = 0
        report = self.export("first")
        self.assertEqual(report["dispatch_order"], [2, 3])
        self.assertEqual(report["goals"][1]["reason"], "no_capacity")
        self.assertNotIn("private", json.dumps(report))
        data = (self.root / "first/goal-2.toml").read_bytes()
        pin = tomllib.loads(data.decode())
        self.assertEqual(pin["runners"], [A])
        self.assertEqual(pin["goals"], ["c"])
        route = tomllib.loads((self.root / "first/goal-3.toml").read_text())
        self.assertEqual(route["capsule"], [dict(goal_index=0, primary=C, replay_safe=True,
                                                 estimated_cost_microusd=20)])
        self.assertEqual(route["max_estimated_capsule_microusd"], 20)
        self.assertEqual(route["max_capsule_goals"], 1)
        goals[3].update(estimate_ms=50)
        self.assertEqual(self.export("retry")["dispatch_order"], [3, 2])
        self.assertEqual((self.root / "retry/goal-2.toml").read_bytes(), data)

    def test_overflow_roundtrip_and_stale_snapshot(self):
        self.plan(SOURCE.replace("private-goal", 'ö\\nü\\"') + """[[capsule]]
goal_index = 0
overflow = true
replay_safe = true
""")
        report = self.export("first")
        child = tomllib.loads((self.root / "first/goal-0.toml").read_text())
        self.assertEqual(child["goals"], ['ö\nü"'])
        self.assertEqual(child["capsule"], [dict(goal_index=0, replay_safe=True, overflow=True)])
        self.state["free_slots"]["automatic"] = 2
        self.snapshot.write_text(json.dumps(self.state))
        with self.assertRaisesRegex(ValueError, "review"):
            run(self.source, self.snapshot, self.root / "changed", report["review_sha256"])
        self.assertFalse((self.root / "changed").exists())
        self.source.write_text(SOURCE)
        with self.assertRaisesRegex(ValueError, "manifest changed"):
            run(self.source, self.snapshot)

    def test_parent_budget_replay_and_direct_approval_refused(self):
        over = SOURCE + "max_estimated_capsule_microusd = 10\n" + "".join(
            f"[[capsule]]\ngoal_index = {i}\noverflow = true\nreplay_safe = true\n"
            "estimated_cost_microusd = 6\n" for i in [1, 2])
        for text in [over, over.replace("= 10", "= 20").replace("replay_safe = true", "replay_safe = false"),
                     '{"automatic":{"max_starts":1},"goals":["private-goal"]}']:
            self.source.write_text(text)
            result = subprocess.run([sys.executable, "-B", ROOT / "scripts/fleet_schedule.py",
                                     self.source], text=True, capture_output=True)
            self.assertEqual(result.returncode, 2)
            self.assertNotIn("private", result.stderr + result.stdout)


if __name__ == "__main__":
    unittest.main()
