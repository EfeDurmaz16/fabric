import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

from fleet_usage import read, reconcile


class UsageTest(unittest.TestCase):
    def setUp(self):
        self.attempts = [
            dict(attempt="a", generation=1, granted_ms=10, first_running_ms=12, ended_ms=50),
            dict(attempt="b", generation=2, granted_ms=52, first_running_ms=53, ended_ms=80),
        ]
        self.docs = [dict(timings=dict(schema=1, job="j", attempts=self.attempts))]
        self.rows = [
            dict(job="j", attempt="b", generation=2, provider_microusd=6, cpu_ms=36,
                 cleanup="confirmed", model_microusd=3, idle_ms=0),
            dict(job="j", attempt="a", generation=1, provider_microusd=4, cpu_ms=5,
                 cleanup="failed", model_microusd=0, idle_ms=4),
        ]
        self.export = dict(schema=1, rows=self.rows, provider_bill_microusd=10)

    def test_retries_included_and_provider_bill_excludes_model(self):
        report = reconcile(self.docs, self.export)
        a, b = report["attempts"]
        self.assertEqual((a["grant_to_end_ms"], b["running_to_end_ms"]), (40, 27))
        self.assertEqual((a["cleanup"], b["idle_ms"]), ("failed", 0))
        self.assertEqual(report["totals"]["cpu_ms"], 41)
        self.assertEqual(report["totals"]["total_microusd"], 13)
        self.assertEqual(report["provider_bill_minus_rows_microusd"], 0)

    def test_job_costs_include_retries_and_keep_unknowns_local(self):
        self.docs.append(dict(timings=dict(schema=1, job="k", attempts=[
            dict(attempt="c", generation=1)])))
        self.rows.append(dict(job="k", attempt="c", generation=1, provider_microusd=2))
        report = reconcile(self.docs, self.export)
        self.assertEqual([a["total_microusd"] for a in report["attempts"]], [4, 9, None])
        first, second = report["job_totals"]
        self.assertEqual((first["job"], first["attempts"], first["priced_attempts"]),
                         ("j", 2, 2))
        self.assertEqual((first["total_microusd"], first["retry_microusd"]), (13, 9))
        self.assertEqual((second["priced_attempts"], second["retry_microusd"]), (0, 0))
        self.assertIsNone(second["total_microusd"])
        self.assertIsNone(report["totals"]["total_microusd"])
        self.assertEqual(report["totals"]["provider_microusd"], 12)
        self.assertEqual(report["totals"]["retry_microusd"], 9)
        self.assertEqual(report["provider_bill_minus_rows_microusd"], -2)

    def test_missing_retry_and_filtered_generation(self):
        self.rows.pop(0)
        report = reconcile(self.docs, self.export)
        self.assertIsNone(report["job_totals"][0]["retry_microusd"])
        self.assertIsNone(report["totals"]["retry_microusd"])
        self.attempts.pop(0)
        with self.assertRaisesRegex(ValueError, "unfiltered"):
            reconcile(self.docs)

    def test_partial_unknowns_and_clock_steps(self):
        self.rows.pop()
        self.attempts[0]["ended_ms"] = 1
        self.attempts[1]["ended_ms"] = None
        self.attempts[0]["goal"] = "private"
        report = reconcile(self.docs, self.export)
        self.assertNotIn("private", json.dumps(report))
        self.assertFalse(report["attempts"][0]["metered"])
        self.assertTrue(all(row["grant_to_end_ms"] is None for row in report["attempts"]))
        self.assertIsNone(report["totals"]["total_microusd"])
        self.assertIsNone(report["provider_bill_minus_rows_microusd"])

    def test_no_grants_or_no_meters(self):
        self.assertIsNone(reconcile(self.docs)["totals"]["idle_ms"])
        self.attempts.clear()
        report = reconcile(self.docs)
        self.assertIsNone(report["totals"]["provider_microusd"])
        self.assertIsNone(report["job_totals"][0]["retry_microusd"])

    def test_wrong_scope_or_invalid_counter(self):
        for change in (dict(generation=1), dict(job="other"), dict(attempt="a"),
                       dict(cpu_ms=True), dict(input_tokens=-1), dict(cleanup="ok"),
                       dict(extra=1), dict(transfer_in_bytes=1.5), dict(served_model=" ")):
            with self.subTest(change=change), self.assertRaises(ValueError):
                reconcile(self.docs, dict(schema=1, rows=[dict(self.rows[0], **change)]))

    def test_duplicate_records_rejected(self):
        with self.assertRaises(ValueError):
            reconcile(self.docs * 2, self.export)
        with self.assertRaises(ValueError):
            reconcile(self.docs, dict(schema=1, rows=self.rows * 2))
        self.attempts[1]["attempt"] = "a"
        with self.assertRaises(ValueError):
            reconcile(self.docs)

    def test_repeated_json_key_rejected(self):
        with tempfile.TemporaryDirectory() as work:
            usage = Path(work, "usage.json")
            usage.write_text('{"schema": 1, "rows": [{"job": "j", "attempt": "a", '
                             '"generation": 1, "provider_microusd": 4, "provider_microusd": 9}]}')
            with self.assertRaises(ValueError):
                read(usage)

    def test_cli_bill_check(self):
        with tempfile.TemporaryDirectory() as work:
            timing = Path(work, "timing.json")
            usage = Path(work, "usage.json")
            timing.write_text(json.dumps(self.docs[0]))
            for bill, status, delta in [(10, 0, 0), (9, 1, -1), (None, 1, None)]:
                self.export["provider_bill_microusd"] = bill
                usage.write_text(json.dumps(self.export))
                result = subprocess.run(
                    [sys.executable, Path(__file__).with_name("fleet_usage.py"),
                     timing, "--usage", usage, "--check-bill"],
                    capture_output=True, text=True, check=False)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual(json.loads(result.stdout)["provider_bill_minus_rows_microusd"],
                                 delta)
