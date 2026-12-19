"""Serve the v1 test adapter on the disposable SSH host until stdin closes."""

import base64
import hashlib
import io
import json
import os
from pathlib import Path
import pwd
import re
import shutil
import signal
import socket
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid


def isolated_home():
    home = Path.home().resolve()
    user = pwd.getpwuid(os.getuid())
    ci = (user.pw_name, home) in {
        ("agentc2-qa", Path("/home/agentc2-qa")),
        ("agentc2-package-qa", Path("/home/agentc2-package-qa")),
    }
    runtime = Path(f"/run/user/{os.getuid()}")
    local = (home.name == "home" and home.parent.parent == runtime
             and home.parent.name.startswith("agentc2-registry-ssh-")
             and os.environ.get("TMUX_TMPDIR") == str(home.parent / "tmux"))
    if not (ci or local):
        raise RuntimeError("The SSH chat probe needs its disposable execution home")
    return home


def require_private_directory(path):
    path.mkdir(mode=0o700, exist_ok=True)
    if path.is_symlink() or not path.is_dir() or path.stat().st_uid != os.getuid():
        raise RuntimeError("The fixture directory is not owned by the SSH test account")


def check_inactive(root):
    endpoint = root / "worker.sock"
    if not endpoint.exists() and not endpoint.is_symlink():
        return
    if endpoint.is_symlink() or not endpoint.is_socket():
        raise RuntimeError("Unexpected socket on the disposable SSH worker route")
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(1)
        try:
            connection.connect(str(endpoint))
        except ConnectionRefusedError:
            return
    raise RuntimeError("The SSH chat fixture would replace a running worker")


def rpc(root, action, **fields):
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(3)
        connection.connect(str(root / "worker.sock"))
        request = dict(protocolVersion=1, action=action, **fields)
        connection.sendall((json.dumps(request) + "\n").encode())
        response = json.loads(connection.makefile("rb").readline(4_000_001))
        if not response["ok"]:
            raise RuntimeError(response["error"])
        return response["result"]


def poll(check):
    deadline = time.monotonic() + 12
    while time.monotonic() < deadline:
        try:
            value = check()
            if value:
                return value
        except (FileNotFoundError, ConnectionRefusedError):
            pass
        time.sleep(0.05)
    raise RuntimeError("The disposable SSH chat worker did not answer")


def stop_worker(root, worker):
    try:
        for session in rpc(root, "list"):
            if session["state"] in ("stopped", "failed"):
                continue
            command_id = str(uuid.uuid4())
            rpc(root, "command", command=dict(protocolVersion=1, commandId=command_id,
                operation="stop", sessionId=session["id"], payload={}))
            poll(lambda: rpc(root, "receipt", commandId=command_id)["state"] == "completed")
    finally:
        if worker.poll() is None:
            worker.terminate()
        try:
            worker.wait(timeout=3)
        except subprocess.TimeoutExpired:
            worker.kill()
            worker.wait(timeout=3)


def git(repository, *args):
    subprocess.run(["git", "-C", repository, *args], check=True, stdout=subprocess.DEVNULL, timeout=8)


def fixture_tasks(home, repository):
    worktrees = home / ".cache" / "agent-hq" / "worktrees"
    token = hashlib.sha256(str(repository).encode()).hexdigest()[:16]
    for entry in (worktrees / "records").glob("*.json"):
        if entry.is_symlink() or not re.fullmatch(r"[a-f0-9]{32}", entry.stem):
            continue
        record = json.loads(entry.read_text())
        path = worktrees / "paths" / token / entry.stem
        if (record.get("repository") == str(repository) and record.get("path") == str(path)
                and record.get("operationId") == entry.stem):
            yield entry, record, path


def recover_fixture_task(home, repository, operation):
    record_path, record, _path = next(row for row in fixture_tasks(home, repository)
                                     if row[0].stem == operation)
    if record["state"] != "launched":
        raise RuntimeError("The fixture task had not been confirmed")
    # Recreate the narrow window between dispatch and its saved confirmation.
    record["state"] = "ready"
    temporary = record_path.with_suffix(".fixture-ready")
    temporary.write_text(json.dumps(record))
    temporary.replace(record_path)
    return True


def edit_fixture_task(home, repository, operation, text):
    _, record, path = next(row for row in fixture_tasks(home, repository)
                           if row[0].stem == operation)
    readme = path / "README.md"
    if record["state"] != "launched" or readme.resolve() != readme or not readme.is_file():
        raise RuntimeError("The managed fixture file is unavailable")
    readme.write_text("SSH isolated fixture\n" + text + "\n")
    return True


def clean_fixture_tasks(home, repository):
    for entry, record, path in fixture_tasks(home, repository):
        sessions = subprocess.run(["tmux", "list-sessions", "-F", "#{session_id}|#{session_name}"],
                                  capture_output=True, text=True, timeout=5)
        for line in sessions.stdout.splitlines():
            session, _, name = line.partition("|")
            if name != record.get("name") or not re.fullmatch(r"\$[0-9]+", session):
                continue
            cwd = subprocess.run(["tmux", "show-options", "-qv", "-t", session, "@hq_cwd"],
                                 capture_output=True, text=True, timeout=5)
            if cwd.stdout.rstrip("\n") == str(path):
                subprocess.run(["tmux", "kill-session", "-t", session], check=True, timeout=5)
        if path.exists():
            git(repository, "worktree", "remove", "--force", str(path))
        entry.unlink()


def main():
    home = isolated_home()
    payload = json.loads(sys.stdin.buffer.readline(8_000_001))
    cache = home / ".cache"
    require_private_directory(cache)
    parent = cache / "agentc2"
    require_private_directory(parent)
    root = parent / "chat-v1"
    backup = parent / (".companion-probe-backup-" + uuid.uuid4().hex)
    with tempfile.TemporaryDirectory(prefix=".companion-ssh-", dir=home) as stage:
        stage = Path(stage)
        repository = stage / "repository"
        repository.mkdir()
        git(repository, "init", "-q")
        (repository / "README.md").write_text("SSH isolated fixture\n")
        git(repository, "add", "README.md")
        git(repository, "-c", "user.name=Fixture", "-c", "user.email=fixture@example.invalid", "commit", "-qm", "Fixture")
        preset = stage / "terminal-preset"
        preset.write_text("#!/bin/sh\nprintf 'SSH ISOLATED PRESET READY\\n'\nexec sleep 600\n")
        preset.chmod(0o700)
        with tarfile.open(fileobj=io.BytesIO(base64.b64decode(payload["archive"], validate=True)), mode="r:gz") as archive:
            archive.extractall(stage, filter="data")
        if root.exists() or root.is_symlink():
            require_private_directory(root)
            check_inactive(root)
            root.rename(backup)
        root.mkdir(mode=0o700)
        inode = root.stat().st_ino
        try:
            (root / "release-sdk").touch()
            worker = subprocess.Popen([sys.executable, stage / "tests" / "chat-upgrade.py", "--serve-legacy", root],
                                      stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL)
            try:
                poll(lambda: rpc(root, "health"))
                command_id = payload["commandId"]
                rpc(root, "command", command=dict(protocolVersion=1, commandId=command_id, operation="create",
                    payload=dict(provider="codex", cwd=str(home), title=payload["title"],
                                 managedName=payload["name"], roeProfile="gated")))
                def completed():
                    receipt = rpc(root, "receipt", commandId=command_id)
                    if receipt["state"] == "failed":
                        raise RuntimeError(receipt["error"])
                    return receipt if receipt["state"] == "completed" else None
                receipt = poll(completed)
                print(json.dumps(dict(health=rpc(root, "health"), sessionId=receipt["sessionId"],
                                      repository=str(repository), preset=str(preset))),
                      flush=True)
                while line := sys.stdin.buffer.readline(4096):
                    request = json.loads(line)
                    if "reviewText" in request:
                        result = edit_fixture_task(home, repository, request["operationId"], request["reviewText"])
                    else:
                        result = recover_fixture_task(home, repository, request["operationId"])
                    print(json.dumps(result), flush=True)
            finally:
                try:
                    stop_worker(root, worker)
                finally:
                    clean_fixture_tasks(home, repository)
        finally:
            if root.is_symlink() or root.stat().st_ino != inode:
                raise RuntimeError("The isolated worker directory changed during the probe")
            shutil.rmtree(root)
            if backup.exists():
                backup.rename(root)


def interrupt(_signum, _frame):
    raise SystemExit(1)


if __name__ == "__main__":
    signal.signal(signal.SIGHUP, interrupt)
    signal.signal(signal.SIGTERM, interrupt)
    main()
