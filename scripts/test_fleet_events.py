import io
import json
from pathlib import Path
import subprocess
import sys
import unittest

from fleet_events import MAX_LINE, MAX_U64, milestone


JOB = "0123456789ABCDEFGHJKMNPQRS"
ATTEMPT = "7123456789ABCDEFGHJKMNPQRS"
TOKEN = (JOB, ATTEMPT, "2")
EVENT = (
    "2026-12-15T00:01:02.123456Z  INFO fabricd::runner::activity: managed first activity "
    f"job={JOB} attempt={ATTEMPT} generation=2 activity=ToolStarted launch_elapsed_ms=16\n"
).encode("ascii")


class FleetEventsTest(unittest.TestCase):
    def test_only_exact_grant_and_fixed_schema(self):
        for line in [
            b"PRIVATE" + EVENT, EVENT[:-1], EVENT[:-1] + b" PRIVATE\n",
            EVENT.replace(b"generation=2", b"generation=1"),
            EVENT.replace(JOB.encode(), ATTEMPT.encode()),
            EVENT.replace(ATTEMPT.encode(), JOB.encode()),
            EVENT.replace(b"ToolStarted", b"PRIVATE"),
            EVENT.replace(b"_ms=16", b"_ms=-4"),
            EVENT.replace(b"_ms=16", f"_ms={MAX_U64+1}".encode()),
            b"\x00" * (MAX_LINE + 1) + EVENT,
        ]:
            self.assertIsNone(milestone(io.BytesIO(line), *TOKEN))

    def test_oversized_lines_drain_and_first_matching_event_wins(self):
        for kind, expected in [(b"ToolStarted", "tool_started"), (b"ToolCompleted", "tool_completed"),
                               (b"AgentMessage", "agent_message")]:
            data = b"\xff" * (MAX_LINE * 3) + EVENT + EVENT.replace(b"ToolStarted", kind) + EVENT
            result = milestone(io.BytesIO(data), *TOKEN)
            self.assertEqual(result, dict(job=JOB, attempt=ATTEMPT, generation=2,
                                         kind=expected, launch_elapsed_ms=16))

    def test_rejects_invalid_selectors_before_reading(self):
        for token in [(JOB, ".*", "2"), (JOB.lower(), ATTEMPT, "1"), (JOB, ATTEMPT, "0"),
                      (JOB, ATTEMPT, "02"), (JOB, ATTEMPT, str(MAX_U64 + 1))]:
            with self.assertRaises(ValueError):
                milestone(None, *token)

    def test_cli_exits_before_eof_and_does_not_echo_noise(self):
        cmd = [sys.executable, str(Path(__file__).with_name("fleet_events.py")), *TOKEN]
        with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE) as process:
            try:
                process.stdin.write(b"PRIVATE\n" + EVENT)
                process.stdin.flush()
                self.assertEqual(process.wait(timeout=5), 0)
                self.assertEqual(process.stderr.read(), b"")
                self.assertEqual(json.load(process.stdout)["kind"], "tool_started")
            finally:
                if process.poll() is None:
                    process.kill()


if __name__ == "__main__":
    unittest.main()
