"""Disposable provider metadata and hook fixtures; no CLI prompt is sent."""
import datetime
import importlib.util
import json
import os
from pathlib import Path
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
import uuid

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("provider_telemetry", ROOT / "electron" / "provider_telemetry.py")
telemetry = importlib.util.module_from_spec(spec)
spec.loader.exec_module(telemetry)


def iso(seconds):
    return datetime.datetime.fromtimestamp(seconds, datetime.timezone.utc).isoformat().replace("+00:00", "Z")


class ProviderTelemetry(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="agentc2-provider-telemetry-")
        self.home = Path(self.temporary.name)

    def tearDown(self):
        self.temporary.cleanup()

    def test_codex_context_and_rate_require_reported_usage_and_capacity(self):
        session = str(uuid.uuid4())
        root = self.home / ".codex"
        rollout = root / "sessions" / "2026" / "10" / "21" / f"rollout-{session}.jsonl"
        rollout.parent.mkdir(parents=True)
        now = time.time()
        records = []
        for at, used, total in ((now - 30, 150000, 1000), (now, 180000, 2500)):
            records.append({"type": "event_msg", "timestamp": iso(at), "payload": {"type": "token_count", "info": {
                "model_context_window": 200000, "last_token_usage": {"input_tokens": used}, "total_token_usage": {"total_tokens": total}}}})
        rollout.write_text("\n".join(json.dumps(record) for record in records) + "\n")
        db = sqlite3.connect(root / "state_5.sqlite")
        db.execute("CREATE TABLE threads (id TEXT, rollout_path TEXT)")
        db.execute("INSERT INTO threads VALUES (?, ?)", (session, str(rollout)))
        db.commit(); db.close()
        result = telemetry.provider_telemetry("codex", session, self.home)
        self.assertEqual(result["status"], "reported")
        self.assertEqual(result["context"]["percent"], 90)
        self.assertEqual(result["context"]["capacityTokens"], 200000)
        self.assertAlmostEqual(result["tokensPerMinute"], 3000, delta=1)
        self.assertIsNone(result["costUsd"])
        records[-1]["payload"]["info"].pop("model_context_window")
        rollout.write_text("\n".join(json.dumps(record) for record in records) + "\n")
        self.assertIsNone(telemetry.provider_telemetry("codex", session, self.home)["context"])
        os.utime(rollout, (now - 3600, now - 3600))
        records[-1]["timestamp"] = iso(now - 3600)
        rollout.write_text("\n".join(json.dumps(record) for record in records) + "\n")
        self.assertEqual(telemetry.provider_telemetry("codex", session, self.home)["status"], "stale")

    def test_codex_malformed_payload_is_unknown_and_does_not_abort_inventory(self):
        session = str(uuid.uuid4())
        root = self.home / ".codex"
        rollout = root / "sessions" / "2026" / "10" / "21" / f"rollout-{session}.jsonl"
        rollout.parent.mkdir(parents=True)
        malformed = {"type": "event_msg", "timestamp": iso(time.time()), "payload": "malformed"}
        rollout.write_text(json.dumps(malformed) + "\n")
        db = sqlite3.connect(root / "state_5.sqlite")
        db.execute("CREATE TABLE threads (id TEXT, rollout_path TEXT)")
        db.execute("INSERT INTO threads VALUES (?, ?)", (session, str(rollout)))
        db.commit(); db.close()
        self.assertEqual(telemetry.provider_telemetry("codex", session, self.home)["status"], "unknown")
        valid = {"type": "event_msg", "timestamp": iso(time.time()), "payload": {"type": "token_count", "info": {
            "total_token_usage": {"total_tokens": 42}}}}
        rollout.write_text(json.dumps(malformed) + "\n" + json.dumps(valid) + "\n")
        result = telemetry.provider_telemetry("codex", session, self.home)
        self.assertEqual(result["status"], "reported")
        self.assertEqual(result["totalTokens"], 42)

    def test_claude_cost_deduplication_and_unknown_cost(self):
        session = str(uuid.uuid4())
        transcript = self.home / ".claude" / "projects" / "fixture" / f"{session}.jsonl"
        transcript.parent.mkdir(parents=True)
        now = time.time()
        def assistant(message, at, tokens):
            return {"type": "assistant", "timestamp": iso(at), "message": {"id": message, "usage": {"input_tokens": tokens, "output_tokens": 10}}}
        rows = [assistant("one", now - 20, 100), assistant("one", now - 20, 100), assistant("two", now - 5, 200),
                {"type": "cost-state", "sessionId": session, "hasUnknownModelCost": False, "totalCostUSD": 1.25}]
        transcript.write_text("\n".join(json.dumps(row) for row in rows) + "\n")
        result = telemetry.provider_telemetry("claude", session, self.home)
        self.assertEqual(result["status"], "reported")
        self.assertEqual(result["costUsd"], 1.25)
        self.assertIsNone(result["context"])
        self.assertAlmostEqual(result["tokensPerMinute"], 1280, delta=2)
        rows.append(assistant("three", now - 1, 30))
        transcript.write_text("\n".join(json.dumps(row) for row in rows) + "\n")
        self.assertIsNone(telemetry.provider_telemetry("claude", session, self.home)["costUsd"])
        rows.append({"type": "cost-state", "sessionId": session, "hasUnknownModelCost": True, "totalCostUSD": 1.5})
        transcript.write_text("\n".join(json.dumps(row) for row in rows) + "\n")
        self.assertIsNone(telemetry.provider_telemetry("claude", session, self.home)["costUsd"])
        self.assertEqual(telemetry.provider_telemetry("antigravity", session, self.home)["status"], "unsupported")
        self.assertEqual(telemetry.provider_telemetry("codex", str(uuid.uuid4()), self.home)["status"], "unknown")

    def test_usage_log_cost_deltas_and_rate_limit_metadata(self):
        now = time.time()
        rows = [
            {"type": "assistant", "timestamp": iso(now - 30), "model": "fixture-model", "cwd": "/fixture/project",
             "message": {"id": "message-one", "usage": {"input_tokens": 100, "output_tokens": 20}}},
            {"type": "assistant", "timestamp": iso(now - 30), "message": {"id": "message-one", "usage": {"input_tokens": 999, "output_tokens": 999}}},
            {"type": "assistant", "timestamp": iso(now - 20), "isSidechain": True,
             "message": {"id": "sidechain", "usage": {"input_tokens": 999, "output_tokens": 999}}},
            {"type": "cost-state", "timestamp": iso(now - 10), "hasUnknownModelCost": False, "totalCostUSD": 1.25},
            {"type": "cost-state", "timestamp": iso(now - 5), "hasUnknownModelCost": True, "totalCostUSD": 1.5},
            {"type": "cost-state", "timestamp": iso(now - 4), "hasUnknownModelCost": False, "totalCostUSD": 1.75},
            {"type": "cost-state", "timestamp": iso(now - 3), "hasUnknownModelCost": False, "totalCostUSD": 2.0},
        ]
        parsed = telemetry.parse_usage_log([json.dumps(row) for row in rows], "claude")
        costs = [sample["costUsd"] for sample in parsed["usageSamples"] if sample["costUsd"] is not None]
        self.assertEqual(costs, [1.25, 0.25], "Unknown cumulative cost intervals cannot be double-counted")
        token_sample = next(sample for sample in parsed["usageSamples"] if sample["totalTokens"] is not None)
        self.assertEqual(token_sample["totalTokens"], 120)
        self.assertEqual(token_sample["model"], "fixture-model")
        self.assertEqual(token_sample["project"], "/fixture/project")
        self.assertNotIn("sidechain", json.dumps(parsed))

        limited = telemetry.parse_usage_headers(None, 429)
        self.assertEqual(limited, {"limited": True})
        raw = "HTTP/1.1 429 Too Many Requests\nX-RateLimit-Remaining: 0\nRetry-After: 17\nAuthorization: secret\nCookie: secret"
        limited = telemetry.parse_usage_headers(raw)
        self.assertTrue(limited["limited"])
        self.assertEqual(limited["remaining"], 0)
        self.assertEqual(limited["retryAfter"], 17)
        self.assertNotIn("secret", json.dumps(limited))
        self.assertEqual(telemetry.rate_limit_from_items([{"type": "error", "data": {"code": "rate_limit"}}]), {"limited": True})
        nested = {"type": "provider.event", "data": {"payload": {"response": {"status": 429, "headers": {"X-RateLimit-Remaining": "2"}}}}}
        self.assertTrue(telemetry.rate_limit_from_items([nested])["limited"])

    def test_unknown_token_components_and_bounded_tail_sample_count(self):
        null_output = {"type": "usage", "timestamp": iso(100), "usage": {"input_tokens": 100, "output_tokens": None}}
        sample = telemetry._usage_sample(null_output, "claude")
        self.assertIsNone(sample["outputTokens"])
        self.assertIsNone(sample["totalTokens"])
        explicit = {"type": "usage", "timestamp": iso(100), "usage": {"input_tokens": 100, "output_tokens": None, "total_tokens": 100}}
        self.assertEqual(telemetry._usage_sample(explicit, "claude")["totalTokens"], 100)
        null_cache = {"type": "usage", "timestamp": iso(100), "usage": {"input_tokens": 100, "output_tokens": 20, "cache_creation_input_tokens": None}}
        self.assertIsNone(telemetry._usage_sample(null_cache, "claude")["totalTokens"])
        rows = [{"type": "usage", "timestamp": iso(1000 - index), "usage": {"input_tokens": 1, "output_tokens": 1}} for index in range(513)]
        samples = telemetry.usage_samples(rows, "claude")
        self.assertEqual(len(samples), 513, "The bounded input tail must not discard older usage samples")
        self.assertEqual({sample["totalTokens"] for sample in samples}, {2})

    def test_cumulative_resets_establish_new_baselines(self):
        now = time.time()
        def cost(at, value):
            return {"type": "cost-state", "timestamp": iso(at), "hasUnknownModelCost": False, "totalCostUSD": value}
        samples = telemetry.usage_samples([cost(now - 30, 100), cost(now - 20, 10), cost(now - 10, 20)], "claude")
        self.assertEqual([sample["costUsd"] for sample in samples], [100, 10])
        self.assertTrue(all(sample["partial"] for sample in samples))
        def cumulative(at, total):
            return {"type": "event_msg", "timestamp": iso(at), "payload": {"type": "token_count", "info": {"total_token_usage": {"total_tokens": total}}}}
        samples = telemetry.usage_samples([cumulative(now - 30, 100), cumulative(now - 20, 10), cumulative(now - 10, 20)], "claude")
        self.assertEqual([sample["totalTokens"] for sample in samples], [100, 10])
        self.assertTrue(all(sample["partial"] for sample in samples))

    def test_untimestamped_cost_state_preserves_unknown_interval(self):
        now = time.time()
        def cost(at, value):
            row = {"type": "cost-state", "hasUnknownModelCost": False, "totalCostUSD": value}
            if at is not None:
                row["timestamp"] = iso(at)
            return row
        samples = telemetry.usage_samples([cost(None, 1.25), cost(now - 10, 2.0), cost(now - 5, 2.5)], "claude")
        self.assertEqual([sample["costUsd"] for sample in samples], [0.5])
        self.assertTrue(samples[0]["partial"], "The untimestamped cumulative interval cannot be silently skipped")

    def test_tail_truncation_establishes_cumulative_baselines(self):
        now = time.time()
        def cumulative(at, total):
            return {"type": "event_msg", "timestamp": iso(at), "payload": {"type": "token_count", "info": {"total_token_usage": {"total_tokens": total}}}}
        def cost(at, value):
            return {"type": "cost-state", "timestamp": iso(at), "hasUnknownModelCost": False, "totalCostUSD": value}
        rows = [cumulative(now - 40, 10000), cost(now - 30, 100), cumulative(now - 20, 10100), cost(now - 10, 100.50)]
        path = self.home / "truncated.jsonl"
        filler = json.dumps({"type": "filler", "data": "x" * (telemetry.MAX_TAIL + 1000)})
        path.write_text(filler + "\n" + "\n".join(json.dumps(row) for row in rows) + "\n")
        samples = telemetry.usage_samples(list(telemetry.tail_json(path)), "claude")
        self.assertEqual([sample["totalTokens"] for sample in samples if sample["totalTokens"] is not None], [100])
        self.assertEqual([sample["costUsd"] for sample in samples if sample["costUsd"] is not None], [0.5])
        path.write_text(filler + "\n" + "\n".join(json.dumps(row) for row in rows[2:]) + "\n")
        self.assertEqual(telemetry.usage_samples(list(telemetry.tail_json(path)), "claude"), [])
        for discarded in ("not-json", "x" * 256001):
            path.write_text(json.dumps(rows[0]) + "\n" + discarded + "\n" + json.dumps(rows[2]) + "\n")
            samples = telemetry.usage_samples(list(telemetry.tail_json(path)), "claude")
            self.assertEqual([sample["totalTokens"] for sample in samples if sample["totalTokens"] is not None], [10000])

    def test_hook_events_are_minimal_and_deduplicated(self):
        script = self.home / "hook.py"
        shutil.copy2(ROOT / "electron" / "session-hook.py", script)
        session, prompt = str(uuid.uuid4()), str(uuid.uuid4())
        payload = {"session_id": session, "prompt_id": prompt, "hook_event_name": "Stop", "last_assistant_message": "private response text"}
        for _ in range(2):
            subprocess.run([sys.executable, str(script), "claude", "hook"], input=json.dumps(payload), text=True, check=True,
                           env={**os.environ, "HOME": str(self.home)})
        lines = (self.home / "events.jsonl").read_text().splitlines()
        self.assertEqual(len(lines), 1)
        self.assertEqual(json.loads(lines[0])["session"], session)
        self.assertNotIn("private response text", lines[0])
        codex = {"type": "agent-turn-complete", "thread-id": session, "turn-id": prompt,
                 "input-messages": ["private prompt"], "last-assistant-message": "private answer"}
        for _ in range(2):
            subprocess.run([sys.executable, str(script), "codex", "notify", "PROFILE=", json.dumps(codex)], text=True, check=True,
                           env={**os.environ, "HOME": str(self.home), "CODEX_HOME": str(self.home / ".codex")})
        lines = (self.home / "events.jsonl").read_text().splitlines()
        self.assertEqual(len(lines), 2)
        self.assertNotIn("private prompt", "\n".join(lines))
        self.assertNotIn("private answer", "\n".join(lines))


if __name__ == "__main__":
    unittest.main()
