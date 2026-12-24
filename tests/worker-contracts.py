"""Exercise the workers independently of a desktop runtime or provider account."""
import asyncio
import io
import json
import os
from pathlib import Path
import re
import sqlite3
import sys
import tempfile
import time
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch
import uuid

from helpers.python_sources import exec_sources

SOURCE = Path(__file__).resolve().parents[1] / "workers"
sys.path.insert(0, str(SOURCE))
import chat_protocol as wire
from chat_adapters import ProviderRejected
from chat_antigravity import AntigravityAdapter
from chat_claude import ClaudeAdapter
import chat_remote
import exercises
import provider_telemetry as telemetry


class WorkerContracts(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)

    def adapter(self, implementation):
        journal = Mock(directory=self.root)
        session = dict(id="chat-" + "a" * 32, providerSessionId=None,
                       cwd=str(self.root), roeProfile="gated")
        return implementation(session, journal, sdk=Mock(), env={})

    def test_adapters_reject_unavailable_or_busy_sessions(self):
        for implementation in (ClaudeAdapter, AntigravityAdapter):
            with self.subTest(adapter=implementation.__name__):
                adapter = self.adapter(implementation)
                with self.assertRaisesRegex(ProviderRejected, "authentication"):
                    adapter.start()
                adapter.env = {"CLAUDE_CODE_USE_VERTEX": "true", "GOOGLE_GENAI_USE_VERTEXAI": "1"}
                adapter.session["cwd"] = str(self.root / "missing")
                with self.assertRaisesRegex(ProviderRejected, "working directory"):
                    adapter.start()
                with self.assertRaisesRegex(ProviderRejected, "disconnected"):
                    adapter.send("offline", "next")
                adapter.call = asyncio.run
                with self.assertRaisesRegex(ProviderRejected, "No active"):
                    adapter.interrupt()
                adapter.active = "current"
                with self.assertRaisesRegex(ProviderRejected, "turn"):
                    adapter.send("busy", "next")
                with self.assertRaisesRegex(ProviderRejected, "turn"):
                    adapter.set_model("other")
                with self.assertRaisesRegex(ProviderRejected, "no longer active"):
                    adapter.respond(dict(requestId="expired"))
                self.assertEqual(adapter.active, "current")
                adapter.journal.append.assert_not_called()

    def test_claude_invalid_resume_and_unsupported_model_change(self):
        adapter = self.adapter(ClaudeAdapter)
        adapter.env = {"CLAUDE_CODE_USE_VERTEX": "true"}
        for invalid in ("malformed", str(uuid.uuid4()).upper()):
            adapter.native_id = invalid
            with self.assertRaisesRegex(ProviderRejected, "native UUID"):
                adapter.start()
        adapter.journal.set_provider_session.assert_not_called()
        adapter.call = asyncio.run
        adapter.client = SimpleNamespace()
        with self.assertRaisesRegex(ProviderRejected, "cannot change models"):
            adapter.set_model("other")

    def test_claude_invalid_interactions_fail_closed(self):
        adapter = self.adapter(ClaudeAdapter)
        context = SimpleNamespace(tool_use_id="tool")
        asyncio.run(adapter.can_use_tool("Read", {}, context))
        adapter.sdk.PermissionResultDeny.assert_called_once()
        adapter.active = "current"
        for questions in ([], [{"question": "Q"}] * 2, [{}]):
            result = asyncio.run(adapter.question_hook(
                dict(tool_input=dict(questions=questions)), "tool", context))
            self.assertEqual(result["hookSpecificOutput"]["permissionDecision"], "deny")
        asyncio.run(adapter.can_use_tool("Read", dict(value="x" * 200001), context))
        self.assertEqual(adapter.sdk.PermissionResultDeny.call_count, 2)
        adapter.sdk.PermissionResultAllow.assert_not_called()

    def test_claude_stream_disconnect_records_unknown_state(self):
        async def failed_stream():
            raise OSError("connection lost")
            yield
        adapter = self.adapter(ClaudeAdapter)
        adapter.client = SimpleNamespace(receive_messages=failed_stream)
        adapter.stop_event = asyncio.Event()
        asyncio.run(adapter.receive())
        self.assertTrue(adapter.stop_event.is_set())
        state, error = adapter.journal.append.call_args_list
        self.assertEqual(state.args[2]["state"], "unknown")
        self.assertEqual(error.args[2]["code"], "claude_stream_error")
        self.assertFalse(error.args[2]["retryable"])

    def test_antigravity_rejects_wrong_resume_and_unreviewable_input(self):
        adapter = self.adapter(AntigravityAdapter)
        adapter.native_id = "original"
        adapter.agent = SimpleNamespace(conversation_id="other")
        with self.assertRaisesRegex(ValueError, "different conversation"):
            adapter.bind_native()
        adapter.journal.set_provider_session.assert_not_called()
        with self.assertRaisesRegex(ProviderRejected, "no active"):
            asyncio.run(adapter.request("approval.requested", {}, "tool"))
        self.assertFalse(asyncio.run(adapter.approve(SimpleNamespace(name="read", args="x" * 200001))))
        self.assertTrue(adapter.denied)
        adapter.journal.append.assert_not_called()

    def test_reconcile_checks_the_owned_generation_before_returning_it(self):
        payload = dict(operationId="operation", exerciseId="exercise", repository="/repo",
                       baseCommit="a" * 40, provider="codex")
        record = dict(payload, rustExerciseId="exercise", state="launched", transport="terminal", name="hq-fixture")
        with patch.multiple(exercises, create=True, worktree_load=Mock(return_value=None),
                            worktree_state=Mock(return_value=dict(owned=True, active=True)), run=Mock()):
            self.assertEqual(exercises.exercise_reconcile(payload), {"name": None})
            exercises.worktree_load.return_value = record
            for field in ["exerciseId", "repository", "provider", "baseCommit"]:
                with self.assertRaisesRegex(ValueError, "no launch was replayed"):
                    exercises.exercise_reconcile({**payload, field: "changed"})
            exercises.worktree_state.return_value = dict(owned=True, active=False)
            with self.assertRaisesRegex(ValueError, "live contestant"):
                exercises.exercise_reconcile(payload)
            exercises.worktree_state.return_value["active"] = True
            reply = lambda text: SimpleNamespace(returncode=0, stdout=text)
            listed = reply("$7 hq-fixture")
            for responses in [[reply("")], [listed, reply("hq-fixture operation codex 1")]]:
                exercises.run.side_effect = responses
                with self.assertRaisesRegex(ValueError, "identity changed"):
                    exercises.exercise_reconcile(payload)
            exercises.run.side_effect = [listed, reply("hq-fixture operation codex 0")]
            self.assertEqual(exercises.exercise_reconcile(payload), {"name": "hq-fixture"})
            self.assertIn("$7", exercises.run.call_args.args[0])

    def test_command_contract_rejects_ambiguous_answers_and_invalid_launches(self):
        command = dict(protocolVersion=1, commandId=str(uuid.uuid4()), operation="create",
                       payload=dict(provider="codex", cwd="/fixture", title="QA", roeProfile="gated"))
        wire.validate_command(command)
        for bad in [dict(commandId="other"), dict(protocolVersion=True), dict(sessionId="invalid"), dict(extra=True)]:
            with self.assertRaises(ValueError):
                wire.validate_command({**command, **bad})
        for bad in [dict(cwd="relative"), dict(title=None), dict(model="bad model"), dict(managedName="other")]:
            with self.assertRaises(ValueError):
                wire.validate_command({**command, "payload": {**command["payload"], **bad}})
        command.update(operation="respond", sessionId="chat-" + "a" * 32)
        for bad in [{}, dict(answers=[]), dict(answers=[], decision="allow"),
                    dict(answers=[dict(questionId="q", answers=None)])]:
            with self.assertRaises(ValueError):
                wire.validate_command({**command, "payload": dict(requestId="r", turnId=None, itemId=None, **bad)})
        with self.assertRaises(ValueError):
            wire.wire_size("x" * (wire.CONTRACT["limits"]["wireBytes"] + 1))
        for streaming in [True, 1]:
            with self.assertRaises(ValueError):
                wire.validate_capabilities({**wire.unavailable_capabilities("codex"), "streaming": streaming})

    def test_events_are_checked_before_persistence(self):
        event = dict(protocolVersion=1, sequence=1, sessionId="chat-" + "a" * 32, provider="codex",
                     timestamp="2026-01-01T00:00:00.000Z", providerSessionId=None, itemId=None, turnId=None,
                     type="message.delta", data={"text": "hello"})
        wire.validate_event(event)
        for bad in [dict(timestamp="1"), dict(sequence=0), dict(protocolVersion=False), dict(sessionId="other")]:
            with self.assertRaises(ValueError):
                wire.validate_event({**event, **bad})
        for kind, data in [
            ("question.requested", dict(requestId="r", questions=[])),
            ("question.requested", dict(requestId="r", questions=[dict(id="q", question="?", options={}, multiple=False)])),
            ("usage.updated", dict(inputTokens=-1, outputTokens=1, totalTokens=0, costUsd=None,
                                   contextUsedTokens=None, contextCapacityTokens=None)),
            ("tool.completed", dict(name="tool", output="", isError=1)),
            ("error", dict(code="invalid", message="error", retryable=None)),
            ("provider.event", dict(method="unknown", payload=[])),
        ]:
            with self.subTest(kind=kind), self.assertRaises(ValueError):
                wire.validate_event({**event, "type": kind, "data": data})

    def test_invalid_bundles_never_start_a_worker(self):
        files = {name: "" for name in chat_remote.CHAT_WORKER_FILES}
        for bad in [{}, dict(chatFiles={}), dict(chatFiles=files, sourceDigest="0" * 64),
                    dict(sourceDigest="0" * 64, request=None)]:
            with self.assertRaises(ValueError):
                chat_remote.chat_remote(bad, self.root)
        self.assertEqual(list(self.root.iterdir()), [])

    def test_unreadable_and_partial_provider_usage_is_not_treated_as_zero(self):
        root = self.root / ".codex"
        (root / "sessions").mkdir(parents=True)
        log = root / "sessions" / "usage.jsonl"
        self.assertIsNone(telemetry.epoch("invalid"))
        self.assertFalse(telemetry.safe_file(log, root))
        db = root / "state_5.sqlite"
        db.touch()
        self.assertIsNone(telemetry.codex_telemetry("id", self.root))
        with sqlite3.connect(db) as connection:
            connection.execute("CREATE TABLE threads(id, rollout_path)")
            connection.execute("INSERT INTO threads VALUES (?, ?)", ("id", str(log)))
        self.assertIsNone(telemetry.codex_telemetry("missing", self.root))
        log.write_bytes(b"partial\n" + b"x" * 256001 + b'\ninvalid\n{}\n{"type":"event_msg","payload":{"type":"token_count","info":[1]}}\n')
        with patch.object(telemetry, "MAX_TAIL", log.stat().st_size - 1):
            self.assertIsNone(telemetry.codex_telemetry("id", self.root))
        self.assertIsNone(telemetry.claude_telemetry("id", self.root))
        folder = self.root / ".claude/projects/fixture"
        folder.mkdir(parents=True)
        (folder / "id.jsonl").write_text("".join(json.dumps(dict(type="assistant", message=m)) + "\n"
                                               for m in [{}, dict(id="x", usage=[1]), dict(id="y", usage={})]))
        self.assertIsNone(telemetry.claude_telemetry("id", self.root)["tokensPerMinute"])
        with patch.object(telemetry, "tail_json", side_effect=OSError):
            self.assertIsNone(telemetry.claude_telemetry("id", self.root))


class HookContracts(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.root = Path(temporary.name)
        self.name = "hq-" + "a" * 12
        self.path = self.root / self.name / "hook.py"
        self.path.parent.mkdir()
        self.path.touch()
        self.scope = dict(__name__="fixture", __file__=str(self.path), TMUX_RE=re.compile(r"hq-[a-f0-9]{12}"),
                          HOOK_ROOT=self.root, run=Mock(return_value=SimpleNamespace(returncode=0, stdout="")),
                          tmux_option=Mock(return_value="claude"))
        exec_sources(self.scope, SOURCE / "session-hook.py", SOURCE / "flash.py")

    def test_hook_identity_and_notification_fallbacks(self):
        pane = self.scope["pane_process"]
        with patch.dict(os.environ, {"TMUX": ""}):
            self.assertIsNone(pane("%1"))
        with patch.dict(os.environ, {"TMUX": "fixture", "TMUX_PANE": "%1"}), \
                patch("subprocess.check_output") as display:
            display.return_value = str(os.getppid())
            self.assertTrue(pane("%1").startswith(display.return_value + "/"))
            display.return_value = "unavailable"
            self.assertIsNone(pane("%1"))
            display.return_value = "999999"
            with patch("os.getppid", return_value=1):
                self.assertIsNone(pane("%1"))
            log = self.path.with_name("events.jsonl")
            log.write_text("broken\n")
            for raw in ["invalid", '{"hook_event_name":"StopFailure","error":"rate_limit"}',
                        '{"hook_event_name":"Notification","notification_type":"permission_prompt"}',
                        '{"hook_event_name":"PreToolUse","tool_name":"AskUserQuestion"}']:
                with patch.object(sys, "argv", ["hook", "claude", "hook"]), patch.object(sys, "stdin", io.StringIO(raw)):
                    self.scope["main"]()
            rows = [json.loads(line) for line in log.read_text().splitlines()[1:]]
            self.assertEqual([row["kind"] for row in rows], ["failed", "input", "input"])
            self.assertEqual(rows[0]["failureSignature"], "api:rate_limit")
        (self.root / "config.toml").write_text('notify = ["default"]')
        (self.root / "qa.config.toml").write_text('notify = ["qa"]')
        with patch.dict(os.environ, {"CODEX_HOME": str(self.root)}), patch("subprocess.run") as notify:
            for name in ["qa", "missing"]:
                with patch.object(sys, "argv", ["hook", "codex", "notify", "PROFILE=" + name, "{}"]):
                    self.scope["main"]()
            self.assertEqual([call.args[0] for call in notify.call_args_list], [["qa", "{}"], ["default", "{}"]])

    def test_flash_stale_corrupt_or_ambiguous_requests_fail_closed(self):
        api = self.scope
        for name in ["bad", self.name]:
            with self.assertRaises(ValueError):
                api["flash_path"](name, "a" * 32)
        self.assertFalse(api["flash_has_pending"](""))
        self.assertFalse(api["flash_has_pending"]("session"))
        self.assertFalse(api["flash_alive"]({"pid": 0}))
        for invalid in [None, {}]:
            self.assertFalse(api["flash_matches_terminal"](self.name, invalid))
        with self.assertRaises(ValueError):
            api["flash_decide"]({"decision": "unknown"})
        self.assertIsNone(api["flash_request"]({"hook_event_name": "PermissionRequest"}))
        directory = self.path.with_name("flash")
        directory.mkdir()
        (directory / "invalid.json").write_text("broken")
        (directory / ("a" * 32 + ".json")).write_text("broken")
        request = api["flash_request"](dict(hook_event_name="PermissionRequest", tool_name="tool", tool_input={}))
        filename = api["flash_path"](self.name, request)
        value = json.loads(filename.read_text())
        filename.write_text(json.dumps(dict(value, session="session", pid=None)))
        self.assertFalse(api["flash_has_pending"]("session"))
        filename.write_text(json.dumps(dict(value, expiresAt=0)))
        api["flash_wait"](request)
        self.assertEqual(json.loads(filename.read_text())["state"], "expired")
        filename.write_text(json.dumps(dict(value, expiresAt=0)))
        with self.assertRaises(ValueError):
            api["flash_decide"](dict(name=self.name, id=request, decision="allow"))
        self.assertEqual(json.loads(filename.read_text())["state"], "expired")
        filename.write_text(json.dumps(dict(value, action=None)))
        self.assertEqual(api["flash_list"]({}), [])
        alias = self.root / "linked"
        os.link(filename, alias)
        with self.assertRaisesRegex(ValueError, "Unsafe"):
            api["flash_open"](self.name, request)
        alias.unlink()
        os.utime(filename, (1, 1))
        self.assertEqual(api["flash_list"]({}), [])
        filename.unlink()
        api["flash_wait"](request)


if __name__ == "__main__":
    unittest.main()
