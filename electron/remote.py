"""Ephemeral SSH entrypoint; structured chat deploys a private persistent worker."""

import base64
import getpass
import hashlib
import fcntl
import json
import math
import os
import pwd
from pathlib import Path
import re
import shlex
import shutil
import sqlite3
import socket
import subprocess
import sys
import stat
import tempfile
from contextlib import closing, contextmanager
import time
import uuid


HOME = Path.home()
# Standalone provider installers use user-local directories that noninteractive
# SSH sessions may omit. Keep explicitly configured executables first.
os.environ["PATH"] = os.pathsep.join([os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"), str(HOME / ".local" / "bin"), str(HOME / ".opencode" / "bin")])
PROVIDERS = {"codex": "codex", "claude": "claude", "antigravity": "agy", "opencode": "opencode"}
SESSION_PROVIDERS = {*PROVIDERS, "terminal"}
PERMISSION_FLAGS = {
    "codex": "--dangerously-bypass-approvals-and-sandbox",
    "claude": "--dangerously-skip-permissions",
    "antigravity": "--dangerously-skip-permissions",
    "opencode": "--auto",
}
ID_RE = re.compile(r"^[a-zA-Z0-9_-]{6,100}$")
TMUX_RE = re.compile(r"^hq-[a-f0-9]{12}$")
SESSION_RE = re.compile(r"^[A-Za-z0-9_.:-]{1,80}$")
HOOK_ROOT = HOME / ".cache" / "agent-hq"


@contextmanager
def cleanup_lock():
    descriptor = os.open(HOME / ".agentc2-history.lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    with os.fdopen(descriptor, "w") as lock:
        info = os.fstat(lock.fileno())
        if info.st_uid != os.getuid() or info.st_nlink != 1 or not stat.S_ISREG(info.st_mode):
            raise ValueError("Shared cleanup lock is unsupported")
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise ValueError("Another AgentC2 launch or history operation is running; retry after it finishes")
        yield


def session_events(name):
    if not TMUX_RE.fullmatch(name):
        return []
    try:
        lines = (HOOK_ROOT / name / "events.jsonl").read_text().splitlines()[-128:]
        return [item for line in lines if isinstance((item := json.loads(line)), dict)]
    except (OSError, ValueError):
        return []


def hook_arguments(provider, name, payload):
    preset = payload.get("preset")
    enabled = preset.get("attentionHooks", False) if preset else True
    gated_claude = provider == "claude" and payload.get("roeProfile") == "gated" and not payload.get("agentId")
    if not enabled or provider not in ("codex", "claude") or payload.get("agentId") or not payload.get("hookSource"):
        return ["--settings", json.dumps({"permissions": {"ask": ["Bash", "Edit", "Write", "NotebookEdit"]}})] if gated_claude else []
    directory = HOOK_ROOT / name
    directory.mkdir(parents=True, mode=0o700, exist_ok=True)
    directory.chmod(0o700)
    script = directory / "hook.py"
    descriptor = os.open(script, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | os.O_NOFOLLOW, 0o600)
    with os.fdopen(descriptor, "w", encoding="utf-8") as output:
        output.write(payload["hookSource"])
    script.chmod(0o600)
    if provider == "codex":
        # An explicitly configured notify override wins over our adapter.
        if "notify=" in (preset or {}).get("args", "").replace(" ", ""):
            return []
        args = shlex.split((preset or {}).get("args", ""))
        profile = next((args[index + 1] for index, arg in enumerate(args[:-1]) if arg in ("-p", "--profile")), "")
        return ["-c", "notify=" + json.dumps(["python3", str(script), provider, "notify", "PROFILE=" + profile])]
    command = shlex.join(["python3", str(script), provider, "hook"])
    hooks = {event: [{"hooks": [{"type": "command", "command": command, "timeout": 310 if event == "PermissionRequest" else 5}]}] for event in ("Stop", "StopFailure", "PermissionRequest", "UserPromptSubmit", "PostToolUse", "PostToolUseFailure")}
    hooks["Notification"] = [{"matcher": "permission_prompt|elicitation_dialog", "hooks": [{"type": "command", "command": command, "timeout": 5}]}]
    hooks["PreToolUse"] = [{"matcher": "AskUserQuestion", "hooks": [{"type": "command", "command": command, "timeout": 5}]}]
    settings = {"hooks": hooks}
    if gated_claude:
        settings["permissions"] = {"ask": ["Bash", "Edit", "Write", "NotebookEdit"]}
    return ["--settings", json.dumps(settings)]


def run(args, timeout=15):
    try:
        return subprocess.run(args, text=True, capture_output=True, timeout=timeout, check=False)
    except FileNotFoundError:
        return subprocess.CompletedProcess(args, 127, "", f"Command not found: {args[0]}")
    except subprocess.TimeoutExpired:
        return subprocess.CompletedProcess(args, 124, "", f"Command timed out: {args[0]}")


def iso_from_epoch(value):
    try:
        return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(float(value)))
    except (TypeError, ValueError, OverflowError):
        return None


def normalize_time(value):
    if isinstance(value, str):
        return value
    if isinstance(value, (int, float)):
        return iso_from_epoch(value / 1000 if value > 100_000_000_000 else value)
    return None


def codex_sessions():
    db = HOME / ".codex" / "state_5.sqlite"
    if not db.exists():
        return []
    rows = []
    try:
        with closing(sqlite3.connect(f"file:{db}?mode=ro", uri=True, timeout=2)) as conn:
            conn.row_factory = sqlite3.Row
            rows = conn.execute(
                "SELECT id, title, cwd, updated_at_ms, archived FROM threads "
                "ORDER BY updated_at_ms DESC"
            ).fetchall()
    except sqlite3.Error:
        return []
    return [
        {
            "key": f"codex:{r['id']}",
            "provider": "codex",
            "id": r["id"],
            "title": (r["title"] or "Codex conversation")[:120],
            "cwd": r["cwd"] or "",
            "updatedAt": iso_from_epoch((r["updated_at_ms"] or 0) / 1000),
            "state": "archived" if r["archived"] else "saved",
            "kind": "conversation",
            "canResume": True,
        }
        for r in rows
    ]


def claude_title_and_cwd(path):
    title = None
    cwd = None
    try:
        with path.open("r", encoding="utf-8", errors="replace") as stream:
            for index, line in enumerate(stream):
                if index >= 250 or (title and cwd):
                    break
                try:
                    item = json.loads(line)
                except json.JSONDecodeError:
                    continue
                cwd = cwd or item.get("cwd")
                if item.get("type") != "user" or title:
                    continue
                message = item.get("message") or {}
                content = message.get("content", "")
                if isinstance(content, list):
                    content = " ".join(
                        part.get("text", "") for part in content
                        if isinstance(part, dict) and part.get("type") == "text"
                    )
                if isinstance(content, str):
                    title = " ".join(content.split())[:120] or None
    except OSError:
        pass
    return title, cwd


def claude_sessions():
    root = HOME / ".claude" / "projects"
    result = {}
    if root.exists():
        for path in root.glob("**/*.jsonl"):
            session_id = path.stem
            if not ID_RE.fullmatch(session_id):
                continue
            try:
                modified = path.stat().st_mtime
            except OSError:
                continue
            title, cwd = claude_title_and_cwd(path)
            result[session_id] = {
                "key": f"claude:{session_id}",
                "provider": "claude",
                "id": session_id,
                "title": title or f"Claude conversation {session_id[:8]}",
                "cwd": cwd or "",
                "updatedAt": iso_from_epoch(modified),
                "state": "saved",
                "kind": "conversation",
                "canResume": True,
            }
    active = run(["claude", "agents", "--json"], timeout=12)
    if active.returncode == 0:
        try:
            agents = json.loads(active.stdout)
            for agent in agents:
                session_id = agent.get("sessionId") or agent.get("id")
                if not session_id or not ID_RE.fullmatch(session_id):
                    continue
                entry = result.get(session_id, {
                    "key": f"claude:{session_id}", "provider": "claude",
                    "id": session_id, "title": agent.get("name") or "Claude agent",
                    "cwd": agent.get("cwd") or "", "updatedAt": normalize_time(agent.get("startedAt")),
                    "kind": "background", "canResume": True,
                })
                entry["state"] = agent.get("state") or "live"
                # Native Claude kinds are not AgentC2 inventory kinds. Keep
                # external interactive sessions resumable without granting
                # managed-session controls or invalidating the host cache.
                entry["kind"] = {"interactive": "conversation", "background": "background"}.get(agent.get("kind"), entry["kind"])
                entry["agentId"] = agent.get("id")
                result[session_id] = entry
        except (ValueError, TypeError):
            pass
    return list(result.values())


def antigravity_sessions():
    # CLI 1.4.x stores one SQLite trajectory per conversation. Older layouts
    # used protobuf files under a different directory. Neither is a complete
    # deletion contract: the picker also updates provider-managed references.
    locations = (
        (HOME / ".gemini" / "antigravity-cli" / "conversations", "*.db", True),
        (HOME / ".gemini" / "antigravity" / "conversations", "*.pb", False),
    )
    result = {}
    for root, pattern, sqlite_layout in locations:
        if not root.is_dir() or root.is_symlink():
            continue
        for path in root.glob(pattern):
            session_id = path.stem
            if session_id in result or not ID_RE.fullmatch(session_id) or path.is_symlink():
                continue
            try:
                if not path.is_file():
                    continue
                if sqlite_layout:
                    with path.open("rb") as stream:
                        if stream.read(16) != b"SQLite format 3\0":
                            continue
                modified = path.stat().st_mtime
            except OSError:
                continue
            result[session_id] = {
                "key": f"antigravity:{session_id}",
                "provider": "antigravity",
                "id": session_id,
                "title": f"Antigravity conversation {session_id[:8]}",
                "cwd": "",
                "updatedAt": iso_from_epoch(modified),
                "state": "saved",
                "kind": "conversation",
                "canResume": True,
            }
    return list(result.values())


def opencode_database():
    return Path(os.environ.get("XDG_DATA_HOME") or HOME / ".local" / "share") / "opencode" / "opencode.db"


def opencode_sessions():
    database = opencode_database()
    if not database.is_file() or database.is_symlink():
        return []
    try:
        sessions = {}
        with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True, timeout=2)) as connection:
            connection.row_factory = sqlite3.Row
            tables = {row[0] for row in connection.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            # V2 keeps the legacy table during migration. Prefer migrated IDs.
            for table in ("session", "session_v2"):
                if table not in tables:
                    continue
                rows = connection.execute(f"SELECT id, title, directory, time_updated FROM {table} WHERE parent_id IS NULL ORDER BY time_updated DESC LIMIT 400").fetchall()
                for row in rows:
                    if isinstance(row["id"], str) and re.fullmatch(r"ses_[A-Za-z0-9_-]{1,96}", row["id"]):
                        sessions[row["id"]] = {"key": "opencode:" + row["id"], "id": row["id"], "provider": "opencode", "title": str(row["title"] or "OpenCode session")[:150], "cwd": row["directory"], "updatedAt": normalize_time(row["time_updated"]), "state": "saved", "kind": "conversation", "canResume": True, "canAttach": False}
        return list(sessions.values())
    except (OSError, sqlite3.Error, ValueError):
        return []


def tmux_option(name, option):
    value = run(["tmux", "show-options", "-qv", "-t", name, option], timeout=3)
    return value.stdout.strip() if value.returncode == 0 else ""


def tmux_sessions():
    result = []
    listed = run([
        "tmux", "list-sessions", "-F",
        "#{session_name}\t#{session_created}\t#{session_attached}\t#{pane_current_command}\t#{pane_current_path}\t#{pane_dead}\t#{pane_dead_status}\t#{session_activity}\t#{pane_pid}\t#{@hq_process_exit}",
    ], timeout=5)
    if listed.returncode != 0:
        return result
    for line in listed.stdout.splitlines():
        fields = line.split("\t")
        if len(fields) < 5:
            continue
        name, created, attached, command, cwd = fields[:5]
        managed = bool(TMUX_RE.fullmatch(name)) and tmux_option(name, "@hq_provider") in SESSION_PROVIDERS
        provider = tmux_option(name, "@hq_provider") if managed else {
            "agy": "antigravity", "codex": "codex", "claude": "claude", "opencode": "opencode", "opencode.exe": "opencode"
        }.get(command)
        if provider not in SESSION_PROVIDERS:
            continue
        title = tmux_option(name, "@hq_title") if managed else name
        dead = len(fields) > 5 and fields[5] == "1"
        exit_code = int(fields[6]) if dead and len(fields) > 6 and fields[6].isdigit() else None
        if dead and managed and exit_code is None and len(fields) > 9:
            # Some tmux builds can retain a dead pane without its wait status.
            # Our launch wrapper records the actual child result before exit.
            # Match the pane's process ID so a respawn cannot reuse old evidence.
            recorded = re.fullmatch(r"([0-9]+):([0-9]+)", fields[9])
            if recorded and recorded[1] == fields[8] and 0 <= int(recorded[2]) <= 255:
                exit_code = int(recorded[2])
        output = run(["tmux", "capture-pane", "-p", "-J", "-t", name, "-S", "-40"], timeout=3)
        events = session_events(name) if managed else []
        provider_session = next((event.get("session") for event in reversed(events)
                                 if event.get("source") == provider and isinstance(event.get("session"), str)), None)
        result.append({
            "key": f"tmux:{name}", "provider": provider, "id": name,
            "title": title or name,
            "cwd": tmux_option(name, "@hq_cwd") if managed else cwd,
            "updatedAt": iso_from_epoch(fields[7] if len(fields) > 7 else created),
            "startedAt": iso_from_epoch(created),
            "processId": fields[8] if len(fields) > 8 and fields[8].isdigit() else None,
            "processRole": "terminal_wrapper",
            "state": "exited" if dead else "live", "kind": "managed" if managed else "external-tmux",
            "managed": managed, "attached": attached != "0", "canAttach": True,
            "canInterrupt": managed and not dead, "canStop": managed,
            "exitCode": exit_code, "outputTail": output.stdout[-12000:],
            "presetName": tmux_option(name, "@hq_preset") if managed else "",
            "presetId": tmux_option(name, "@hq_preset_id") if managed else "",
            "roeProfile": (tmux_option(name, "@hq_roe") or "unknown") if managed else "unknown",
            "worktreeOperation": tmux_option(name, "@hq_worktree") if managed else "",
            "events": events,
            "providerSessionId": provider_session,
            "telemetry": provider_telemetry(provider, provider_session, HOME),
        })
    return result


def unmanaged_processes(worker_pid=None):
    listed = run(["ps", "-eo", "pid=,ppid=,comm=,tty="], timeout=5)
    if listed.returncode != 0:
        return []
    processes = {}
    for line in listed.stdout.splitlines():
        fields = line.strip().split(None, 3)
        if len(fields) == 4:
            try:
                processes[int(fields[0])] = (int(fields[1]), fields[2], fields[3])
            except ValueError:
                pass

    def inside_tmux(pid):
        seen = set()
        while pid in processes and pid not in seen:
            seen.add(pid)
            parent, command, _ = processes[pid]
            if command.startswith("tmux") or pid == worker_pid:
                return True
            pid = parent
        return False

    result = []
    for pid, (_, command, tty) in processes.items():
        provider = {"codex": "codex", "claude": "claude", "agy": "antigravity", "opencode": "opencode", "opencode.exe": "opencode"}.get(command)
        if not provider or inside_tmux(pid):
            continue
        result.append({
            "key": f"process:{pid}", "provider": provider, "id": str(pid),
            "title": f"{provider.title()} process {pid}",
            "cwd": "", "updatedAt": None, "state": "live",
            "kind": "unmanaged", "tty": tty, "canAttach": False,
            "canResume": False,
        })
    return result



def chat_inventory_events(journal_events, chat):
    """Translate confirmed chat lifecycle evidence for existing fleet policies."""
    events, tool_inputs = [], {}
    for event in journal_events:
        kind, data = None, event["data"]
        if event["type"] in ("approval.requested", "question.requested"):
            kind = "input"
        elif event["type"] == "turn.completed":
            kind = "completed" if data["outcome"] in ("completed", "interrupted") else "failed"
        elif event["type"] == "session.updated" and data["state"] == "running":
            kind = "working"
        elif event["type"] == "tool.completed":
            kind = "tool_failed" if data["isError"] else "tool_ok"
        if event["type"] == "tool.started":
            tool_inputs[event["itemId"]] = (data["name"], data["input"])
        if kind:
            normalized = {"id": hashlib.sha256((chat["id"] + ":" + str(event["sequence"])).encode()).hexdigest()[:32], "at": event["timestamp"], "kind": kind, "source": chat["provider"], "requestId": data.get("requestId"), "session": chat["providerSessionId"]}
            if kind == "tool_failed" and event["itemId"] in tool_inputs:
                normalized.update(failureSignature=hashlib.sha256(json.dumps(tool_inputs[event["itemId"]]).encode()).hexdigest()[:32], failureLabel=data["name"][:80] + " tool failed")
            events.append(normalized)
    return events


CHAT_USAGE_HISTORY_MAX_PAGES = 4
CHAT_USAGE_HISTORY_MAX_EVENTS = 400
CHAT_USAGE_HISTORY_MAX_BYTES = 4 * 1024 * 1024


def chat_usage_history(payload, chat, latest):
    """Collect retained usage metadata without an unbounded v1 transcript scan.

    Deployed v1 workers have no metadata-only action. Their history responses
    already have a per-page wire-byte limit; these aggregate caps bound the
    number of full-event pages read for one chat. An incomplete scan is marked
    partial by chat_usage_samples rather than presented as complete history.
    """
    events, models = [], {}
    after = 0
    complete = True
    pages = event_count = byte_count = 0
    while True:
        if pages >= CHAT_USAGE_HISTORY_MAX_PAGES or event_count >= CHAT_USAGE_HISTORY_MAX_EVENTS or byte_count >= CHAT_USAGE_HISTORY_MAX_BYTES:
            complete = False
            break
        page = chat_remote({**payload, "request": {"protocolVersion": 1, "action": "history", "sessionId": chat["id"], "after": after, "limit": 100}})
        pages += 1
        page_events = page.get("events")
        overflow = not isinstance(page_events, list) or len(page_events) > CHAT_USAGE_HISTORY_MAX_EVENTS - event_count
        if not overflow and any(not isinstance(event, dict) for event in page_events):
            overflow = True
        page_bytes = 0
        if not overflow:
            try:
                page_bytes = len(json.dumps(page, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False).encode())
            except (TypeError, ValueError):
                overflow = True
            if not overflow and page_bytes > CHAT_USAGE_HISTORY_MAX_BYTES - byte_count:
                overflow = True
        if overflow:
            complete = False
            break
        event_count += len(page_events)
        byte_count += page_bytes
        events.extend(event for event in page_events if event.get("type") in ("usage.updated", "session.updated"))
        page_models = page.get("usageModels")
        if isinstance(page_models, dict):
            models.update(page_models)
        complete = complete and not page.get("truncated") and page.get("retainedFrom") == 1
        cursor = page.get("cursor", after)
        if cursor >= latest or not page.get("hasMore"):
            complete = complete and cursor >= latest
            break
        if cursor <= after:
            complete = False
            break
        after = cursor
    return events, models, complete


def chat_usage_samples(journal_events, chat, page, complete=False):
    """Turn cumulative v1 usage events into conservative per-model deltas.

    New workers optionally provide usageModels keyed by event sequence. Deployed
    v1 workers only provide model-change details; without retained evidence the
    model remains unknown rather than being guessed from the current session.
    """
    usage_events = [event for event in journal_events if event.get("type") == "usage.updated"]
    if not usage_events:
        return []
    prefix = "Model changed to "
    switches = []
    for event in journal_events:
        if event.get("type") == "session.updated":
            detail = (event.get("data") or {}).get("detail") or ""
            if isinstance(detail, str) and detail.startswith(prefix):
                switches.append((event["sequence"], detail[len(prefix):]))
    known_models = page.get("usageModels") or {}
    if not isinstance(known_models, dict):
        known_models = {}

    def model_at(event):
        sequence = event["sequence"]
        if str(sequence) in known_models:
            return known_models[str(sequence)] or "unknown"
        if sequence in known_models:
            return known_models[sequence] or "unknown"
        previous = [model for at, model in switches if at < sequence]
        if previous:
            return previous[-1] or "unknown"
        return "unknown"

    def metric(value):
        return value if isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value) and value >= 0 else None

    metrics = ("inputTokens", "outputTokens", "totalTokens", "costUsd")
    previous, samples = {}, []
    baseline_unknown = set(metrics)
    partial = not complete
    for index, event in enumerate(usage_events):
        values = event.get("data") or {}
        deltas = {}
        for key in metrics:
            current = metric(values.get(key))
            old = previous.get(key)
            if current is None:
                previous[key] = None
                baseline_unknown.add(key)
                deltas[key] = None
                partial = True
                continue
            if key in baseline_unknown:
                previous[key] = current
                baseline_unknown.remove(key)
                deltas[key] = current if index == 0 and complete else None
                if index != 0 or not complete:
                    partial = True
                continue
            if current < old:
                # A reset is a new baseline, not a full cumulative delta.
                previous[key] = current
                deltas[key] = None
                partial = True
                continue
            deltas[key] = current - old
            previous[key] = current
        if not any(value is not None for value in deltas.values()):
            continue
        if index and not any(deltas.values()):
            continue
        sample = {
            "at": event["timestamp"], "provider": chat["provider"],
            "model": model_at(event),
            **{key: deltas[key] for key in metrics},
        }
        if partial:
            sample["partial"] = True
        samples.append(sample)
    return samples


def require_tmux(payload=None):
    if shutil.which("tmux"):
        return
    location = "this computer (the default WSL distribution on Windows)" if (payload or {}).get("localHost") else "the execution host"
    raise ValueError(f"tmux is required on {location}. Install tmux (Debian/Ubuntu: sudo apt install tmux; macOS: brew install tmux), then refresh and retry.")


def inventory(payload=None):
    require_tmux(payload)
    sessions = (
        tmux_sessions() + codex_sessions()
        + claude_sessions() + antigravity_sessions() + opencode_sessions()
    )
    worker_pid = None
    if payload and (HOME / ".cache" / "agentc2" / "chat-v1" / "worker.sock").exists():
        worker_pid = chat_remote({**payload, "request": {"protocolVersion": 1, "action": "health"}})["pid"]
        chats = chat_remote({**payload, "request": {"protocolVersion": 1, "action": "list"}})
        by_name = {session["id"]: session for session in sessions if session.get("kind") == "managed"}
        for chat in chats:
            name = chat.get("managedName")
            if not name or not TMUX_RE.fullmatch(name):
                continue
            session = by_name.get(name)
            if session is None:
                session = {"key": "tmux:" + name, "id": name, "kind": "managed", "managed": True}
                sessions.append(session)
            page = chat_remote({**payload, "request": {"protocolVersion": 1, "action": "history", "sessionId": chat["id"], "after": 0, "limit": 1}})
            latest = page["latestCursor"]
            history_after = max(0, latest - 60)
            page = chat_remote({**payload, "request": {"protocolVersion": 1, "action": "history", "sessionId": chat["id"], "after": history_after, "limit": 100}})
            usage_events, usage_models, usage_complete = chat_usage_history(payload, chat, latest)
            events = chat_inventory_events(page["events"], chat)
            session.update({"transport": "chat", "chatSessionId": chat["id"], "providerSessionId": chat["providerSessionId"], "provider": chat["provider"], "cwd": chat["cwd"], "title": chat["title"], "roeProfile": chat["roeProfile"], "state": "waiting_for_input" if chat["state"] == "waiting" else "exited" if chat["state"] in ("stopped", "failed") else "live", "chatState": chat["state"], "updatedAt": chat["updatedAt"], "startedAt": chat["createdAt"], "canAttach": True, "canStop": chat["canStop"] and chat["state"] != "stopped", "canInterrupt": chat["canStop"] and chat["state"] in ("running", "waiting") and chat["capabilities"]["interrupt"], "canResume": chat["state"] in ("stopped", "failed", "unknown") and bool(chat["providerSessionId"]) and chat["capabilities"]["resume"], "events": events, "outputTail": "", "exitCode": None, "model": chat.get("model")})
            usage = next((event for event in reversed(usage_events) if event["type"] == "usage.updated"), None)
            values = usage["data"] if usage else {}
            used, capacity = values.get("contextUsedTokens"), values.get("contextCapacityTokens")
            session["telemetry"] = {"status": "reported" if usage else "unknown", "sampledAt": usage["timestamp"] if usage else None, "source": "structured-chat", "context": {"usedTokens": used, "capacityTokens": capacity, "percent": min(100, used * 100 / capacity)} if used is not None and capacity else None, "totalTokens": values.get("totalTokens"), "tokensPerMinute": None, "costUsd": values.get("costUsd"), "costBasis": "provider estimate" if values.get("costUsd") is not None else None}
            rate_limit = rate_limit_from_items(page["events"])
            if rate_limit:
                session["telemetry"]["rateLimit"] = rate_limit
            if usage:
                session["_usageSamples"] = chat_usage_samples(usage_events, chat, {"usageModels": usage_models}, usage_complete)
            session["resolvedRequestIds"] = [event["data"]["requestId"] for event in page["events"] if event["type"] == "request.resolved"]
            if chat["state"] in ("starting", "unknown"):
                session["state"] = chat["state"]
    sessions += unmanaged_processes(worker_pid)
    sessions.sort(key=lambda s: str(s.get("updatedAt") or ""), reverse=True)
    repositories = {}
    for session in sessions:
        if "telemetry" not in session:
            provider_session = session.get("providerSessionId")
            if not provider_session and session.get("kind") in ("conversation", "background"):
                provider_session = session.get("id")
            session["telemetry"] = provider_telemetry(session.get("provider"), provider_session, HOME)
        telemetry = session.get("telemetry")
        samples = list(telemetry.pop("usageSamples", []) or []) if isinstance(telemetry, dict) else []
        samples += list(session.pop("_usageSamples", []) or [])
        if samples:
            session["usageSamples"] = samples
        for sample in samples:
            if not isinstance(sample, dict):
                continue
            if not sample.get("project"):
                sample["project"] = session.get("cwd") or ""
            if not isinstance(sample.get("model"), str) or not sample["model"].strip():
                sample["model"] = "unknown"
        if "roeProfile" not in session:
            session["roeProfile"] = "unknown"
        cwd = session.get("cwd")
        if not cwd or session.get("kind") == "conversation":
            continue
        if cwd not in repositories and len(repositories) < 16:
            info = run(["git", "-C", cwd, "rev-parse", "--show-toplevel", "--abbrev-ref", "HEAD", "HEAD"], timeout=0.5)
            lines = info.stdout.strip().splitlines()
            repositories[cwd] = {"repository": lines[0], "branch": lines[1], "headCommit": lines[2]} if info.returncode == 0 and len(lines) == 3 else {"repository": None, "branch": None, "headCommit": None}
        session.update(repositories.get(cwd, {}))
    return {"host": socket.gethostname(), "user": getpass.getuser(), "sessions": sessions}


def resource_constraints(proc_root="/proc", cgroup_root="/sys/fs/cgroup"):
    """Read pressure and effective cgroup-v2 ancestor limits without mutation."""
    proc, root = Path(proc_root), Path(cgroup_root)
    def pressure(directory):
        result = {}
        for resource in ("cpu", "memory", "io"):
            source = directory / (resource + ".pressure") if directory != proc / "pressure" else directory / resource
            try:
                result[resource] = {parts[0]: {key: float(value) for key, value in (part.split("=", 1) for part in parts[1:])}
                                    for parts in (line.split() for line in source.read_text().splitlines()) if parts}
            except (OSError, ValueError, IndexError):
                result[resource] = None
        return result
    result = {"status": "unknown", "version": None, "reason": None, "memoryLimitBytes": None,
              "memoryHeadroomBytes": None, "memoryLimitStatus": "unknown", "cpuLimitCores": None,
              "cpuLimitStatus": "unknown", "pressure": pressure(proc / "pressure"), "groupPressure": None}
    if not (root / "cgroup.controllers").exists():
        result.update(status="unsupported", reason="cgroup v2 is unavailable; host pressure may still be reported")
        return result
    try:
        membership = next(line[3:] for line in (proc / "self" / "cgroup").read_text().splitlines() if line.startswith("0::"))
        if not membership.startswith("/") or ".." in Path(membership).parts:
            raise ValueError("Unresolvable cgroup membership")
        group = root / membership.lstrip("/")
        if not group.is_dir():
            raise ValueError("Cgroup membership is outside the mounted hierarchy")
        result.update(status="reported", version=2, groupPressure=pressure(group))
        memory_limits, headrooms, cpu_limits = [], [], []
        memory_known, cpu_known = True, True
        # Include the mounted root, without reading limits from its parents.
        ancestors = [group, *group.parents]
        for ancestor in ancestors[:ancestors.index(root) + 1]:
            try:
                maximum = (ancestor / "memory.max").read_text().strip()
                if maximum != "max":
                    limit = int(maximum)
                    memory_limits.append(limit)
                    headrooms.append(max(0, limit - int((ancestor / "memory.current").read_text().strip())))
            except (OSError, ValueError):
                if ancestor != root or (ancestor / "memory.max").exists():
                    memory_known = False
            try:
                quota, period = (ancestor / "cpu.max").read_text().split()
                if quota != "max":
                    cpu_limits.append(int(quota) / int(period))
            except (OSError, ValueError, ZeroDivisionError):
                if ancestor != root or (ancestor / "cpu.max").exists():
                    cpu_known = False
        result.update(memoryLimitBytes=min(memory_limits) if memory_limits else None,
                      memoryHeadroomBytes=min(headrooms) if headrooms else None,
                      memoryLimitStatus="limited" if memory_known and memory_limits else "unlimited" if memory_known else "unknown",
                      cpuLimitCores=min(cpu_limits) if cpu_limits else None,
                      cpuLimitStatus="limited" if cpu_known and cpu_limits else "unlimited" if cpu_known else "unknown")
        if not memory_known or not cpu_known:
            result["reason"] = "Some ancestor limits are unavailable; reported limits are not proof of full headroom"
    except (OSError, ValueError, StopIteration) as error:
        result["reason"] = str(error) or "Cgroup membership is unavailable"
    return result


def health(payload=None):
    # Return counters; the desktop computes CPU utilization between samples.
    # Guest ticks are already included in user/nice, so exclude them from total.
    if sys.platform == "darwin":
        # macOS has no /proc CPU counters. Leave utilization unknown rather
        # than reporting load averages as a CPU percentage.
        total = int(checked(["sysctl", "-n", "hw.memsize"]))
        pages = run(["vm_stat"]).stdout
        page_size = int(re.search(r"page size of (\d+) bytes", pages).group(1))
        free_pages = sum(int(value) for value in re.findall(r"Pages (?:free|inactive|speculative):\s+(\d+)", pages))
        usage = shutil.disk_usage(HOME)
        return {"cpuTotal": 0, "cpuIdle": 0, "memoryTotal": total, "memoryUsed": max(0, total - free_pages * page_size), "disks": [{"path": str(HOME), "total": usage.total, "used": usage.used, "free": usage.free}], "sampledAt": time.time() * 1000, "resources": {"status": "unsupported", "reason": "cgroup and Linux pressure are unsupported on macOS"}, "gpu": {"status": "unsupported", "sampledAt": None, "devices": []}}
    cpu = [int(value) for value in Path("/proc/stat").read_text().splitlines()[0].split()[1:9]]
    memory = {}
    for line in Path("/proc/meminfo").read_text().splitlines():
        key, value = line.split(":", 1)
        memory[key] = int(value.strip().split()[0]) * 1024
    total = memory["MemTotal"]
    available = memory.get("MemAvailable", memory.get("MemFree", 0) + memory.get("Buffers", 0) + memory.get("Cached", 0))
    paths = [Path("/")]
    if HOME.stat().st_dev != Path("/").stat().st_dev:
        paths.append(HOME)
    disks = []
    for directory in paths:
        usage = shutil.disk_usage(directory)
        disks.append({"path": str(directory), "total": usage.total, "used": usage.used, "free": usage.free})
    result = {"cpuTotal": sum(cpu), "cpuIdle": cpu[3] + cpu[4], "memoryTotal": total, "memoryUsed": max(0, total - available), "disks": disks, "sampledAt": time.time() * 1000, "resources": resource_constraints()}
    if payload and payload.get("includeGpu"):
        if not shutil.which("nvidia-smi"):
            result["gpu"] = {"status": "unsupported", "sampledAt": None, "devices": []}
        else:
            probe = run(["nvidia-smi", "--query-gpu=name,memory.total,memory.used", "--format=csv,noheader,nounits"], timeout=2)
            devices = []
            if probe.returncode == 0:
                for line in probe.stdout.splitlines()[:16]:
                    fields = [field.strip() for field in line.rsplit(",", 2)]
                    try:
                        if len(fields) == 3 and fields[0]:
                            total_mib, used_mib = int(fields[1]), int(fields[2])
                            if 0 <= used_mib <= total_mib:
                                devices.append({"name": fields[0][:100], "memoryTotal": total_mib * 1024 * 1024, "memoryUsed": used_mib * 1024 * 1024})
                    except ValueError:
                        pass
            result["gpu"] = {"status": "reported" if devices else "unknown", "sampledAt": time.time() * 1000 if devices else None, "devices": devices}
    return result


def launch_paths(payload):
    """Canonical path evidence only; never create directories or launch a process."""
    cwd, paths = payload.get("cwd", ""), payload.get("paths", [])
    if not isinstance(cwd, str) or len(cwd) > 4096 or "\0" in cwd or not isinstance(paths, list) or len(paths) > 200:
        raise ValueError("Invalid launch path inspection")
    if any(not isinstance(item, str) or not item or len(item) > 4096 or "\0" in item for item in paths):
        raise ValueError("Invalid assignment path")
    return {"cwd": str(Path(cwd or HOME).expanduser().resolve()), "paths": [str(Path(item).expanduser().resolve()) for item in paths]}


def agent_command(provider, conversation_id=None, agent_id=None, preset=None, instructions="", roe_profile=None):
    command = [PROVIDERS[provider]] if not preset else shlex.split(preset.get("args", ""))
    # Custom command prefixes are evaluated by the user's login shell; arguments
    # and conversation IDs are always shell quoted separately by create().
    if provider == "claude" and agent_id:
        # Attach opens an already-running agent; its launch settings belong to
        # that process. No new agent is started by this command.
        return command + ["attach", agent_id]
    mode = roe_profile or ("provider-default" if preset and preset.get("fullPermissions") is False else "full")
    if mode == "full":
        command.append(PERMISSION_FLAGS[provider])
    elif mode == "gated":
        if provider == "codex":
            command += ["--sandbox", "read-only", "--ask-for-approval", "on-request"]
        elif provider == "claude":
            command += ["--permission-mode", "default"]
        else:
            raise ValueError("Provider does not support a verified gated mode")
    elif mode != "provider-default":
        raise ValueError("Invalid Rules of Engagement profile")
    if conversation_id:
        if provider == "codex":
            command += ["resume", conversation_id]
        elif provider == "claude":
            command += ["--resume", conversation_id]
        elif provider == "opencode":
            command += ["--session", conversation_id]
        else:
            command += ["--conversation", conversation_id]
    if instructions:
        command += ["--prompt", instructions] if provider == "opencode" else ["--", instructions]
    return command


def create(payload):
    require_tmux(payload)
    provider = payload.get("provider")
    if provider not in SESSION_PROVIDERS:
        raise ValueError("Unsupported provider")
    is_terminal = provider == "terminal"
    if is_terminal and any(payload.get(key) for key in ("preset", "conversationId", "agentId", "instructions")):
        raise ValueError("Terminal sessions do not accept agent launch options")
    cwd = Path(payload.get("cwd") or str(HOME)).expanduser().resolve()
    if not cwd.is_dir():
        raise ValueError("The working directory does not exist")
    conversation_id = payload.get("conversationId")
    if conversation_id and not ID_RE.fullmatch(conversation_id):
        raise ValueError("Invalid conversation ID")
    agent_id = payload.get("agentId")
    if agent_id and not ID_RE.fullmatch(agent_id):
        raise ValueError("Invalid background agent ID")
    preset = payload.get("preset")
    roe_profile = payload.get("roeProfile")
    if not is_terminal and roe_profile not in (None, "full", "gated", "provider-default"):
        raise ValueError("Invalid Rules of Engagement profile")
    if roe_profile == "gated" and ((provider in ("antigravity", "opencode") and payload.get("transport") != "chat") or (preset and (preset.get("command") != {"antigravity": "agy"}.get(provider, provider) or any(flag in preset.get("args", "") for flag in ("--dangerously", "--sandbox", "--ask-for-approval", "--permission-mode", "--settings", "--allowedTools", "--allowed-tools", "--config", "--profile")) or re.search(r"(^|\s)-c(\s|=)", preset.get("args", ""))))):
        raise ValueError("Gated mode requires a supported, unmodified provider command")
    title = " ".join(str(payload.get("title") or "").split())[:100]
    if not title:
        title = f"{provider.title()} session"
    name = payload.get("managedName") or "hq-" + uuid.uuid4().hex[:12]
    if not TMUX_RE.fullmatch(name):
        raise ValueError("Invalid managed session name")
    if payload.get("transport") == "chat":
        if is_terminal or agent_id or (preset and (preset.get("command") != {"antigravity": "agy"}.get(provider, provider) or preset.get("args", "").strip())):
            raise ValueError("Structured chat requires the standard provider command without custom arguments")
        command_id = str(uuid.uuid5(uuid.NAMESPACE_URL, "agentc2-managed:" + name))
        identifier = "chat-" + uuid.UUID(command_id).hex
        existing = tmux_option(name, "@hq_chat_session_id")
        if existing and existing != identifier:
            raise ValueError("Managed session identity changed")
        if not existing:
            checked(["tmux", "new-session", "-d", "-s", name, "-c", str(cwd), "printf 'AgentC2 structured chat session. Open Chat to interact.\\n'; while :; do sleep 86400; done"])
            for key, value in (("provider", provider), ("title", title), ("cwd", str(cwd)), ("preset", preset.get("name", "") if preset else ""), ("preset_id", preset.get("id", "") if preset else ""), ("worktree", payload.get("worktreeOperation") or ""), ("roe", roe_profile or "full"), ("chat_session_id", identifier)):
                checked(["tmux", "set-option", "-t", name, "@hq_" + key, value])
        command = {"protocolVersion": 1, "commandId": command_id, "operation": "create", "payload": {"provider": provider, "cwd": str(cwd), "title": title, "roeProfile": roe_profile or "full", "managedName": name, "instructions": payload.get("instructions") or "", **({"model": payload["model"]} if payload.get("model") else {}), **({"providerSessionId": conversation_id} if conversation_id else {})}}
        # Do not remove the reservation when acknowledgement is lost: retrying
        # this exact command checks its durable receipt without relaunching.
        receipt = chat_remote({**payload, "request": {"protocolVersion": 1, "action": "command", "command": command}})
        return {"name": name, "chatSessionId": identifier, "receipt": receipt}
    if is_terminal:
        shell = pwd.getpwuid(os.getuid()).pw_shell or "/bin/bash"
        launch = shlex.join([shell, "-l", "-i"])
    else:
        command = agent_command(provider, conversation_id, agent_id, preset, payload.get("instructions", ""), roe_profile)
        extra = hook_arguments(provider, name, payload)
        # Put provider options before the resume subcommand and positional prompt.
        command = extra + command if preset else command[:1] + extra + command[1:]
        launch = ("builtin command " + provider + " " + shlex.join(command if preset else command[1:])) if roe_profile == "gated" else (preset["command"] + " " + shlex.join(command)) if preset else shlex.join(command)
        # bash -lic supports aliases/functions such as the user's claude3.
        launch = shlex.join(["bash", "-lic", launch])
    launch = ('tmux set-window-option -t "$TMUX_PANE" remain-on-exit on; '
              'tmux set-option -pu -t "$TMUX_PANE" @hq_process_exit; '
              f'if {launch}; then hq_exit=0; else hq_exit=$?; fi; '
              'tmux set-option -p -t "$TMUX_PANE" @hq_process_exit "$$:$hq_exit" || :; '
              'exit "$hq_exit"')
    # Set the session history limit before creating the actual chat pane. tmux
    # applies this limit to new panes; changing it after launch is too late.
    launched = run(["tmux", "new-session", "-d", "-s", name, "-n", "setup", "-c", str(cwd)], timeout=10)
    if launched.returncode != 0:
        if (HOOK_ROOT / name).exists():
            shutil.rmtree(HOOK_ROOT / name)
        raise RuntimeError(launched.stderr.strip() or "Could not start tmux session")
    try:
        for key, value in (("provider", provider), ("title", title), ("cwd", str(cwd)), ("preset", preset.get("name", "") if preset else ""), ("preset_id", preset.get("id", "") if preset else ""), ("worktree", payload.get("worktreeOperation") or ""), ("roe", "unknown" if agent_id else roe_profile or ("provider-default" if preset and preset.get("fullPermissions") is False else "full"))):
            checked(["tmux", "set-option", "-t", name, f"@hq_{key}", value])
        configure_session({"name": name})
        checked(["tmux", "set-window-option", "-t", name, "remain-on-exit", "on"])
        checked(["tmux", "new-window", "-t", name, "-n", "terminal" if is_terminal else "chat", "-c", str(cwd), launch])
        checked(["tmux", "kill-window", "-t", f"{name}:setup"])
    except Exception:
        run(["tmux", "kill-session", "-t", name], timeout=3)
        if (HOOK_ROOT / name).exists():
            shutil.rmtree(HOOK_ROOT / name)
        raise
    return {"name": name}


def checked(args):
    result = run(args, timeout=5)
    if result.returncode != 0:
        raise RuntimeError(result.stderr.strip() or "tmux action failed")
    return result.stdout.strip()


def configure_session(payload):
    name = payload.get("name", "")
    if not TMUX_RE.fullmatch(name) or tmux_option(name, "@hq_provider") not in SESSION_PROVIDERS:
        raise ValueError("This is not an AgentC2 session")
    # Scrolling uses a control client, so normal terminal text selection remains
    # available even on Windows where SSH console mouse events are unreliable.
    checked(["tmux", "set-option", "-t", name, "mouse", "off"])
    checked(["tmux", "set-option", "-t", name, "history-limit", "50000"])
    return {"name": name}


def rename(payload):
    name, title = payload.get("name", ""), payload.get("title", "")
    if not isinstance(title, str) or not title.strip() or len(title.encode("utf-16-le", errors="surrogatepass")) // 2 > 100 or any(ord(char) < 32 or 127 <= ord(char) <= 159 or 0xD800 <= ord(char) <= 0xDFFF for char in title):
        raise ValueError("Use a session title of 1–100 characters without control characters")
    title = title.strip()
    if not isinstance(name, str) or not TMUX_RE.fullmatch(name):
        raise ValueError("This rename is only available for an AgentC2 managed session")
    if payload.get("chatSessionId"):
        chat_remote({**payload, "request": {"protocolVersion": 1, "action": "rename", "sessionId": payload["chatSessionId"], "managedName": name, "title": title}})
    else:
        if tmux_option(name, "@hq_provider") not in SESSION_PROVIDERS:
            raise ValueError("This rename is only available for an AgentC2 managed session")
        checked(["tmux", "set-option", "-t", name, "--", "@hq_title", title])
    return {"name": name, "title": title}


def scroll_session(payload):
    name = payload.get("name", "")
    direction = payload.get("direction")
    if not SESSION_RE.fullmatch(name) or direction not in ("up", "down", "latest"):
        raise ValueError("Invalid history request")
    count = max(1, min(int(payload.get("lines", 15)), 300))
    state = checked(["tmux", "display-message", "-p", "-t", name,
                     "#{pane_id}|#{pane_in_mode}|#{alternate_on}|#{@hq_provider}|#{pane_height}"])
    pane, mode, alternate, provider, height = state.split("|")
    in_mode = mode == "1"
    if alternate == "1":
        if in_mode:
            checked(["tmux", "send-keys", "-t", pane, "-X", "cancel"])
        if direction == "latest":
            if provider in ("codex", "claude"):
                checked(["tmux", "send-keys", "-t", pane, "C-End"])
        else:
            pages = max(1, (count + max(1, int(height) - 2) - 1) // max(1, int(height) - 2))
            checked(["tmux", "send-keys", "-t", pane, "-N", str(pages),
                     "PPage" if direction == "up" else "NPage"])
        return {"name": name, "historyActive": False}
    if direction == "latest":
        if in_mode:
            checked(["tmux", "send-keys", "-t", pane, "-X", "cancel"])
    elif in_mode or direction == "up":
        if not in_mode:
            checked(["tmux", "copy-mode", "-e", "-t", pane])
        checked(["tmux", "send-keys", "-t", pane, "-X", "-N", str(count), "scroll-" + direction])
    return {"name": name, "historyActive": direction != "latest" and (in_mode or direction == "up")}


def history(payload):
    name = payload.get("name", "")
    if not SESSION_RE.fullmatch(name):
        raise ValueError("Invalid session name")
    output = checked(["tmux", "capture-pane", "-p", "-J", "-t", name, "-S", "-50000"])
    return {"text": output[-4000000:], "truncated": len(output) > 4000000}


def centcom_sync(payload):
    root = HOME / ".cache" / "agentc2" / "centcom"
    if root.is_symlink():
        raise ValueError("CENTCOM workspace path is a symlink")
    root.mkdir(parents=True, mode=0o700, exist_ok=True)
    info = root.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid():
        raise ValueError("CENTCOM workspace is not owned safely")
    root.chmod(0o700)
    files = payload.get("files") or {}
    if not isinstance(files, dict):
        raise ValueError("Invalid CENTCOM workspace files")
    written = []
    for name, content in files.items():
        if name not in ("AGENTS.md", "SITUATION.json", "CAPABILITIES.json") or not isinstance(content, str) or len(content.encode("utf-8")) > 1_000_000:
            raise ValueError("Unsupported or oversized CENTCOM file")
        target = root / name
        if target.is_symlink():
            raise ValueError(f"CENTCOM file target is a symlink: {name}")
        temp = root / (name + "." + uuid.uuid4().hex + ".tmp")
        fd = os.open(temp, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, 0o600)
        try:
            with os.fdopen(fd, "w", encoding="utf-8") as out:
                out.write(content)
                out.flush()
                os.fsync(out.fileno())
            os.replace(temp, target)
            written.append(name)
        finally:
            temp.unlink(missing_ok=True)
    return {"path": str(root), "written": written}


def private_hook_root():
    try:
        relative_root = HOOK_ROOT.relative_to(HOME)
    except ValueError:
        raise ValueError("Unsafe private hook root")
    if ".." in relative_root.parts:
        raise ValueError("Unsafe private hook root")
    return relative_root


def require_hook_absent(name, operation):
    listed = run(["tmux", "list-sessions", "-F", "#{session_name}"], timeout=5)
    if listed.returncode == 0:
        if name in (listed.stdout or "").splitlines():
            raise RuntimeError(f"Refusing private hook {operation} while tmux session {name} is live")
    else:
        stdout = (listed.stdout or "").strip()
        stderr = listed.stderr or ""
        clean_absence = not stdout and (
            "no server running" in stderr
            or ("error connecting to" in stderr and "No such file or directory" in stderr)
        )
        if not clean_absence:
            raise RuntimeError(f"tmux session state is unknown; private hook {operation} refused")


def private_hook_target(name, relative_root, create=False):
    parents = [HOME]
    current = HOME
    for part in relative_root.parts:
        current = current / part
        parents.append(current)
    for index, path in enumerate(parents):
        try:
            info = path.lstat()
        except FileNotFoundError:
            if index == 0:
                raise ValueError("Unsafe private hook parent: missing HOME")
            if not create:
                return None
            path.mkdir(mode=0o700)
            info = path.lstat()
        if not stat.S_ISDIR(info.st_mode):
            raise ValueError("Unsafe private hook parent: symlink or non-directory")
    candidate = HOOK_ROOT / name
    try:
        info = candidate.lstat()
    except FileNotFoundError:
        return candidate if create else None
    if not stat.S_ISDIR(info.st_mode):
        raise ValueError("Unsafe private hook target: symlink or non-directory")
    return candidate


def cleanup_hook(payload):
    name = payload.get("name", "")
    if not isinstance(name, str) or not TMUX_RE.fullmatch(name):
        raise ValueError("Invalid managed session name")
    relative_root = private_hook_root()
    require_hook_absent(name, "cleanup")
    target = private_hook_target(name, relative_root)
    if target is not None:
        try:
            shutil.rmtree(target)
        except FileNotFoundError:
            pass
    return {"name": name, "action": "cleanup_hook"}


def hook_install(payload):
    name = payload.get("name", "")
    if not isinstance(name, str) or not TMUX_RE.fullmatch(name):
        raise ValueError("Invalid managed session name")
    provider = payload.get("provider")
    if provider not in ("codex", "claude"):
        raise ValueError("Unsupported hook provider")
    source = payload.get("hookSource")
    if not isinstance(source, str) or not source:
        raise ValueError("Invalid hook source")
    try:
        source_size = len(source.encode("utf-8"))
    except UnicodeEncodeError:
        raise ValueError("Invalid hook source")
    if source_size > 1_000_000:
        raise ValueError("Hook source is too large")

    relative_root = private_hook_root()
    require_hook_absent(name, "installation")
    target = private_hook_target(name, relative_root, create=True)
    script = target / "hook.py"
    try:
        info = script.lstat()
    except FileNotFoundError:
        pass
    else:
        if not stat.S_ISREG(info.st_mode):
            raise ValueError("Unsafe private hook script: symlink or non-regular file")

    arguments = hook_arguments(provider, name, payload)
    try:
        info = script.lstat()
    except FileNotFoundError:
        raise RuntimeError("Hook installation did not create hook.py")
    if not stat.S_ISREG(info.st_mode):
        raise ValueError("Unsafe private hook script: symlink or non-regular file")
    return {
        "name": name,
        "action": "hook_install",
        "path": str(script.absolute()),
        "arguments": arguments,
    }


def managed_action(payload, action):
    name = payload.get("name", "")
    if not TMUX_RE.fullmatch(name) or tmux_option(name, "@hq_provider") not in SESSION_PROVIDERS:
        raise ValueError("This action is only available for AgentC2 sessions")
    if tmux_option(name, "@hq_chat_session_id"):
        raise ValueError("Use the chat control for this structured session")
    args = ["tmux", "send-keys", "-t", name, "C-c"] if action == "interrupt" else [
        "tmux", "kill-session", "-t", name
    ]
    result = run(args, timeout=5)
    if result.returncode != 0:
        raise RuntimeError(result.stderr.strip() or f"Could not {action} session")
    if action == "stop" and (HOOK_ROOT / name).exists():
        shutil.rmtree(HOOK_ROOT / name)
    return {"name": name, "action": action}


def main():
    encoded = sys.argv[1] if len(sys.argv) > 1 else globals().get("AGENTC2_PAYLOAD_B64")
    if not encoded:
        raise ValueError("Missing remote request")
    payload = json.loads(base64.b64decode(encoded).decode("utf-8"))
    action = payload.get("action")
    if action in ("inventory", "create", "worktree_launch", "configure"):
        require_tmux(payload)
    if action == "requirements":
        require_tmux(payload)
        result = {"tmux": True}
    elif action == "inventory":
        result = inventory(payload)
    elif action == "github":
        result = github_request(payload)
    elif action == "chat":
        result = chat_remote(payload)
    elif action == "health":
        result = health(payload)
    elif action == "launch_paths":
        result = launch_paths(payload)
    elif action == "create":
        with cleanup_lock():
            result = create(payload)
    elif action == "worktree_list":
        result = worktree_list(payload)
    elif action == "worktree_launch":
        with cleanup_lock():
            result = worktree_launch(payload)
    elif action == "worktree_archive":
        with cleanup_lock():
            result = worktree_archive(payload)
    elif action == "oporder_preview":
        result = oporder_preview(payload)
    elif action == "oporder_sync":
        with cleanup_lock():
            result = oporder_sync(payload)
    elif action == "sitrep_source_preview":
        result = sitrep_source_preview(payload)
    elif action == "sitrep_target_preview":
        result = sitrep_target_preview(payload)
    elif action == "exercise_base":
        result = exercise_base(payload)
    elif action == "exercise_capabilities":
        result = exercise_capabilities(payload)
    elif action == "exercise_inspect":
        result = exercise_inspect(payload)
    elif action == "exercise_reconcile":
        with cleanup_lock():
            result = exercise_reconcile(payload)
    elif action == "exercise_target_preview":
        result = exercise_target(payload)
    elif action == "exercise_promote":
        with cleanup_lock():
            result = exercise_target(payload, True)
    elif action == "flash_list":
        result = flash_list(payload)
    elif action == "flash_decide":
        result = flash_decide(payload)
    elif action == "checkpoint_list":
        result = checkpoint_list(payload)
    elif action == "checkpoint_create":
        with cleanup_lock():
            result = checkpoint_create(payload)
    elif action == "checkpoint_restore":
        with cleanup_lock():
            result = checkpoint_restore(payload)
    elif action == "diff_files":
        result = diff_files(payload)
    elif action == "artifact_read":
        result = artifact_read(payload)
    elif action == "diff_detail":
        result = diff_detail(payload)
    elif action == "diff_hunk":
        with cleanup_lock():
            result = diff_hunk_action(payload)
    elif action == "cleanup_preview":
        result = cleanup_preview(payload)
    elif action == "cleanup_delete":
        result = cleanup_delete(payload)
    elif action == "centcom_sync":
        with cleanup_lock():
            result = centcom_sync(payload)
    elif action == "configure":
        result = configure_session(payload)
    elif action == "rename":
        result = rename(payload)
    elif action == "scroll":
        result = scroll_session(payload)
    elif action == "history":
        result = history(payload)
    elif action == "preview":
        name = payload.get("name", "")
        if not SESSION_RE.fullmatch(name):
            raise ValueError("Invalid session name")
        captured = run(["tmux", "capture-pane", "-p", "-J", "-t", name], timeout=3)
        if captured.returncode != 0:
            raise ValueError("Terminal preview is unavailable")
        result = {"text": "\n".join(captured.stdout.splitlines()[-30:])[:16000]}
    elif action == "cleanup_hook":
        with cleanup_lock():
            result = cleanup_hook(payload)
    elif action == "hook_install":
        with cleanup_lock():
            result = hook_install(payload)
    elif action in ("interrupt", "stop"):
        result = managed_action(payload, action)
    else:
        raise ValueError("Unknown action")
    print(json.dumps({"ok": True, "result": result}, ensure_ascii=False))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(json.dumps({"ok": False, "error": str(error)}))
