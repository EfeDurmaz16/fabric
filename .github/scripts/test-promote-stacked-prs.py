import runpy
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("promote-stacked-prs.py")
controller = runpy.run_path(str(SCRIPT), run_name="__stack_promotion_test__")
# run_path returns a copy. Use the globals shared by the loaded functions.
env = controller["promote"].__globals__


class PromotionTest(unittest.TestCase):
    def test_parent_approved_head_can_differ_from_merged_head(self):
        layer = controller["LAYERS"][0]
        original_parent = controller["APPROVED_HEADS"][layer.parent]
        child = {"state": "open", "head": {"sha": layer.head, "repo": {"full_name": controller["REPO"]}},
                 "base": {"ref": "parent"}, "node_id": "child", "draft": True}
        parent = {"number": layer.parent, "merged": True, "merge_commit_sha": "merged",
                  "head": {"ref": "parent", "sha": "updated-parent"}, "base": {"ref": "main"}}
        allowed = {("merged", "main-tip"), ("updated-parent", "main-tip"),
                   (original_parent, layer.head)}
        patches = []
        original = env.copy()
        try:
            def pull(number, *args):
                if number == layer.parent:
                    return parent
                if args:
                    patches.append(args)
                    return {**child, "base": {"ref": "main"}}
                return child

            env.update(pull=pull, review=lambda _: (True, False), refresh=lambda _: "main-tip",
                       git=lambda *args: layer.head, ancestor=lambda a, b: (a, b) in allowed,
                       clean_merge=lambda *args: "tree")
            def stop_at_update(*args):
                raise RuntimeError("would update branch")
            env["api"] = stop_at_update
            with self.assertRaisesRegex(RuntimeError, "would update branch"):
                controller["promote"](layer)
            self.assertEqual(patches, [("--method", "PATCH", "-f", "base=main")])
        finally:
            env.update(original)

    def test_integration_commit_must_contain_the_clean_merge_tree(self):
        with tempfile.TemporaryDirectory() as tmp:
            def git(*args):
                return subprocess.check_output(["git", "-C", tmp, *args], text=True).strip()

            git("init", "-q")
            git("config", "user.email", "test@example.invalid")
            git("config", "user.name", "Test")
            git("commit", "-q", "--allow-empty", "-m", "base")
            git("branch", "trunk")
            Path(tmp, "child").write_text("approved")
            git("add", "child")
            git("commit", "-qm", "child")
            head = git("rev-parse", "HEAD")
            git("switch", "-q", "trunk")
            Path(tmp, "main").write_text("latest")
            git("add", "main")
            git("commit", "-qm", "main")
            tip = git("rev-parse", "HEAD")
            git("switch", "--detach", "-q", head)
            git("merge", "-qm", "integrate", tip)
            candidate = git("rev-parse", "HEAD")
            wrong_tree = git("rev-parse", f"{head}^{{tree}}")
            wrong = git("commit-tree", wrong_tree, "-p", head, "-p", tip, "-m", "different tree")
            original = env.copy()
            try:
                env.update(git=git,
                           ancestor=lambda left, right: left == right,
                           clean_merge=lambda left, right: git("merge-tree", "--write-tree", left, right))
                self.assertTrue(controller["authorized_update"](head, candidate, tip))
                self.assertFalse(controller["authorized_update"](head, wrong, tip))
            finally:
                env.update(original)


if __name__ == "__main__":
    unittest.main()
