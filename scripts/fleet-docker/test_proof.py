"""Offline checks for the Docker proof's event accounting."""

import unittest

from prove import summarize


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
        report = summarize(list(reversed(events)), jobs)
        self.assertEqual(report["peak_reserved_runners"], 10)
        self.assertEqual(report["completion_ms_p50_p95_p99"], [30, 30, 30])
        self.assertEqual(report["reserved_ms"], 2000)

    def test_extra_observation(self):
        events, jobs = history()
        with self.assertRaisesRegex(ValueError, "observation count"):
            summarize(events + [events[2]], jobs)

    def test_slot_overlap(self):
        events, jobs = history()
        events[3].update(seq=51, at_ms=51)
        with self.assertRaisesRegex(ValueError, "overlapping"):
            summarize(events, jobs)


if __name__ == "__main__":
    unittest.main()
