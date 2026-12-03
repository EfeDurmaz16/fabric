import sqlite3
import tempfile
import unittest
from pathlib import Path

from reconcile_pool import reconcile


class PoolTest(unittest.TestCase):
    def test_lost_worker_occupies_slot_until_confirmed_absent(self):
        snapshot = dict(pool="team/linux", revision=1, min_warm=0, maximum=1,
                        budget_units=1, worker_cost_units=1, idle_grace_seconds=0,
                        labels={}, workers={}, verified_absent=[], queued={"job": {}})
        with sqlite3.connect(":memory:") as db:
            first, = reconcile(db, snapshot)
            key = first["key"]
            snapshot.update(revision=2, workers={key: {"state": "busy"}})
            self.assertEqual(reconcile(db, snapshot), [])
            snapshot.update(revision=3, workers={})
            self.assertEqual(reconcile(db, snapshot), [])
            snapshot.update(revision=4, workers={key: {"state": "unknown"}})
            self.assertEqual(reconcile(db, snapshot), [])
            snapshot.update(revision=5, workers={}, verified_absent=[key])
            replacement, = reconcile(db, snapshot)
            self.assertNotEqual(replacement["key"], key)

    def test_replace_terminal_create_that_never_enrolled(self):
        snapshot = dict(pool="team/linux", revision=1, min_warm=1, maximum=1,
                        budget_units=1, worker_cost_units=1, idle_grace_seconds=0,
                        labels={}, workers={}, verified_absent=[], queued={})
        with sqlite3.connect(":memory:") as db:
            first, = reconcile(db, snapshot)
            snapshot.update(revision=2, verified_absent=[first["key"]])
            replacement, = reconcile(db, snapshot)
            self.assertEqual(replacement["action"], "sandbox.create")
            self.assertNotEqual(replacement["key"], first["key"])
            self.assertEqual(reconcile(db, snapshot), [replacement])

    def test_reserve_restart_enroll_and_drain(self):
        snapshot = dict(pool="team/linux", revision=1, min_warm=0, maximum=4,
                        budget_units=3, worker_cost_units=2, idle_grace_seconds=30,
                        labels={"network": "public"}, workers={}, verified_absent=[],
                        queued={"a": {}, "b": {}, "c": {"network": "private"}})
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "pool.db"

            def run():
                db = sqlite3.connect(path)
                try:
                    return reconcile(db, snapshot)
                finally:
                    db.close()

            first, = run()
            self.assertEqual(first["action"], "sandbox.create")
            self.assertEqual(run(), [first])
            snapshot.update(revision=2, queued={"c": {"network": "private"}})
            self.assertEqual(run(), [first])
            worker = first["key"]
            snapshot.update(revision=3, workers={worker: {"state": "busy"}})
            self.assertEqual(run(), [])
            snapshot.update(revision=4, workers={worker: {"state": "idle", "idle_seconds": 5}})
            self.assertEqual(run(), [])
            snapshot["revision"] = 5
            snapshot["workers"][worker]["idle_seconds"] = 31
            drain, = run()
            self.assertEqual((drain["action"], drain["worker"]), ("drain", worker))
            snapshot.update(revision=6, workers={worker: {"state": "busy"}})
            self.assertEqual(run(), [])
            snapshot.update(revision=7, min_warm=1, workers={})
            self.assertEqual(run(), [drain])
            snapshot.update(revision=8, verified_absent=[worker])
            replacement, = run()
            self.assertNotEqual(replacement["key"], first["key"])
            snapshot["revision"] = 6
            with self.assertRaises(ValueError):
                run()


if __name__ == "__main__":
    unittest.main()
