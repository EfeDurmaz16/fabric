"""Offline checks for the Docker proof's event accounting."""

import json
import unittest
from unittest.mock import patch

from prove import submit, summarize, wait


PINNED = list(range(10)) * 10


def history():
    jobs = [str(i) for i in range(100)]
    events = []
    for i, job in enumerate(jobs):
        for offset, kind in enumerate(("command_accepted", "attempt_granted",
                                       "attempt_observed", "attempt_observed")):
            seq = (i // 10) * 40 + offset * 10 + i % 10
            events.append(dict(type="event", kind=kind, seq=seq, job=job, at_ms=seq))
    return events, jobs


class Proof(unittest.TestCase):
    def test_sequence_order_and_quantiles(self):
        events, jobs = history()
        report = summarize(list(reversed(events)), jobs, PINNED, False)
        self.assertEqual(report["peak_reserved_runners"], 10)
        self.assertEqual(report["completion_ms_p50_p95_p99"], [30, 30, 30])
        self.assertEqual(report["reserved_ms"], 2000)

    def test_automatic_slot_overlap_uses_observed_grants(self):
        events, jobs = history()
        lanes = PINNED.copy()
        lanes[1] = 0
        with self.assertRaisesRegex(ValueError, "overlapping"):
            summarize(events, jobs, lanes, True)

    @patch("prove.docker")
    @patch("prove.cli")
    def test_automatic_manifest_has_no_pins(self, cli, docker):
        cli.side_effect = [json.dumps({"snapshot": {"snapshot": "base"}}),
                           json.dumps({"jobs": list(range(100)), "base": "base"})]
        submit("authority", [("node", "runner")], "nonce", True)
        self.assertNotIn("runners", docker.call_args.kwargs["data"])

    @patch("prove.cli")
    def test_reject_authority(self, cli):
        cli.return_value = ('{"jobs":[{"job":"j","attempts":[{"status":"succeeded",'
                            '"assigned_runner":"authority","initial_checkpoint":"base"}]}]}')
        with self.assertRaisesRegex(ValueError, "incorrect runner"):
            wait("authority", {"jobs": ["j"], "base": "base"}, [("n", "worker")], True)

    def test_distribution_counts_idle_nodes(self):
        jobs = [str(i) for i in range(100)]
        lanes = [i % 2 for i in range(100)]
        events, _ = history()
        for i, row in enumerate(events):
            job, offset = divmod(i, 4)
            row["seq"] = row["at_ms"] = job // 2 * 8 + offset * 2 + job % 2
        report = summarize(events, jobs, lanes, True)
        self.assertEqual(report["jobs_per_runner"], [50, 50] + [0] * 8)
        self.assertEqual(report["jain_job_count"], 0.2)

    def test_extra_observation(self):
        events, jobs = history()
        with self.assertRaisesRegex(ValueError, "observation count"):
            summarize(events + [events[2]], jobs, PINNED, False)

    def test_slot_overlap(self):
        events, jobs = history()
        events[3].update(seq=51, at_ms=51)
        with self.assertRaisesRegex(ValueError, "overlapping"):
            summarize(events, jobs, PINNED, False)


if __name__ == "__main__":
    unittest.main()
