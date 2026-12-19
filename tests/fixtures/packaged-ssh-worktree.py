# Called with the deployed Electron helper scope on a disposable SSH host.
# The real v1 launch/provisioning writes the record and tmux markers, but the
# only process launched by its provider preset is a finite /bin/sleep.
import json
import os
from pathlib import Path
import pwd
import shutil
import signal
import subprocess
import sys
import tempfile
import uuid

home = Path.home().resolve()
uid = os.getuid()
ci_home = pwd.getpwuid(uid).pw_name == 'agentc2-qa' and home == Path('/home/agentc2-qa')
local_home = (home.name == 'home' and home.parent.parent == Path(f'/run/user/{uid}')
              and home.parent.name.startswith('agentc2-registry-ssh-')
              and os.environ.get('TMUX_TMPDIR') == str(home.parent / 'tmux'))
assert ci_home or local_home, 'This fixture needs a disposable SSH home'
repo = Path(tempfile.mkdtemp(prefix='packaged-worktree-', dir=home))

def git(*args):
    subprocess.run(['git', '-C', str(repo), *args], check=True)

original = 'ARTIFACT EVIDENCE ALPHA\n' + 'unchanged line\n' * 8
file = 'fixture-review.txt'
operation = uuid.uuid4().hex
expected = 'hq-' + hashlib.sha256(operation.encode()).hexdigest()[:12]

def disconnect(_number, _frame):
    raise SystemExit(1)

signal.signal(signal.SIGHUP, disconnect)
signal.signal(signal.SIGTERM, disconnect)
try:
    git('init', '-q')
    (repo / file).write_text(original + 'original ending\n')
    git('add', file)
    git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', 'commit', '-qm', 'Base')
    assert run(['tmux', 'has-session', '-t', '=' + expected]).returncode != 0
    created = worktree_launch({
        'operationId': operation, 'repository': str(repo), 'slug': 'packaged-review',
        'baseRef': 'HEAD', 'provider': 'codex', 'title': 'Packaged SSH worktree',
        'transport': 'terminal', 'roeProfile': 'provider-default',
        'preset': {'command': '/bin/sleep', 'args': '600', 'name': 'Harmless fixture'},
    })
    record = created['worktree']
    assert created['name'] == expected and record['state'] == 'launched'
    (Path(record['path']) / file).write_text(original + 'DIFF EVIDENCE BRAVO\n')
    print(json.dumps({'operationId': operation, 'name': expected}), flush=True)
    sys.stdin.buffer.read(1)
finally:
    record = worktree_load(operation)
    if record and record['name'] == expected and Path(record['repository']) == repo:
        sessions = run(['tmux', 'list-sessions', '-F', '#{session_id}|#{session_name}'])
        for line in sessions.stdout.splitlines():
            session_id, _, name = line.partition('|')
            if name == expected and tmux_option(session_id, '@hq_worktree') == operation:
                run(['tmux', 'kill-session', '-t', session_id])
        path = Path(record['path'])
        if path.exists():
            git('worktree', 'remove', '--force', str(path))
        worktree_file(operation).unlink()
    shutil.rmtree(repo)
