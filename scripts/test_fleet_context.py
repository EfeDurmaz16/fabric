import hashlib
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

import fleet_context as context

JOB = "0" * 26
ATTEMPT = "1" * 26
BASE = "a" * 64
RUNNER = "fab1" + "a" * 52


class ContextTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "context.json"
        self.ack = dict(kind="checkpoint_ack", attempt=ATTEMPT, seq=42, ref=BASE, digest="c" * 64)
        self.source = dict(job=JOB, revision="10", goal="Repair parser", primary_task="primary",
                           attempts=[dict(task="primary", attempt=ATTEMPT)])
        self.decision = dict(what="Keep strict mode", reason="Reject ambiguous input")
        self.report = dict(
            schema=1, job=self.source, evidence=[self.ack],
            notes=[dict(revision="2", decision=self.decision),
                   dict(revision="3", question=dict(text="already answered")),
                   dict(revision="4", answer=dict(question="3", text="private answer")),
                   dict(revision="5", question=dict(text="Cover trailing bytes"))],
            transcript="private session", provider_operations=[dict(locator="private account")],
        )
        self.sent = []
        mock = patch.object(context, "fabric", self.cli)
        mock.start()
        self.addCleanup(mock.stop)

    def cli(self, command, arg, *flags):
        if command == "node":
            return dict(node=dict(node=RUNNER))
        if command == "inspect":
            return dict(inspection=self.report)
        self.assertEqual(command, "run")
        if flags == ("--plan",):
            return dict(base=BASE, harness="claude", goals=1, capsule_goals=0,
                        placements=[dict(node=RUNNER, mode="pin")])
        self.sent.append(arg.read_text())
        return dict(base=BASE, jobs=["2" * 26])

    def handoff(self, digest=None, target="claude"):
        return context.run(JOB, BASE, target, self.path, digest)

    def test_review_is_private_and_only_projects_accepted_fields(self):
        receipt = self.handoff()
        digest = receipt["review_sha256"]
        self.assertEqual(self.sent, [])
        self.assertEqual(digest, hashlib.sha256(self.path.read_bytes()).hexdigest())
        self.assertEqual(self.path.stat().st_mode & 0o777, 0o600)
        self.assertNotIn("private", self.path.read_text())
        self.assertNotIn("parser", json.dumps(receipt))
        brief = json.loads(self.path.read_bytes())
        self.assertEqual(brief["schema"], 1)
        self.assertEqual(brief["goal"], self.source["goal"])
        self.assertEqual(brief["remaining_work"], ["Cover trailing bytes"])
        self.assertEqual(brief["decisions"], [self.decision])
        self.assertEqual(brief["evidence"]["cut_digest"], self.ack["digest"])
        with self.assertRaises(FileExistsError):
            self.handoff()
        self.handoff(digest)
        self.handoff(digest)
        self.assertEqual(self.sent[0], self.sent[1])
        self.assertIn("fleet-context-v1:" + digest, self.sent[0])
        self.assertIn('base = "' + BASE + '"', self.sent[0])
        self.assertIn("Cover trailing bytes", self.sent[0])

    def test_cannot_resign_a_tampered_file_or_change_the_target(self):
        digest = self.handoff()["review_sha256"]
        with self.assertRaises(context.Refused):
            self.handoff(digest, "codex")
        data = self.path.read_bytes().replace(b'"schema": 1', b'"schema": 2')
        self.path.write_bytes(data)
        for supplied in [digest, hashlib.sha256(data).hexdigest(), ""]:
            with self.assertRaises(context.Refused):
                self.handoff(supplied)
        self.assertFalse(self.sent)

    def test_rejects_public_or_indirect_input(self):
        digest = self.handoff()["review_sha256"]
        self.path.chmod(0o644)
        with self.assertRaises(context.Refused):
            self.handoff(digest)
        self.path.chmod(0o600)
        direct = self.path.rename(self.path.with_suffix(".saved"))
        self.path.symlink_to(direct)
        with self.assertRaises(OSError):
            self.handoff(digest)
        self.assertFalse(self.sent)

    def test_new_notes_cut_or_revision_invalidate_review(self):
        digest = self.handoff()["review_sha256"]
        for row, key, replacement in [(self.source, "revision", "11"),
                                      (self.decision, "what", "New choice"),
                                      (self.ack, "digest", "d" * 64)]:
            with patch.dict(row, {key: replacement}), self.assertRaises(context.Refused):
                self.handoff(digest)
        self.assertFalse(self.sent)

    def test_only_latest_ack_from_latest_primary_grant(self):
        for change in [dict(kind="checkpoint"), dict(ref="b" * 64), dict(attempt="2" * 26),
                       dict(seq=True), dict(digest="not a digest")]:
            with patch.dict(self.ack, change), self.assertRaises(context.Refused):
                self.handoff()
        self.report["evidence"].append(dict(self.ack, seq=43, ref="b" * 64))
        with self.assertRaises(context.Refused):
            self.handoff()
        self.report["evidence"].pop()
        self.source["attempts"].append(dict(task="primary", attempt="2" * 26))
        with self.assertRaises(context.Refused):
            self.handoff()
        self.assertFalse(self.path.exists())

    def test_private_or_oversize_text_refused_without_echo(self):
        for field, key in [(self.source, "goal"), (self.decision, "what"),
                           (self.decision, "reason"), (self.report["notes"][-1]["question"], "text")]:
            for value in ["ghp_" + "x" * 36, "https://a:b@host", "API_KEY=abc",
                          "Bearer test", "user: content", '{"role":"assistant"}',
                          "a\nb", "a" * context.TEXT_MAX_BYTES]:
                with patch.dict(field, {key: value}), self.assertRaises(context.Refused) as exc:
                    self.handoff()
                self.assertNotIn(value, str(exc.exception))
        self.assertFalse(self.path.exists())
        self.assertFalse(self.sent)

    def test_requires_open_work_and_full_inspection(self):
        for change in [dict(attempt=ATTEMPT), dict(schema=True), dict(notes=[])]:
            with patch.dict(self.report, change), self.assertRaises(context.Refused):
                self.handoff()


if __name__ == "__main__":
    unittest.main()
