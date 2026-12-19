"""Serve the v1 test adapter on the disposable SSH host until stdin closes."""

import base64
import io
import json
import os
from pathlib import Path
import pwd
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
    ci = user.pw_name == "agentc2-qa" and home == Path("/home/agentc2-qa")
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
                print(json.dumps(dict(health=rpc(root, "health"), sessionId=receipt["sessionId"])),
                      flush=True)
                sys.stdin.buffer.read(1)
            finally:
                stop_worker(root, worker)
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
