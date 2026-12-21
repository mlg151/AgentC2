"""Mocked Git/GitHub boundaries for the unified worktree review flow."""
import importlib.util
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import Mock, patch
from helpers.python_sources import exec_sources

root = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("diff_fixtures", Path(__file__).with_name("worktree-diff.py"))
fixtures = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fixtures)
spec = importlib.util.spec_from_file_location("github", root / "electron/github.py")
github = importlib.util.module_from_spec(spec)
spec.loader.exec_module(github)


class ReviewActions(unittest.TestCase):
    def setUp(self):
        self.scope = {"__name__": "review_fixture"}
        exec_sources(self.scope, root / "electron/github.py", root / "electron/worktree-diff.py")
        self.record = {"operationId": "a" * 32, "name": "hq-111111111111", "path": "/fixture/worktree", "repository": "/fixture/repo", "branch": "agentc2/review-fixture"}
        self.scope["diff_unit"] = lambda _payload: self.record
        self.scope["worktree_save"] = Mock()
        self.scope["github_request"] = Mock(return_value={"number": 7, "url": "https://github.com/owner/repo/pull/7", "state": "OPEN", "headRefOid": "c" * 40, "headCommit": "c" * 40, "statusCheckRollup": []})
        self.calls = []
        self.head = "c" * 40
        self.origin = "git@github.com:owner/repo.git"
        self.scope["remote_branch_head"] = Mock(return_value=self.head)
        self.scope["assert_matching_remotes"] = Mock(return_value="owner/repo")
        def git(_record, args, *_positional, **_kwargs):
            self.calls.append(args)
            if args[0] == "diff":
                return b"changes.txt\0"
            if args[0] == "rev-parse":
                return self.head.encode() + b"\n"
            if args[0] == "remote":
                return self.origin.encode() + b"\n"
            return b""
        self.scope["diff_git"] = git

    def request(self, operation, **values):
        return self.scope["review_action"]({**self.record, "operation": operation, **values})

    def test_commit_push_and_pr_use_owned_record_and_mocked_boundaries(self):
        committed = self.request("commit", message="Review fixture changes", headCommit=self.head)
        self.assertEqual(committed["headCommit"], self.head)
        self.assertIn(["commit", "-m", "Review fixture changes"], self.calls)
        pushed = self.request("push", headCommit=self.head)
        self.assertTrue(pushed["pushed"])
        self.assertIn(["push", "--set-upstream", "origin", self.record["branch"]], self.calls)
        opened = self.request("pr", headCommit=self.head, title="Review fixture", body="Reviewed fixture", base="main")
        self.assertEqual(opened["url"], "https://github.com/owner/repo/pull/7")
        self.assertEqual(opened["repo"], "owner/repo", "The drawer needs the repository to record the new PR")
        self.assertEqual(self.scope["github_request"].call_args[0][0]["operation"], "pr_create")
        self.assertEqual(self.scope["worktree_save"].call_count, 1)
        self.assertEqual(self.record["pullRequest"]["repo"], "owner/repo")
        before = len(self.calls)
        with self.assertRaisesRegex(ValueError, "HEAD changed"):
            self.request("push", headCommit="d" * 40)
        self.assertEqual(len(self.calls), before + 1, "A stale HEAD is rejected before any push")

    def test_pr_accepts_normalized_github_origin_forms(self):
        for origin in (
            "https://github.com/owner/repo.git/",
            "git@github.com:owner/repo.git/",
            "ssh://git@github.com/owner/repo.git/",
        ):
            with self.subTest(origin=origin):
                self.origin = origin
                self.scope["github_request"].reset_mock()
                result = self.request("pr", headCommit=self.head, title="Review fixture")
                self.assertEqual(result["repo"], "owner/repo")

    def test_empty_staged_diff_and_invalid_messages_do_not_commit(self):
        self.scope["diff_git"] = lambda _record, args, *_args, **_kwargs: b"" if args[0] == "diff" else b""
        with self.assertRaisesRegex(ValueError, "Stage at least one hunk"):
            self.request("commit", message="No staged changes", headCommit=self.head)
        with self.assertRaisesRegex(ValueError, "commit message"):
            self.request("commit", message="", headCommit=self.head)

    def test_review_actions_require_a_full_matching_reviewed_head(self):
        for operation, values in (("commit", {"message": "Review fixture"}), ("push", {}), ("pr", {"title": "Review fixture"})):
            for head in (None, "", "a" * 39, "a" * 41, "A" * 40):
                with self.subTest(operation=operation, head=head):
                    self.calls.clear()
                    with self.assertRaisesRegex(ValueError, "full reviewed HEAD"):
                        self.request(operation, headCommit=head, **values)
                    self.assertEqual(self.calls, [], "Invalid evidence must not reach Git")
        self.calls.clear()
        with self.assertRaisesRegex(ValueError, "HEAD changed"):
            self.request("commit", message="Review fixture", headCommit="d" * 40)
        self.assertNotIn(["commit", "-m", "Review fixture"], self.calls, "A stale pre-commit HEAD must not commit")
        self.scope["github_request"].assert_not_called()

    def test_push_rejects_remote_divergence(self):
        self.scope["remote_branch_head"].return_value = "d" * 40
        with self.assertRaisesRegex(ValueError, "Published branch changed"):
            self.request("push", headCommit=self.head)

    def test_push_rejects_mismatched_origins_before_mutation(self):
        self.scope["assert_matching_remotes"].side_effect = ValueError("Fetch and push origins must identify the same repository")
        with self.assertRaisesRegex(ValueError, "same repository"):
            self.request("push", headCommit=self.head)
        self.assertNotIn(["push", "--set-upstream", "origin", self.record["branch"]], self.calls)

    def test_pr_rejects_unverified_result_before_saving(self):
        self.scope["github_request"].return_value = {**self.scope["github_request"].return_value, "headRefOid": "d" * 40}
        with self.assertRaisesRegex(ValueError, "Published branch changed"):
            self.request("pr", headCommit=self.head, title="Review fixture")
        self.scope["worktree_save"].assert_not_called()


class GithubPrCreate(unittest.TestCase):
    def setUp(self):
        self.operation_id = "a" * 32
        self.name = "hq-111111111111"
        self.record = {"operationId": self.operation_id, "name": self.name, "path": "/fixture/worktree", "branch": "feature/review", "state": "launched"}
        self.local_head = "a" * 40
        self.remote_head = "a" * 40
        github.diff_unit = Mock(return_value=self.record)

    def payload(self, repository, **overrides):
        self.record["path"] = repository
        github.diff_unit = Mock(return_value=self.record)
        return {"repo": "owner/repo", "operation": "pr_create", "repository": repository, "branch": self.record["branch"], "base": "", "title": "Review fixture", "body": "Reviewed", "headCommit": "a" * 40, "name": self.name, "operationId": self.operation_id, **overrides}

    def reply(self, args, **_kwargs):
        if args[0] == "git" and "get-url" in args:
            return subprocess.CompletedProcess(args, 0, "git@github.com:owner/repo.git\n", "")
        if args[0] == "git" and "rev-parse" in args:
            return subprocess.CompletedProcess(args, 0, self.local_head + "\n" + self.local_head + "\n", "")
        if args[1:3] == ["api", "repos/owner/repo"]:
            return subprocess.CompletedProcess(args, 0, json.dumps({"default_branch": "main"}), "")
        if args[1:3] == ["pr", "create"]:
            return subprocess.CompletedProcess(args, 0, json.dumps({"number": 7, "url": "https://github.com/owner/repo/pull/7"}), "")
        if args[1:3] == ["pr", "view"]:
            value = {"number": 7, "url": "https://github.com/owner/repo/pull/7", "state": "OPEN", "isDraft": False, "headRefOid": self.remote_head, "headRefName": "feature/review", "baseRefName": "main", "statusCheckRollup": []}
            return subprocess.CompletedProcess(args, 0, json.dumps(value), "")
        raise AssertionError(args)

    @patch.object(github.subprocess, "run")
    def test_pr_create_validates_origin_and_uses_argv(self, run):
        calls = []
        def execute(args, **_kwargs):
            calls.append(args)
            if args[0] == "git" and "get-url" in args:
                url = "git@github.com:owner/repo" if "--push" in args else "https://github.com/owner/repo.git/"
                return subprocess.CompletedProcess(args, 0, url + "\n", "")
            if args[0] == "git" and "rev-parse" in args:
                return subprocess.CompletedProcess(args, 0, "a" * 40 + "\n" + "a" * 40 + "\n", "")
            if args[0] == "git":
                return subprocess.CompletedProcess(args, 0, "", "")
            if args[1:3] == ["api", "repos/owner/repo"]:
                return subprocess.CompletedProcess(args, 0, json.dumps({"default_branch": "main"}), "")
            if args[1:3] == ["pr", "create"]:
                return subprocess.CompletedProcess(args, 0, json.dumps({"number": 7, "url": "https://github.com/owner/repo/pull/7"}), "")
            if args[1:3] == ["pr", "view"]:
                return subprocess.CompletedProcess(args, 0, json.dumps({"number": 7, "url": "https://github.com/owner/repo/pull/7", "state": "OPEN", "isDraft": False, "headRefOid": "a" * 40, "headRefName": "feature/review", "baseRefName": "main", "statusCheckRollup": []}), "")
            raise AssertionError(args)
        run.side_effect = execute
        with tempfile.TemporaryDirectory() as repository, patch.object(github, "remote_branch_head", side_effect=["a" * 40, "a" * 40]):
            result = github.github_request(self.payload(repository))
        self.assertEqual(result["url"], "https://github.com/owner/repo/pull/7")
        self.assertEqual(result["repo"], "owner/repo")
        self.assertEqual(result["headRefOid"], "a" * 40)
        self.assertEqual(result["headCommit"], "a" * 40)
        create = next(args for args in calls if args[1:3] == ["pr", "create"])
        self.assertIn("main", create)
        self.assertIn("feature/review", create)
        self.assertNotIn("shell", create)

    @patch.object(github.subprocess, "run")
    def test_pr_create_rejects_wrong_origin_before_gh_mutation(self, run):
        run.return_value = subprocess.CompletedProcess([], 0, "git@github.com:other/project.git\n", "")
        with tempfile.TemporaryDirectory() as repository:
            with self.assertRaisesRegex(ValueError, "origin"):
                github.github_request(self.payload(repository))
        self.assertFalse(any(call.args[0][1:3] == ["pr", "create"] for call in run.call_args_list))

    @patch.object(github.subprocess, "run")
    def test_pr_create_rejects_mismatched_push_repository_before_mutation(self, run):
        def execute(args, **_kwargs):
            if args[0] == "git" and "get-url" in args:
                url = "git@github.com:other/project.git" if "--push" in args else "https://github.com/owner/repo.git"
                return subprocess.CompletedProcess(args, 0, url + "\n", "")
            raise AssertionError(args)
        run.side_effect = execute
        with tempfile.TemporaryDirectory() as repository:
            with self.assertRaisesRegex(ValueError, "same repository"):
                github.github_request(self.payload(repository))
        self.assertEqual(len(run.call_args_list), 2)
        self.assertFalse(any(call.args[0][1:3] == ["pr", "create"] for call in run.call_args_list))
        self.assertFalse(any("ls-remote" in call.args[0] for call in run.call_args_list))

    @patch.object(github.subprocess, "run")
    def test_pr_create_rejects_an_unreviewed_head_before_gh_mutation(self, run):
        def execute(args, **_kwargs):
            if args[0] == "git" and "get-url" in args:
                return subprocess.CompletedProcess(args, 0, "git@github.com:owner/repo.git\n", "")
            if args[0] == "git" and "rev-parse" in args:
                return subprocess.CompletedProcess(args, 0, "b" * 40 + "\n" + "b" * 40 + "\n", "")
            raise AssertionError(args)
        run.side_effect = execute
        with tempfile.TemporaryDirectory() as repository:
            with self.assertRaisesRegex(ValueError, "checkout and pull request head"):
                github.github_request(self.payload(repository))
        self.assertFalse(any(call.args[0][1:3] == ["pr", "create"] for call in run.call_args_list))

    @patch.object(github.subprocess, "run")
    def test_pr_create_rejects_missing_or_forged_ownership(self, run):
        with tempfile.TemporaryDirectory() as repository:
            valid = self.payload(repository)
            missing = {**valid}
            missing.pop("name")
            missing.pop("operationId")
            with self.assertRaisesRegex(ValueError, "managed worktree identity"):
                github.github_request(missing)
            github.diff_unit.side_effect = ValueError("no owned worktree")
            with self.assertRaisesRegex(ValueError, "no owned worktree"):
                github.github_request(valid)
        run.assert_not_called()

    @patch.object(github.subprocess, "run")
    def test_pr_create_rejects_remote_divergence_before_mutation(self, run):
        self.remote_head = "b" * 40
        run.side_effect = self.reply
        with tempfile.TemporaryDirectory() as repository, patch.object(github, "remote_branch_head", return_value="b" * 40):
            with self.assertRaisesRegex(ValueError, "Published branch does not match"):
                github.github_request(self.payload(repository))
        self.assertFalse(any(call.args[0][1:3] == ["pr", "create"] for call in run.call_args_list))

    @patch.object(github.subprocess, "run")
    def test_pr_create_rejects_concurrent_remote_change_after_mutation(self, run):
        self.remote_head = "b" * 40
        run.side_effect = self.reply
        with tempfile.TemporaryDirectory() as repository, patch.object(github, "remote_branch_head", side_effect=["a" * 40, "b" * 40]):
            with self.assertRaisesRegex(ValueError, "changed"):
                github.github_request(self.payload(repository))
        self.assertTrue(any(call.args[0][1:3] == ["pr", "create"] for call in run.call_args_list), run.call_args_list)

    @patch.object(github.subprocess, "run")
    def test_remote_branch_head_reads_the_exact_published_ref(self, run):
        ref = "refs/heads/feature/review"
        run.side_effect = [
            subprocess.CompletedProcess([], 0, "/push/fixture.git\n", ""),
            subprocess.CompletedProcess([], 0, "a" * 40 + "\t" + ref + "\n", ""),
        ]
        self.assertEqual(github.remote_branch_head("/fixture", "feature/review"), "a" * 40)
        self.assertEqual(run.call_args_list[0].args[0][-4:], ["remote", "get-url", "--push", "origin"])
        self.assertEqual(run.call_args_list[1].args[0][-2:], ["/push/fixture.git", ref])
        run.side_effect = [
            subprocess.CompletedProcess([], 0, "/push/fixture.git\n", ""),
            subprocess.CompletedProcess([], 0, "", ""),
        ]
        with self.assertRaisesRegex(ValueError, "missing or ambiguous"):
            github.remote_branch_head("/fixture", "feature/review")
        run.side_effect = [subprocess.CompletedProcess([], 0, "/one.git\n/two.git\n", "")]
        with self.assertRaisesRegex(ValueError, "unique push destination"):
            github.remote_branch_head("/fixture", "feature/review")

    def test_remote_branch_head_uses_the_configured_pushurl(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            work, fetch, push = root / "work", root / "fetch.git", root / "push.git"
            subprocess.run(["git", "init", "-q", str(work)], check=True, capture_output=True)
            for repository in (fetch, push):
                subprocess.run(["git", "init", "--bare", "-q", str(repository)], check=True, capture_output=True)
            def git(*args):
                return subprocess.check_output(["git", "-C", str(work), *args], text=True).strip()
            git("config", "user.name", "Fixture")
            git("config", "user.email", "fixture@example.invalid")
            (work / "file.txt").write_text("base\n")
            git("add", "file.txt")
            git("commit", "-qm", "Base")
            base = git("rev-parse", "HEAD")
            git("remote", "add", "origin", str(fetch))
            git("push", "-q", "origin", "HEAD:refs/heads/feature/review")
            (work / "file.txt").write_text("head\n")
            git("add", "file.txt")
            git("commit", "-qm", "Head")
            head = git("rev-parse", "HEAD")
            git("remote", "set-url", "--push", "origin", str(push))
            git("push", "-q", "origin", "HEAD:refs/heads/feature/review")
            self.assertNotEqual(base, head)
            self.assertEqual(github.remote_branch_head(str(work), "feature/review"), head)
            fetch_head = git("ls-remote", "origin", "refs/heads/feature/review").split()[0]
            self.assertEqual(fetch_head, base)


if __name__ == "__main__":
    unittest.main()
