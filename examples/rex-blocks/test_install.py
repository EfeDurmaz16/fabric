"""Installer regressions without a Mac, network or credentials."""

import json
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import install


class Installer(unittest.TestCase):
    def test_reopen_preserves_custom_plan_or_submitted_batch(self):
        for planned in (True, False):
            state = {"ok": True, "batch": "selected", "goals": ["My change"]}
            if planned:
                state["planned"] = True
            with patch.object(install, "run", return_value=json.dumps(state)) as run:
                self.assertEqual(install.sample_plan("dirty"), (state, False))
                run.assert_called_once_with(install.CLI, "jobs", cwd="dirty")

    def test_first_open_only_previews_goals(self):
        plan = {"ok": True, "batch": "new", "submitted": False}
        with patch.object(
            install,
            "run",
            side_effect=[json.dumps({"ok": True, "planned": False}), json.dumps(plan)],
        ) as run:
            self.assertEqual(install.sample_plan("demo"), (plan, True))
            self.assertEqual(
                [call.args[1] for call in run.call_args_list], ["jobs", "plan"]
            )

    def test_old_binary_must_not_bypass_batch_approval(self):
        with patch.object(install, "run", return_value="--no-restart --no-merge"):
            self.assertFalse(install.compatible("fabric"))
        with patch.object(
            install, "run", return_value="--no-restart --no-merge --expect-batch"
        ):
            self.assertTrue(install.compatible("fabric"))

    def test_corrupt_archive_rejected_before_extraction(self):
        with tempfile.TemporaryDirectory() as folder:
            archive = Path(folder) / "fleet.zip"
            archive.write_bytes(b"corrupt")
            with self.assertRaisesRegex(ValueError, "SHA256 mismatch"):
                install.verify(archive, install.PAIRS["arm64"][2])

    def test_existing_file_and_unrelated_link_are_not_replaced(self):
        with tempfile.TemporaryDirectory() as folder:
            dest = Path(folder) / "fabric-rex"
            target = Path(folder) / "target"
            dest.write_text("mine")
            with self.assertRaises(FileExistsError):
                install.link(dest, target)
            self.assertEqual(dest.read_text(), "mine")
            dest.unlink()
            install.link(dest, target)
            install.link(dest, target)
            with self.assertRaises(FileExistsError):
                install.link(dest, Path(folder) / "other")
            self.assertEqual(dest.readlink(), target)

    def test_matching_host_reused_and_other_endpoints_refused(self):
        host = {
            "label": "FABRIC",
            "endpoints": ["unix://" + str(install.ROOT / "rex.sock")],
        }
        with patch.object(install, "run") as run:
            run.return_value = json.dumps({"hosts": [{"host": host}]})
            install.connect()
            host["endpoints"].append("other")
            run.return_value = json.dumps({"hosts": [{"host": host}]})
            with self.assertRaisesRegex(ValueError, "different Rex host"):
                install.connect()
            self.assertEqual(run.call_count, 2)


if __name__ == "__main__":
    unittest.main()
