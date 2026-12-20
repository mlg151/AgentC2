"""Disposable project inspector security and round-trip tests."""
import json
import os
from pathlib import Path
import tempfile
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

        (self.repo / ".agents").mkdir()
        missing = self.inspect(".agents/mcp_config.json")["file"]
        with self.assertRaisesRegex(ValueError, "valid JSON"):
            self.save(".agents/mcp_config.json", "not json", missing["revision"])
        self.assertFalse((self.repo / ".agents" / "mcp_config.json").exists())
        self.save(".agents/mcp_config.json", "{}\n", missing["revision"])
        self.assertEqual(json.loads((self.repo / ".agents" / "mcp_config.json").read_text()), {})

        skills = self.repo / ".agents" / "skills"
        skills.symlink_to(outside, target_is_directory=True)
        self.assertNotIn(".agents/skills/docs/SKILL.md", [item["path"] for item in self.inspect()["files"]])


if __name__ == "__main__":
    unittest.main()
