"""Disposable Git-ref checkpoint and rollback regression checks."""

from pathlib import Path
import subprocess
import unittest

import worktrees
from helpers.python_sources import exec_sources


class WorktreeCheckpoints(unittest.TestCase):
    payload = worktrees.Worktrees.payload

    def setUp(self):
        worktrees.Worktrees.setUp(self)
        source = Path(__file__).resolve().parents[1] / "electron"
        exec_sources(self.scope, source / "worktree-checkpoints.py")
        self.record = self.scope["worktree_launch"](self.payload(41))["worktree"]
        self.worktree = Path(self.record["path"])
        self.request = {"operationId": self.record["operationId"], "name": self.record["name"]}

    def tree_git(self, *args):
        return subprocess.check_output(["git", "-C", str(self.worktree), *args], text=True).strip()

    def test_checkpoint_preserves_files_index_and_timeline(self):
        (self.worktree / "README.md").write_text("fixture\ncheckpoint\n")
        (self.worktree / "staged.txt").write_text("staged work\n")
        self.tree_git("add", "staged.txt")
        (self.worktree / "untracked.txt").write_text("untracked work\n")
        before = self.tree_git("status", "--porcelain")
        created = self.scope["checkpoint_create"]({**self.request, "summary": "Before agent turn"})
        self.assertEqual(self.tree_git("status", "--porcelain"), before)
        listed = self.scope["checkpoint_list"](self.request)
        self.assertEqual(listed[0]["id"], created["id"])
        self.assertEqual(listed[0]["summary"], "Before agent turn")
        self.assertTrue(listed[0]["createdAt"].endswith("Z"))
        (self.worktree / "README.md").write_text("later work\n")
        (self.worktree / "untracked.txt").write_text("later untracked\n")
        (self.worktree / "later.txt").write_text("discard after safety copy\n")
        restored = self.scope["checkpoint_restore"]({**self.request, "checkpointId": created["id"]})
        self.assertEqual(restored["restored"], created["id"])
        self.assertEqual((self.worktree / "README.md").read_text(), "fixture\ncheckpoint\n")
        self.assertEqual((self.worktree / "untracked.txt").read_text(), "untracked work\n")
        self.assertFalse((self.worktree / "later.txt").exists())
        self.assertEqual(self.tree_git("status", "--porcelain"), before)
        self.assertTrue(any(item["summary"].startswith("Before restore ") for item in self.scope["checkpoint_list"](self.request)))

    def test_restore_rejects_invalid_and_recovers_failures(self):
        (self.worktree / "README.md").write_text("checkpoint\n")
        created = self.scope["checkpoint_create"](self.request)
        with self.assertRaisesRegex(ValueError, "Invalid checkpoint ID"):
            self.scope["checkpoint_restore"]({**self.request, "checkpointId": "bad"})
        (self.worktree / "README.md").write_text("later work\n")
        original_git = self.scope["checkpoint_git"]
        failed = False
        def flaky_git(record, args, env=None):
            nonlocal failed
            if args[0] == "clean" and not failed:
                failed = True
                raise ValueError("fixture clean failure")
            return original_git(record, args, env)
        self.scope["checkpoint_git"] = flaky_git
        with self.assertRaisesRegex(ValueError, "safety checkpoint"):
            self.scope["checkpoint_restore"]({**self.request, "checkpointId": created["id"]})
        self.assertEqual((self.worktree / "README.md").read_text(), "later work\n")
        self.assertTrue(any(item["summary"].startswith("Before restore ") for item in self.scope["checkpoint_list"](self.request)))


if __name__ == "__main__":
    unittest.main()
