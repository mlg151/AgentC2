# Called with the deployed Electron helper scope by rust-preview-smoke.sh.
# The real v1 launch/provisioning writes the record and tmux markers, but the
# only process launched by its provider preset is a finite /bin/sleep.
import json
import os
from pathlib import Path
import pwd
import subprocess
import tempfile
import uuid

assert pwd.getpwuid(os.getuid()).pw_name == 'agentc2-qa'
assert Path.home() == Path('/home/agentc2-qa')
repo = Path(tempfile.mkdtemp(prefix='packaged-worktree-', dir=Path.home()))

def git(*args):
    subprocess.run(['git', '-C', str(repo), *args], check=True)

original = 'ARTIFACT EVIDENCE ALPHA\n' + 'unchanged line\n' * 8
file = 'fixture-review.txt'
git('init', '-q')
(repo / file).write_text(original + 'original ending\n')
git('add', file)
git('-c', 'user.name=Fixture', '-c', 'user.email=fixture@example.invalid', 'commit', '-qm', 'Base')
operation = uuid.uuid4().hex
expected = 'hq-' + hashlib.sha256(operation.encode()).hexdigest()[:12]
assert run(['tmux', 'has-session', '-t', '=' + expected]).returncode != 0
try:
    created = worktree_launch({
        'operationId': operation, 'repository': str(repo), 'slug': 'packaged-review',
        'baseRef': 'HEAD', 'provider': 'codex', 'title': 'Packaged SSH worktree',
        'transport': 'terminal', 'roeProfile': 'provider-default',
        'preset': {'command': '/bin/sleep', 'args': '600', 'name': 'Harmless fixture'},
    })
    record = created['worktree']
    assert created['name'] == expected and record['state'] == 'launched'
    (Path(record['path']) / file).write_text(original + 'DIFF EVIDENCE BRAVO\n')
    print(expected)
except Exception:
    run(['tmux', 'kill-session', '-t', '=' + expected])
    raise
