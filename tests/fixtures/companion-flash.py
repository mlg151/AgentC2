"""Produce a real hook request in a disposable managed tmux session."""
import json
import os
from pathlib import Path
import pwd
import re
import select
import shutil
import signal
import subprocess
import sys
import time


def interrupt(_signum, _frame):
    raise SystemExit(1)


signal.signal(signal.SIGHUP, interrupt)
signal.signal(signal.SIGTERM, interrupt)
home = Path.home().resolve()
local = (home.name == "home" and home.parent.name.startswith("agentc2-production-")
         and os.environ.get("TMUX_TMPDIR") == str(home.parent))
ssh_user = pwd.getpwuid(os.getuid()).pw_name
ssh_ci = (ssh_user, home) in {
    ("agentc2-qa", Path("/home/agentc2-qa")),
    ("agentc2-package-qa", Path("/home/agentc2-package-qa")),
}
ssh_local = (home.name == "home" and home.parent.name.startswith("agentc2-registry-ssh-")
             and home.parent.parent == Path(f"/run/user/{os.getuid()}")
             and os.environ.get("TMUX_TMPDIR") == str(home.parent / "tmux"))
if not (local or ssh_ci or ssh_local):
    raise RuntimeError("Flash probe requires a disposable execution home")

fixture = json.loads(sys.stdin.readline())
name = fixture["name"]
assert re.fullmatch(r"hq-[a-f0-9]{12}", name)
root = home / ".cache" / "agent-hq" / name
assert root.resolve() == root
root.mkdir(mode=0o700, parents=True, exist_ok=False)
tmux = None
hook = None
try:
    tmux = subprocess.check_output(["tmux", "new-session", "-d", "-s", name,
                                    "-P", "-F", "#{session_id}", "sleep 300"], text=True).strip()
    assert re.fullmatch(r"\$[0-9]+", tmux)
    for option, value in (("@hq_provider", "claude"), ("@hq_title", "Flash Traffic fixture")):
        subprocess.run(["tmux", "set-option", "-t", tmux, option, value], check=True)
    script = root / "hook.py"
    script.write_text(fixture["source"])
    hook = subprocess.Popen([sys.executable, str(script), "claude", "hook"],
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
    hook.stdin.write(json.dumps({"hook_event_name": "PermissionRequest", "session_id": "phone-review",
                                 "tool_name": "Read", "tool_input": {"file_path": "/fixture/Reviewed document.txt"}}))
    hook.stdin.close()
    for _ in range(100):
        files = list((root / "flash").glob("*.json"))
        if files:
            print(json.dumps({"id": files[0].stem, "target": tmux}), flush=True)
            break
        time.sleep(0.05)
    else:
        raise RuntimeError("Permission hook did not record its request")
    while hook.poll() is None:
        if select.select([sys.stdin], [], [], 0.1)[0] and not sys.stdin.read(1):
            break
    if hook.returncode == 0:
        result = json.load(hook.stdout)["hookSpecificOutput"]["decision"]["behavior"]
        print(json.dumps({"decision": result}), flush=True)
        sys.stdin.read(1)
finally:
    if hook is not None and hook.poll() is None:
        hook.terminate()
        hook.wait(timeout=5)
    if tmux and re.fullmatch(r"\$[0-9]+", tmux):
        subprocess.run(["tmux", "kill-session", "-t", tmux], stderr=subprocess.DEVNULL)
    shutil.rmtree(root)
