# Deployed v1 SQLite baseline

`deployed.sqlite3` and `expected.json` were captured from the actual Python journal at `08c26e65edc47968a8c848253e49ab9dd792a08f` (AgentC2 v0.4.9). The capture used fixed timestamps and synthetic IDs, commands, and text; no provider process or user data was involved. The database contains a waiting session with a pending approval, a dispatching receipt and an older unknown receipt, plus a stopped session whose transcript was pruned without removing receipts. The expected JSON records Python's readback, including a two-event page and non-ASCII content.

To reproduce the capture without overwriting the checked-in fixture, extract the exact deployed modules into a temporary directory:

```sh
tmp=$(mktemp -d)
git archive 08c26e6 electron/chat_journal.py electron/chat_protocol.py electron/chat-protocol.json | tar -x -C "$tmp"
PYTHONPATH="$tmp/electron" python3 tests/fixtures/chat-journal-v1/capture.py "$tmp/result"
```

Treat both checked-in files as frozen. Do not regenerate them to pass a test. The Rust tests use disposable, explicitly synthetic schema variants for the two optional columns; those variants are not claimed to be snapshots from earlier releases. Live ownership and upgrade behavior remain covered by the separate [deployed worker fixture](<tests/fixtures/chat-upgrade.md>).
