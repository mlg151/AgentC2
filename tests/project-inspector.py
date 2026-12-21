"""Disposable project inspector security and round-trip tests."""
import json
from pathlib import Path
import stat
import tempfile
import threading
import unittest

from helpers.python_sources import exec_sources

ROOT = Path(__file__).resolve().parents[1]
scope = {"__name__": "agentc2_project_inspector_test"}
# The production helper concatenates fragments before remote.py; keep that order.
exec_sources(scope, ROOT / "electron" / "project_inspector.py")
exec_sources(scope, ROOT / "electron" / "remote.py")


class ProjectInspector(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(prefix="agentc2-project-inspector-")
        self.addCleanup(temporary.cleanup)
        self.home = Path(temporary.name)
        self.repo = self.home / "project"
        self.repo.mkdir()
        scope["HOME"] = self.home

    def inspect(self, path=None, project=None):
        payload = {"project": str(project or self.repo)}
        if path is not None:
            payload["path"] = path
        return scope["project_inspect"](payload)

    def save(self, path, content, revision, project=None):
        return scope["project_save"]({"project": str(project or self.repo), "path": path, "content": content, "revision": revision})

    def test_guidance_mcp_and_skill_round_trip_with_stale_revision(self):
        agents = self.repo / "AGENTS.md"
        agents.write_text("Original guidance\n")
        (self.repo / ".agents" / "skills" / "docs").mkdir(parents=True)
        (self.repo / ".agents" / "skills" / "docs" / "SKILL.md").write_text("Skill instructions\n")
        (self.repo / ".mcp.json").write_text(json.dumps({"mcpServers": {"docs": {"command": "docs-server"}}}))
        result = self.inspect("AGENTS.md")
        self.assertEqual(result["file"]["content"], "Original guidance\n")
        self.assertIn(".agents/skills/docs/SKILL.md", [item["path"] for item in result["files"]])
        self.assertIn(".mcp.json", [item["path"] for item in result["files"]])
        saved = self.save("AGENTS.md", "Updated guidance\n", result["file"]["revision"])
        self.assertEqual(saved["content"], "Updated guidance\n")
        self.assertEqual(agents.read_text(), "Updated guidance\n")
        with self.assertRaisesRegex(ValueError, "changed remotely"):
            self.save("AGENTS.md", "Stale write\n", result["file"]["revision"])
        self.assertEqual(agents.read_text(), "Updated guidance\n")
        missing = self.inspect("CLAUDE.md")["file"]
        self.assertFalse(missing["exists"])
        self.save("CLAUDE.md", "Claude guidance\n", missing["revision"])
        self.assertEqual((self.repo / "CLAUDE.md").read_text(), "Claude guidance\n")
        skill = self.inspect(".agents/skills/docs/SKILL.md")["file"]
        self.save(".agents/skills/docs/SKILL.md", "Updated skill\n", skill["revision"])
        self.assertEqual((self.repo / ".agents" / "skills" / "docs" / "SKILL.md").read_text(), "Updated skill\n")

    def test_mcp_credentials_are_redacted_and_safe_references_remain_editable(self):
        secret = "DO_NOT_SHOW_THIS_CREDENTIAL"
        (self.repo / ".mcp.json").write_text(json.dumps({"mcpServers": {"docs": {"headers": {"Authorization": "Bearer " + secret}, "env": {"API_TOKEN": "${API_TOKEN}"}}}}))
        result = self.inspect(".mcp.json")["file"]
        self.assertTrue(result["readOnly"])
        self.assertNotIn(secret, json.dumps(result))
        self.assertIn("[redacted]", result["content"])
        with self.assertRaisesRegex(ValueError, "read-only"):
            self.save(".mcp.json", "{}\n", result["revision"])
        self.assertIn(secret, (self.repo / ".mcp.json").read_text())

        safe = self.repo / ".agents" / "mcp_config.json"
        safe.parent.mkdir()
        safe.write_text(json.dumps({"mcpServers": {"docs": {"env": {"API_TOKEN": "${API_TOKEN}"}}}}))
        result = self.inspect(".agents/mcp_config.json")["file"]
        self.assertFalse(result["readOnly"])
        self.assertIn("${API_TOKEN}", result["content"])
        document = json.loads(result["content"])
        document["mcpServers"]["docs"]["command"] = "docs-server"
        self.save(".agents/mcp_config.json", json.dumps(document), result["revision"])
        self.assertEqual(json.loads(safe.read_text())["mcpServers"]["docs"]["command"], "docs-server")

        (self.repo / "opencode.json").write_text('{"mcpServers":{"bad": "fixture"}, "token": "' + secret + '"}')
        invalid = self.inspect("opencode.json")["file"]
        self.assertTrue(invalid["readOnly"])
        self.assertNotIn(secret, json.dumps(invalid))

    def test_toml_safe_references_round_trip_and_credentials_stay_hidden(self):
        config = self.repo / ".codex" / "config.toml"
        config.parent.mkdir()
        original = '[mcp_servers.docs]\ncommand = "docs-server"\nenv_vars = { API_TOKEN = "${API_TOKEN}" }\nenv_http_headers = { Authorization = "${AUTH_TOKEN}" }\n'
        config.write_text(original)
        result = self.inspect(".codex/config.toml")["file"]
        self.assertFalse(result["readOnly"])
        self.assertEqual(result["content"], original)
        updated = original.replace("docs-server", "docs-updated")
        self.save(".codex/config.toml", updated, result["revision"])
        self.assertEqual(config.read_text(), updated)

        secret = "DO_NOT_SHOW_THIS_TOML_CREDENTIAL"
        config.write_text('[mcp_servers.docs]\napi_key = "' + secret + '"\n')
        result = self.inspect(".codex/config.toml")["file"]
        self.assertTrue(result["readOnly"])
        self.assertNotIn(secret, json.dumps(result))
        with self.assertRaisesRegex(ValueError, "read-only"):
            self.save(".codex/config.toml", "{}\n", result["revision"])
        self.assertIn(secret, config.read_text())

    def test_duplicate_json_keys_are_redacted_and_rejected(self):
        secret = "DO_NOT_SHOW_THIS_VALUE"
        duplicate = '{"api_key":"' + secret + '","api_key":"${API_KEY}"}'
        path = self.repo / ".mcp.json"
        path.write_text(duplicate)
        result = self.inspect(".mcp.json")["file"]
        self.assertTrue(result["readOnly"])
        self.assertNotIn(secret, json.dumps(result))
        with self.assertRaises(ValueError):
            self.save(".mcp.json", duplicate, result["revision"])
        self.assertEqual(path.read_text(), duplicate)

        safe = '{"api_key":"${API_KEY}"}'
        path.write_text(safe)
        current = self.inspect(".mcp.json")["file"]
        self.assertFalse(current["readOnly"])
        with self.assertRaisesRegex(ValueError, "unique keys"):
            self.save(".mcp.json", duplicate, current["revision"])
        self.assertEqual(path.read_text(), safe)

    def test_traversal_symlinks_and_invalid_writes_are_refused(self):
        outside = self.home / "outside"
        outside.mkdir()
        (outside / "AGENTS.md").write_text("Outside must stay unchanged\n")
        for path in ("../AGENTS.md", "/etc/passwd", ".ssh/id_rsa", "AGENTS.md/../CLAUDE.md", "skills/../SKILL.md", "skills\\bad\\SKILL.md"):
            with self.subTest(path=path), self.assertRaises(ValueError):
                self.inspect(path)
        for project in ("relative", str(self.repo / ".."), str(self.repo / "missing")):
            with self.subTest(project=project), self.assertRaises(ValueError):
                self.inspect(project=project)
        linked_root = self.home / "linked-project"
        linked_root.symlink_to(outside, target_is_directory=True)
        with self.assertRaisesRegex(ValueError, "real absolute"):
            self.inspect(project=linked_root)

        agents = self.repo / "AGENTS.md"
        agents.symlink_to(outside / "AGENTS.md")
        with self.assertRaisesRegex(ValueError, "symlink"):
            self.inspect("AGENTS.md")
        self.assertEqual((outside / "AGENTS.md").read_text(), "Outside must stay unchanged\n")
        agents.unlink()
        agents.write_text("Safe\n")
        agents.chmod(0o600)
        current = self.inspect("AGENTS.md")["file"]
        self.save("AGENTS.md", "Safe update\n", current["revision"])
        self.assertEqual(agents.stat().st_mode & 0o777, 0o600)

        missing = self.inspect(".agents/mcp_config.json")["file"]
        with self.assertRaisesRegex(ValueError, "valid JSON"):
            self.save(".agents/mcp_config.json", "not json", missing["revision"])
        self.assertFalse((self.repo / ".agents" / "mcp_config.json").exists())
        self.save(".agents/mcp_config.json", "{}\n", missing["revision"])
        self.assertEqual(json.loads((self.repo / ".agents" / "mcp_config.json").read_text()), {})

        skills = self.repo / ".agents" / "skills"
        skills.symlink_to(outside, target_is_directory=True)
        self.assertNotIn(".agents/skills/docs/SKILL.md", [item["path"] for item in self.inspect()["files"]])

    def test_mcp_values_comments_and_multiline_secrets_fail_closed(self):
        secret = "DO_NOT_SHOW_THIS_CREDENTIAL"
        fixtures = {
            ".mcp.json": {"mcpServers": {"docs": {"command": "docs-server --api-key=" + secret}}},
            ".agents/mcp_config.json": {"mcpServers": {"docs": {"args": ["--token", secret]}}},
            "opencode.json": {"mcpServers": {"docs": {"note": "password=" + secret}}},
        }
        for value, document in fixtures.items():
            with self.subTest(path=value):
                path = self.repo / value
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(json.dumps(document))
                result = self.inspect(value)["file"]
                self.assertTrue(result["readOnly"])
                self.assertNotIn(secret, json.dumps(result))
                self.assertIn("[redacted]", result["content"])
                with self.assertRaises(ValueError):
                    self.save(value, "{}", result["revision"])
                self.assertIn(secret, path.read_text())

        config = self.repo / ".codex" / "config.toml"
        config.parent.mkdir()
        for text in (
            '# api_key = "' + secret + '"\ncommand = "docs-server"\n',
            'env = { API_TOKEN = "${API_TOKEN}" }\ncommand = """docs-server\n' + secret + '\n"""\nlater = "password=' + secret + '"\n',
        ):
            with self.subTest(toml=text[:30]):
                config.write_text(text)
                result = self.inspect(".codex/config.toml")["file"]
                self.assertTrue(result["readOnly"])
                self.assertNotIn(secret, json.dumps(result))
                self.assertNotIn(secret, result["content"])

    def test_python310_toml_fallback_preserves_safe_round_trip(self):
        original_tomllib = scope["tomllib"]
        scope["tomllib"] = None
        self.addCleanup(scope.__setitem__, "tomllib", original_tomllib)
        config = self.repo / ".codex" / "config.toml"
        config.parent.mkdir()
        original = '[mcp_servers.docs]\ncommand = "docs-server"\nenv_vars = { API_TOKEN = "${API_TOKEN}" }\nenv_http_headers = { Authorization = "${AUTH_TOKEN}" }\n'
        config.write_text(original)
        result = self.inspect(".codex/config.toml")["file"]
        self.assertFalse(result["readOnly"])
        self.assertEqual(result["content"], original)
        updated = original.replace("docs-server", "docs-updated")
        self.save(".codex/config.toml", updated, result["revision"])
        self.assertEqual(config.read_text(), updated)

        secret = "DO_NOT_SHOW_THIS_TOML_CREDENTIAL"
        config.write_text('api_key = """\n' + secret + '\n"""\ncommand = "docs-server"\n')
        result = self.inspect(".codex/config.toml")["file"]
        self.assertTrue(result["readOnly"])
        self.assertNotIn(secret, json.dumps(result))
        with self.assertRaises(ValueError):
            self.save(".codex/config.toml", "command = \"safe\"\n", result["revision"])
        self.assertIn(secret, config.read_text())

        escaped_secret = "DO_NOT_SHOW_THIS_VALUE"
        escaped = r'"api\u005fkey" = "' + escaped_secret + '"' + "\n"
        config.write_text(escaped)
        result = self.inspect(".codex/config.toml")["file"]
        self.assertTrue(result["readOnly"])
        self.assertNotIn(escaped_secret, json.dumps(result))
        with self.assertRaises(ValueError):
            self.save(".codex/config.toml", escaped, result["revision"])
        self.assertEqual(config.read_text(), escaped)

    def test_parent_and_root_swaps_are_refused_during_save(self):
        outside = self.home / "outside"
        outside.mkdir()
        (outside / "AGENTS.md").write_text("Outside must stay unchanged\n")
        (outside / "mcp_config.json").write_text("outside")

        parent = self.repo / ".agents"
        parent.mkdir()
        target = parent / "mcp_config.json"
        target.write_text("{}")
        current = self.inspect(".agents/mcp_config.json")["file"]
        old_parent = self.repo / ".agents-old"
        original_mkstemp = scope["tempfile"].mkstemp

        def swap_parent(*args, **kwargs):
            descriptor, name = original_mkstemp(*args, **kwargs)
            parent.rename(old_parent)
            parent.symlink_to(outside, target_is_directory=True)
            return descriptor, name

        scope["tempfile"].mkstemp = swap_parent
        try:
            with self.assertRaises(ValueError):
                self.save(".agents/mcp_config.json", '{"updated": true}', current["revision"])
        finally:
            scope["tempfile"].mkstemp = original_mkstemp
            parent.unlink()
            old_parent.rename(parent)
        self.assertEqual((outside / "mcp_config.json").read_text(), "outside")
        self.assertEqual(target.read_text(), "{}")

        agents = self.repo / "AGENTS.md"
        agents.write_text("Original guidance\n")
        current = self.inspect("AGENTS.md")["file"]
        old_repo = self.home / "project-old"

        original_mkstemp = scope["tempfile"].mkstemp

        def swap_root(*args, **kwargs):
            descriptor, name = original_mkstemp(*args, **kwargs)
            self.repo.rename(old_repo)
            self.repo.symlink_to(outside, target_is_directory=True)
            return descriptor, name

        scope["tempfile"].mkstemp = swap_root
        try:
            with self.assertRaises(ValueError):
                self.save("AGENTS.md", "Inspector edit\n", current["revision"])
        finally:
            scope["tempfile"].mkstemp = original_mkstemp
            self.repo.unlink()
            old_repo.rename(self.repo)
        self.assertEqual((outside / "AGENTS.md").read_text(), "Outside must stay unchanged\n")
        self.assertEqual(agents.read_text(), "Original guidance\n")

    def test_inspect_holds_shared_project_directory_lock(self):
        entered = threading.Event()
        release = threading.Event()
        original_files = scope["project_files"]
        errors = []

        def paused_files(root):
            entered.set()
            if not release.wait(2):
                raise RuntimeError("inspector test was not released")
            return original_files(root)

        def inspect():
            try:
                self.inspect()
            except BaseException as error:
                errors.append(error)

        scope["project_files"] = paused_files
        thread = threading.Thread(target=inspect)
        thread.start()
        other = None
        try:
            self.assertTrue(entered.wait(2), "inspect did not reach its locked section")
            other = scope["os"].open(self.repo, scope["PROJECT_DIRECTORY_FLAGS"])
            with self.assertRaises(BlockingIOError):
                scope["fcntl"].flock(other, scope["fcntl"].LOCK_EX | scope["fcntl"].LOCK_NB)
        finally:
            release.set()
            if other is not None:
                scope["os"].close(other)
            thread.join(2)
            scope["project_files"] = original_files
        self.assertFalse(thread.is_alive())
        self.assertEqual(errors, [])

    def test_missing_parent_substitution_cannot_escape_root(self):
        outside = self.home / "outside"
        outside.mkdir()
        outside_identity = (outside.stat().st_dev, outside.stat().st_ino)
        current = self.inspect(".agents/mcp_config.json")["file"]
        self.assertFalse(current["exists"])
        original_rename = scope["project_rename_noreplace"]
        substituted = self.repo / ".agents"

        def racing_rename(directory, source, destination):
            if destination == ".agents":
                outside.rename(substituted)
            return original_rename(directory, source, destination)

        scope["project_rename_noreplace"] = racing_rename
        try:
            with self.assertRaisesRegex(ValueError, "parent changed"):
                self.save(".agents/mcp_config.json", '{"updated": true}', current["revision"])
        finally:
            scope["project_rename_noreplace"] = original_rename
        self.assertEqual((substituted.stat().st_dev, substituted.stat().st_ino), outside_identity)
        self.assertFalse((substituted / "mcp_config.json").exists())
        self.assertEqual(list(self.repo.glob(".agentc2-inspector-dir-*")), [])

    def test_installed_parent_substitution_is_refused(self):
        outside = self.home / "outside"
        outside.mkdir()
        outside_identity = (outside.stat().st_dev, outside.stat().st_ino)
        current = self.inspect(".agents/mcp_config.json")["file"]
        original_rename = scope["project_rename_noreplace"]
        old_parent = self.repo / ".agents-original"
        substituted = self.repo / ".agents"

        def racing_rename(directory, source, destination):
            result = original_rename(directory, source, destination)
            if destination == ".agents":
                substituted.rename(old_parent)
                outside.rename(substituted)
            return result

        scope["project_rename_noreplace"] = racing_rename
        try:
            with self.assertRaisesRegex(ValueError, "parent changed"):
                self.save(".agents/mcp_config.json", '{"updated": true}', current["revision"])
        finally:
            scope["project_rename_noreplace"] = original_rename
        self.assertEqual((substituted.stat().st_dev, substituted.stat().st_ino), outside_identity)
        self.assertFalse((substituted / "mcp_config.json").exists())
        self.assertTrue(old_parent.is_dir())

    def test_target_replacement_during_verify_read_is_refused(self):
        agents = self.repo / "AGENTS.md"
        agents.write_text("Original guidance\n")
        outside = self.home / "outside"
        outside.mkdir()
        replacement = outside / "replacement"
        replacement.write_text("Outside replacement\n")
        replacement_identity = (replacement.stat().st_dev, replacement.stat().st_ino)
        current = self.inspect("AGENTS.md")["file"]
        original_read_fd = scope["project_read_fd"]
        original_verify = scope["project_verify_target"]
        old_agents = self.repo / "AGENTS-old"
        armed = False

        def racing_read_fd(descriptor):
            nonlocal armed
            data, info = original_read_fd(descriptor)
            if armed:
                armed = False
                agents.rename(old_agents)
                replacement.rename(agents)
            return data, info

        def verify(parent, name, snapshot):
            nonlocal armed
            armed = True
            try:
                return original_verify(parent, name, snapshot)
            finally:
                armed = False

        scope["project_read_fd"] = racing_read_fd
        scope["project_verify_target"] = verify
        try:
            with self.assertRaisesRegex(ValueError, "changed remotely"):
                self.save("AGENTS.md", "Inspector edit\n", current["revision"])
        finally:
            scope["project_read_fd"] = original_read_fd
            scope["project_verify_target"] = original_verify
        self.assertEqual((agents.stat().st_dev, agents.stat().st_ino), replacement_identity)
        self.assertEqual(agents.read_text(), "Outside replacement\n")
        self.assertEqual(old_agents.read_text(), "Original guidance\n")

    def test_post_check_remote_edit_is_not_overwritten(self):
        agents = self.repo / "AGENTS.md"
        agents.write_text("Original guidance\n")
        current = scope["project_read"](self.repo, "AGENTS.md")
        original_mkstemp = scope["tempfile"].mkstemp

        def racing_mkstemp(*args, **kwargs):
            descriptor, name = original_mkstemp(*args, **kwargs)
            agents.write_text("Concurrent remote edit\n")
            return descriptor, name

        scope["tempfile"].mkstemp = racing_mkstemp
        try:
            with self.assertRaisesRegex(ValueError, "changed remotely"):
                self.save("AGENTS.md", "Inspector edit\n", current["revision"])
        finally:
            scope["tempfile"].mkstemp = original_mkstemp
        self.assertEqual(agents.read_text(), "Concurrent remote edit\n")

    def test_toml_dotted_keys_and_escaped_comments_fail_closed(self):
        original_tomllib = scope["tomllib"]
        self.addCleanup(scope.__setitem__, "tomllib", original_tomllib)
        config = self.repo / ".codex" / "config.toml"
        config.parent.mkdir()
        secret = "DO_NOT_SHOW_THIS_TOML_CREDENTIAL"
        fixtures = (
            'api.key = "' + secret + '"\ncommand = "docs-server"\n',
            '# api.key = "' + secret + '"\ncommand = "docs-server"\n',
            r'# api\u005fkey = "' + secret + '"' + '\ncommand = "docs-server"\n',
            r'# "api\u002ekey" = "' + secret + '"' + '\ncommand = "docs-server"\n',
            r'# api\uZZZZkey = "' + secret + '"' + '\ncommand = "docs-server"\n',
        )
        for fallback in (False, True):
            scope["tomllib"] = None if fallback else original_tomllib
            for text in fixtures:
                with self.subTest(fallback=fallback, text=text[:30]):
                    config.write_text(text)
                    result = self.inspect(".codex/config.toml")["file"]
                    self.assertTrue(result["readOnly"])
                    self.assertNotIn(secret, json.dumps(result))
                    self.assertIn("redacted", result["content"])
                    with self.assertRaises(ValueError):
                        self.save(".codex/config.toml", 'command = "safe"\n', result["revision"])
                    self.assertEqual(config.read_text(), text)

        for fallback in (False, True):
            scope["tomllib"] = None if fallback else original_tomllib
            safe = 'api.key = "${API_KEY}"\ncommand = "docs-server"\n'
            config.write_text(safe)
            result = self.inspect(".codex/config.toml")["file"]
            self.assertFalse(result["readOnly"])
            updated = safe.replace("docs-server", "docs-updated")
            self.save(".codex/config.toml", updated, result["revision"])
            self.assertEqual(config.read_text(), updated)

    def test_json_non_finite_numbers_are_redacted_and_rejected(self):
        path = self.repo / ".mcp.json"
        for constant in ("NaN", "Infinity", "-Infinity"):
            text = '{"value": ' + constant + '}'
            path.write_text(text)
            result = self.inspect(".mcp.json")["file"]
            self.assertTrue(result["readOnly"])
            self.assertIn("[redacted]", result["content"])
            with self.assertRaises(ValueError):
                self.save(".mcp.json", "{}", result["revision"])
            self.assertEqual(path.read_text(), text)

        safe = '{"value": 1}'
        path.write_text(safe)
        current = self.inspect(".mcp.json")["file"]
        for constant in ("NaN", "Infinity", "-Infinity"):
            with self.subTest(constant=constant):
                with self.assertRaises(ValueError):
                    self.save(".mcp.json", '{"value": ' + constant + '}', current["revision"])
                self.assertEqual(path.read_text(), safe)

    def test_missing_parent_creation_opens_existing_safe_prefixes(self):
        (self.repo / ".agents").mkdir()
        current = self.inspect(".agents/skills/docs/SKILL.md")["file"]
        self.assertFalse(current["exists"])
        saved = self.save(".agents/skills/docs/SKILL.md", "Created below an existing prefix\n", current["revision"])
        self.assertEqual(saved["content"], "Created below an existing prefix\n")
        self.assertEqual((self.repo / ".agents" / "skills" / "docs" / "SKILL.md").read_text(), "Created below an existing prefix\n")

    def test_temporary_file_stays_private_through_write_and_fsync(self):
        agents = self.repo / "AGENTS.md"
        agents.write_text("Original guidance\n")
        agents.chmod(0o644)
        current = self.inspect("AGENTS.md")["file"]
        events = []
        original_fchmod = scope["os"].fchmod
        original_fsync = scope["os"].fsync
        original_replace = scope["os"].replace

        def recording_fchmod(descriptor, mode):
            events.append(("fchmod", mode, stat.S_IMODE(scope["os"].fstat(descriptor).st_mode)))
            return original_fchmod(descriptor, mode)

        def recording_fsync(descriptor):
            events.append(("fsync", stat.S_IMODE(scope["os"].fstat(descriptor).st_mode)))
            return original_fsync(descriptor)

        def recording_replace(*args, **kwargs):
            events.append(("replace",))
            return original_replace(*args, **kwargs)

        scope["os"].fchmod = recording_fchmod
        scope["os"].fsync = recording_fsync
        scope["os"].replace = recording_replace
        try:
            self.save("AGENTS.md", "Updated guidance\n", current["revision"])
        finally:
            scope["os"].fchmod = original_fchmod
            scope["os"].fsync = original_fsync
            scope["os"].replace = original_replace
        self.assertEqual(events, [("fsync", 0o600), ("replace",), ("fchmod", 0o644, 0o600)])
        self.assertEqual(stat.S_IMODE(agents.stat().st_mode), 0o644)

    def test_parent_moved_outside_after_final_check_cannot_receive_replace(self):
        outside = self.home / "outside"
        outside.mkdir()
        parent = self.repo / ".agents"
        parent.mkdir()
        target = parent / "mcp_config.json"
        target.write_text("{}")
        current = self.inspect(".agents/mcp_config.json")["file"]
        original_replace = scope["os"].replace
        moved = False

        def move_parent(source, destination, **kwargs):
            nonlocal moved
            if not moved and kwargs.get("dst_dir_fd") is not None:
                moved = True
                parent.rename(outside / ".agents")
            return original_replace(source, destination, **kwargs)

        scope["os"].replace = move_parent
        try:
            with self.assertRaises(ValueError):
                self.save(".agents/mcp_config.json", '{"updated": true}', current["revision"])
        finally:
            scope["os"].replace = original_replace
        self.assertTrue(moved)
        self.assertEqual((outside / ".agents" / "mcp_config.json").read_text(), "{}")
        self.assertEqual(list((outside / ".agents").glob(".agentc2-inspector-*")), [])

    def test_post_replace_readback_conflict_is_an_error(self):
        agents = self.repo / "AGENTS.md"
        agents.write_text("Original guidance\n")
        current = self.inspect("AGENTS.md")["file"]
        outside = self.home / "outside"
        outside.mkdir()
        replacement = outside / "replacement"
        original_replace = scope["os"].replace
        replaced = False

        def replace_then_replace_target(source, destination, **kwargs):
            nonlocal replaced
            result = original_replace(source, destination, **kwargs)
            if not replaced and kwargs.get("dst_dir_fd") is not None:
                replaced = True
                replacement.write_text("External replacement\n")
                original_replace(replacement, agents)
            return result

        scope["os"].replace = replace_then_replace_target
        try:
            with self.assertRaisesRegex(ValueError, "changed remotely during save"):
                self.save("AGENTS.md", "Inspector edit\n", current["revision"])
        finally:
            scope["os"].replace = original_replace
        self.assertTrue(replaced)
        self.assertEqual(agents.read_text(), "External replacement\n")


if __name__ == "__main__":
    unittest.main()
