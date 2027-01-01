import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import bridge


class Operations(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.path = self.root / "batch.json"
        self.batch = "a" * 64
        self.other = "b" * 64
        self.calls = []
        self.head = "head"
        self.digest = "approved"
        self.applied = False
        for p in (
            patch.object(bridge, "call", self.fabric),
            patch.object(bridge, "clean_head", lambda repo: self.head),
            patch(
                "subprocess.run",
                return_value=bridge.subprocess.CompletedProcess([], 0, b"ChatGPT", b""),
            ),
        ):
            p.start()
            self.addCleanup(p.stop)

    def fabric(self, repo, *args):
        self.calls.append(args)
        if args[0] == "run":
            batch = self.other if "--goal=other" in args else self.batch
            if "--plan" not in args:
                self.assertEqual(args[-2:], ("--expect-batch", batch))
            return {
                "batch": batch,
                "files": ["demo.py"],
                "jobs": ["one"],
                "base": "snap",
            }
        if args[0] == "ps":
            return {"jobs": ["one"], "outcomes": [{"state": "succeeded"}]}
        if args[0] == "accept":
            self.assertIn("--no-merge", args)
            self.applied = "--apply" in args
            return {
                "patch": "change",
                "head": self.head,
                "digest": self.digest,
                "applied": self.applied,
                "patch_digest": "patch",
                "project": "demo",
            }
        self.fail(str(args))

    def invoke(self, op, **args):
        return bridge.operate(self.root, self.path, op, args)

    def plan(self, goal="first"):
        return self.invoke("plan", goals=json.dumps([goal]))["batch"]

    def start(self):
        self.invoke("start", batch=self.plan())

    def test_interleaved_plans_and_replay(self):
        first = self.plan()
        second = self.plan("other")
        self.invoke("start", batch=first)
        self.invoke("start", batch=second)
        self.assertTrue(self.invoke("start", batch=first)["reused"])
        self.assertEqual(self.invoke("jobs", batch=second)["goals"], ["other"])
        self.assertEqual(
            sum(c[0] == "run" and "--plan" not in c for c in self.calls), 2
        )

    def test_reject_changed_head(self):
        first = self.plan()
        self.head = "changed"
        with self.assertRaises(ValueError):
            self.invoke("start", batch=first)
        self.assertEqual(len(self.calls), 1)

    def test_jobs_selects_unsubmitted_plan(self):
        first = self.plan()
        self.plan("other")
        jobs = self.invoke("jobs", batch=first)
        self.assertTrue(jobs["planned"])
        self.assertEqual(jobs["goals"], ["first"])
        self.assertEqual(self.invoke("jobs")["goals"], ["other"])
        with self.assertRaisesRegex(ValueError, "Unknown batch"):
            self.invoke("jobs", batch="c" * 64)

    def test_replan_identical_tree_on_new_head(self):
        first = self.plan()
        self.head = "amended"
        self.assertEqual(self.plan(), first)
        self.invoke("start", batch=first)
        previous = self.invoke("preview", batch=first)
        self.head = "amended-again"
        self.assertTrue(self.invoke("plan", goals='["first"]')["submitted"])
        self.assertTrue(self.invoke("start", batch=first)["reused"])
        with self.assertRaisesRegex(ValueError, "digest mismatch"):
            self.invoke("accept", batch=first, digest=previous["digest"])
        self.assertFalse(self.applied)
        self.assertEqual(self.invoke("preview", batch=first)["head"], self.head)

    def test_no_implicit_approval(self):
        self.start()
        with self.assertRaises(ValueError):
            self.invoke("accept", batch=self.batch, digest="approved")
        self.invoke("preview", batch=self.batch)
        self.digest = "changed"
        with self.assertRaises(ValueError):
            self.invoke("accept", batch=self.batch, digest="approved")
        self.assertFalse(self.applied)

    def test_apply_exact_digest(self):
        self.start()
        preview = self.invoke("preview", batch=self.batch)
        result = self.invoke("accept", batch=self.batch, digest=preview["digest"])
        self.assertTrue(result["applied"])
        self.assertEqual(self.calls[-1][-2:], ("--apply", "approved"))

    def test_reject_unknown_batch_or_path(self):
        for batch in ("../root", self.other):
            with self.assertRaises(ValueError):
                self.invoke("preview", batch=batch)
        self.assertFalse(self.calls)

    def test_untrusted_goal_is_a_single_argument(self):
        self.plan("--capsule-auto $(exit 1)")
        self.assertIn("--goal=--capsule-auto $(exit 1)", self.calls[-1])

    def test_model_access(self):
        first = self.plan()
        with (
            patch(
                "subprocess.run",
                return_value=bridge.subprocess.CompletedProcess([], 0, b"API key", b""),
            ),
            self.assertRaises(ValueError),
        ):
            self.invoke("start", batch=first)
        self.assertTrue(all("--plan" in c for c in self.calls))

    def test_burst_requires_consent_and_deduplicates(self):
        plan = self.invoke("plan", goals='["first","second"]', overflow="daytona")
        self.assertTrue(plan["overflow"])
        self.assertIn("--no-restart", self.calls[-1])
        with patch.object(bridge.cloud(), "launch") as start:
            with self.assertRaisesRegex(ValueError, "allow-daytona"):
                self.invoke("start", batch=plan["batch"])
            start.assert_not_called()
            self.invoke("start", batch=plan["batch"], allow="daytona")
            with patch.object(bridge, "progress", return_value={"phase": "pairing"}):
                self.assertTrue(
                    self.invoke("start", batch=plan["batch"], allow="daytona")["reused"]
                )
            start.assert_called_once()
        with (
            patch.object(
                bridge, "progress", return_value={"phase": "finished", "deleted": False}
            ),
            self.assertRaisesRegex(ValueError, "cleanup"),
        ):
            self.invoke("preview", batch=plan["batch"])

        with (
            patch.object(
                bridge,
                "progress",
                return_value={
                    "phase": "finished",
                    "deleted": True,
                    "outcomes": [{"state": "succeeded"}] * 2,
                    "edits": {"a": 1, "b": 0},
                    "jobs": ["a", "b"],
                },
            ),
            self.assertRaisesRegex(ValueError, "no edit"),
        ):
            self.invoke("preview", batch=plan["batch"])

    def test_one_goal_stays_local(self):
        plan = self.invoke("plan", goals='["first"]', overflow="daytona")
        self.assertFalse(plan["overflow"])
        with self.assertRaisesRegex(ValueError, "at most one"):
            self.invoke("plan", goals='["a","b","c"]', overflow="daytona")
