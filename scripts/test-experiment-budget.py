import concurrent.futures
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


class ExperimentBudget(unittest.TestCase):
    def test_race_release_and_submit_replay(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cli = root / "fabric"
            cli.write_text('#!/bin/sh\nprintf "%s\\n" "$@"\n')
            cli.chmod(0o755)
            env = dict(os.environ, PATH=directory + os.pathsep + os.environ["PATH"])
            base = [sys.executable, str(Path(__file__).with_name("experiment-budget.py")),
                    "--ledger", str(root / "ledger"), "--pool", "p"]

            def run(*args):
                return subprocess.run([*base, *args], env=env, capture_output=True, text=True)

            def reserve(operation):
                return run("reserve", "--operation", operation, "--repo", directory,
                           "--goal", "test", "--harness", "codex").returncode

            self.assertEqual(run("init", "--limit", "1").returncode, 0)
            with concurrent.futures.ThreadPoolExecutor(2) as executor:
                results = list(executor.map(reserve, ["a", "b"]))
            self.assertEqual(sorted(results), [0, 1])
            winner = ["a", "b"][results.index(0)]
            for _ in range(2):
                self.assertEqual(run("release", "--operation", winner).returncode, 0)
            self.assertNotEqual(run("submit", "--operation", winner).returncode, 0)
            self.assertEqual(reserve("c"), 0)
            first = run("submit", "--operation", "c")
            self.assertEqual(first.returncode, 0, first.stderr)
            self.assertIn("managed\ncreate\n", first.stdout)
            self.assertIn("--operation-key\nexperiment-", first.stdout)
            self.assertEqual(run("submit", "--operation", "c").stdout, first.stdout)
            self.assertNotEqual(run("release", "--operation", "c").returncode, 0)
            self.assertNotEqual(reserve("d"), 0)


if __name__ == "__main__":
    unittest.main()
