import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from fleet_usage import compare, read


def save(folder, name, data):
    (folder / (name + ".json")).write_text(json.dumps(data), encoding="utf8")


def run_data(folder, prefix, elapsed):
    folder.mkdir()
    jobs = [prefix + str(i) for i in range(1, 3)]
    save(folder, "plan", dict(batch=prefix, goals=["private task", "public task"],
                              files=["private.txt", "public.txt"], model="m"))
    save(folder, "submitted", dict(batch=prefix, jobs=jobs))
    save(folder, "verified", dict(batch=prefix, jobs=jobs, applied=False, head="same",
                                  patch_digest="patch", patch="sensitive",
                                  verification=dict(status="passed", script_digest="check")))
    save(folder, "elapsed", dict(batch=prefix, jobs=jobs, elapsed_ms=elapsed))
    rows = []
    for i, job in enumerate(jobs, 1):
        attempts = []
        for generation in range(1, i + 1):
            attempt = job + str(generation)
            attempts.append(dict(generation=generation, attempt=attempt,
                                 granted_ms=100 * generation, ended_ms=100 * generation + 95))
            rows.append(dict(job=job, attempt=attempt, generation=generation,
                             provider_microusd=1, model_microusd=2))
        save(folder, f"timing-{i}", dict(timings=dict(schema=1, job=job, created_ms=95,
                                                      attempts=attempts)))
    save(folder, "usage", dict(batch=prefix, schema=1, rows=rows, workers=[],
                               provider_bill_microusd=3))


class ComparisonTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.a, self.b = Path(temp.name) / "before", Path(temp.name) / "after"
        run_data(self.a, "a", 400)
        run_data(self.b, "b", 350)
        self.worker = dict(job="b2", allocation="vm", vm_ms=120, cleanup="confirmed")

    def replace(self, name, **fields):
        save(self.b, name, {**read(self.b / (name + ".json")), **fields})

    def report_models(self):
        for folder in (self.a, self.b):
            usage = read(folder / "usage.json")
            for row in usage["rows"]:
                row["served_model"] = "m"
            save(folder, "usage", usage)

    def test_savings_are_signed_and_include_retry_costs(self):
        self.report_models()
        rows = read(self.b / "usage.json")["rows"]
        rows[-1].update(provider_microusd=0, model_microusd=0)
        self.replace("usage", rows=rows, provider_bill_microusd=2, workers=[self.worker])
        saved = compare(self.a, self.b)["savings"]
        self.assertEqual(saved, dict(eligible=True, reasons=[], approval_to_verified_ms=50,
                                     paid_starts=-1, vm_ms=-120, provider_microusd=1,
                                     model_microusd=2, retry_microusd=3, total_microusd=3))
        self.assertEqual(compare(self.b, self.a)["savings"]["total_microusd"], -3)

    def test_savings_require_complete_evidence_for_both_runs(self):
        self.report_models()
        original = read(self.b / "usage.json")
        self.assertEqual(compare(self.a, self.b)["savings"]["total_microusd"], 0)
        for change, reason in (
                (dict(provider_bill_microusd=None), "unreconciled_bill"),
                (dict(provider_bill_microusd=2), "unreconciled_bill"),
                (dict(workers=None), "missing_inventory"),
                (dict(workers=[dict(self.worker, cleanup="pending")]), "unconfirmed_cleanup"),
                (dict(workers=[dict(self.worker, vm_ms=None)]), "missing_lifetime"),
                (dict(rows=original["rows"][:-1]), "incomplete_charges"),
                (dict(rows=[dict(r, cleanup="failed") for r in original["rows"]]),
                 "unconfirmed_cleanup"),
                (dict(rows=[dict(r, model_microusd=None) for r in original["rows"]]),
                 "incomplete_charges"),
                (dict(rows=[dict(r, served_model=None) for r in original["rows"]]),
                 "missing_served_model")):
            save(self.b, "usage", {**original, **change})
            for side, pair in (("candidate", (self.a, self.b)), ("baseline", (self.b, self.a))):
                with self.subTest(change=change, side=side):
                    saved = compare(*pair)["savings"]
                    self.assertFalse(saved["eligible"])
                    self.assertIn(side + "_" + reason, saved["reasons"])
                    self.assertIsNone(saved["total_microusd"])
        save(self.b, "usage", original)
        self.replace("verified", patch_digest="another")
        self.assertEqual(compare(self.a, self.b)["savings"]["reasons"], ["different_patch"])

    def test_retry_cannot_silently_switch_models(self):
        self.report_models()
        rows = read(self.b / "usage.json")["rows"]
        rows[-1]["served_model"] = "another"
        self.replace("usage", rows=rows)
        with self.assertRaisesRegex(ValueError, "served model"):
            compare(self.a, self.b)

    def test_overlapping_attempts_and_worker_shared_across_retries(self):
        self.replace("usage", workers=[self.worker])
        report = compare(self.a, self.b)
        self.assertTrue(report["same_patch"])
        self.assertEqual(report["candidate_minus_baseline"]["approval_to_verified_ms"], -50)
        self.assertEqual(report["candidate"]["authority_span_ms"], 200)
        self.assertEqual(report["candidate"]["retries"], 1)
        self.assertEqual(report["candidate"]["total_microusd"], 9)
        self.assertEqual(report["candidate"]["paid_starts"], 1)
        self.assertEqual(report["candidate"]["vm_ms"], 120)
        self.assertEqual(report["candidate"]["unconfirmed_cleanup"], 0)

    def test_incomplete_billing_or_cleanup_does_not_claim_savings(self):
        self.replace("usage", workers=[dict(self.worker, cleanup="failed")],
                     provider_bill_microusd=4)
        report = compare(self.a, self.b)
        self.assertIsNone(report["candidate_minus_baseline"]["total_microusd"])
        self.assertEqual(report["candidate"]["provider_bill_minus_rows_microusd"], 1)
        self.assertIsNone(report["candidate"]["vm_ms"])
        self.assertEqual(report["candidate"]["unconfirmed_cleanup"], 1)
        (self.b / "usage.json").unlink()
        report = compare(self.a, self.b)
        for key in ["paid_starts", "unconfirmed_cleanup", "vm_ms", "total_microusd"]:
            self.assertIsNone(report["candidate"][key])
            self.assertIsNone(report["candidate_minus_baseline"][key])

    def test_refuse_mixed_evidence_and_different_workloads(self):
        cases = [
            ("plan", dict(model="different")),
            ("plan", dict(automatic=dict(model="other"))),
            ("plan", dict(capsule=dict(model="other"))),
            ("plan", dict(files=["public.txt"])),
            ("plan", dict(scope=dict(goals=[["private.txt"], ["public.txt"]]))),
            ("plan", dict(goals=["changed", "public task"])),
            ("elapsed", dict(jobs=["a1", "a2"])),
            ("elapsed", dict(batch="a")), ("elapsed", dict(elapsed_ms=100)),
            ("verified", dict(head="other")), ("verified", dict(jobs=["b2"])),
            ("verified", dict(verification=dict(status="passed", script_digest="other"))),
            ("verified", dict(verification=dict(status="pending", script_digest="check"))),
            ("timing-1", dict(timings=dict(schema=1, job="b1", created_ms=90, attempts=[
                dict(generation=2, attempt="a", granted_ms=100, ended_ms=195)]))),
            ("usage", dict(workers=[self.worker, self.worker])),
            ("usage", dict(workers=[dict(self.worker, job="a1")])),
        ]
        for name, fields in cases:
            original = read(self.b / (name + ".json"))
            self.replace(name, **fields)
            with self.subTest(name=name, fields=fields), self.assertRaises(ValueError):
                compare(self.a, self.b)
            save(self.b, name, original)
        with self.assertRaises(ValueError):
            compare(self.a, self.a)

    def test_cli_emits_no_patch_paths_or_goals(self):
        self.replace("verified", patch_digest="different")
        cmd = [sys.executable, "-B", Path(__file__).with_name("fleet_usage.py"),
               "--compare", self.a, self.b]
        result = subprocess.run(cmd, capture_output=True, text=True, check=True)
        self.assertFalse(json.loads(result.stdout)["same_patch"])
        for secret in ["sensitive", "private", "public", "b2"]:
            self.assertNotIn(secret, result.stdout + result.stderr)
        (self.b / "verified.json").write_text('{"private":1,"private":2}')
        result = subprocess.run(cmd, capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 2)
        self.assertNotIn("private", result.stdout + result.stderr)


if __name__ == "__main__":
    unittest.main()
