"""One-time capture with PYTHONPATH set to the deployed electron source (see README)."""

import itertools
import json
from pathlib import Path
import sqlite3
import tempfile

import chat_journal
from chat_protocol import CONTRACT


def command(number, operation, payload, session=None):
    value = dict(protocolVersion=1, commandId=f"00000000-0000-4000-8000-{number:012d}", operation=operation, payload=payload)
    if session:
        value["sessionId"] = session
    return value


def create(journal, number, title):
    value = command(number, "create", dict(provider="codex", cwd="/tmp/fixture", title=title, roeProfile="gated", managedName=f"hq-{number:012x}", model="fixture-model"))
    caps = dict(provider="codex", version="0.163.0", status="supported", reason=None,
                **{key: key not in ("forks", "attachments") for key in CONTRACT["capabilities"]})
    receipt, fresh = journal.accept(value, caps)
    assert fresh
    session = receipt["sessionId"]
    native = f"fixture-native-{number}"
    journal.command_state(value["commandId"], "dispatching")
    journal.command_state(value["commandId"], "completed", dict(providerSessionId=native))
    journal.set_provider_session(session, native)
    journal.append(session, "session.updated", dict(state="idle", detail="Ready"))
    return session


def capture(output):
    output.mkdir(exist_ok=True)
    path = output / "deployed.sqlite3"
    if path.exists() or (output / "expected.json").exists():
        raise FileExistsError("Capture into an empty directory, not over the deployed fixture")
    ticks = itertools.count()
    chat_journal.now = lambda: f"2026-01-01T00:00:00.{next(ticks):03d}Z"
    with tempfile.TemporaryDirectory() as directory:
        journal = chat_journal.Journal(directory)
        active = create(journal, 1, "Pending café 界")
        uncertain = command(2, "send", dict(text='Synthetic café 界 🦀\n"quote"'), active)
        journal.accept(uncertain)
        journal.command_state(uncertain["commandId"], "dispatching")
        journal.command_state(uncertain["commandId"], "unknown", error="Fixture lost acknowledgement")
        journal.append(active, "turn.completed", dict(outcome="completed", detail=""), "old-turn")
        pending = command(3, "send", dict(text="Synthetic pending approval"), active)
        journal.accept(pending)
        journal.command_state(pending["commandId"], "dispatching")
        journal.append(active, "approval.requested", dict(requestId="fixture-approval", action="Write", detail="Synthetic review"), "turn-two", "item-two")
        pruned = create(journal, 4, "Pruned fixture")
        stop = command(5, "stop", {}, pruned)
        journal.accept(stop)
        journal.command_state(stop["commandId"], "dispatching")
        journal.append(pruned, "session.updated", dict(state="stopped", detail="Stopped"))
        journal.command_state(stop["commandId"], "completed")
        journal.prune_transcript(pruned)
        expected = dict(
            active=dict(history=journal.history(active), firstPage=journal.history(active, limit=2), requests=journal.pending_requests(active)),
            pruned=dict(history=journal.history(pruned), stopReceipt=journal.receipt(stop["commandId"])),
            uncertainCommand=uncertain,
        )
        with sqlite3.connect(path) as frozen:
            journal.db.backup(frozen)
            frozen.execute("PRAGMA journal_mode=DELETE")
        frozen.close()
        journal.close()
    (output / "expected.json").write_text(json.dumps(expected, ensure_ascii=False, indent=2, sort_keys=True) + "\n", encoding="utf-8")


if __name__ == "__main__":
    import sys

    capture(Path(sys.argv[1]))
