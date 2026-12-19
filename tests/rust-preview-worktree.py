"""Drive the real packaged WebKit window through its accessibility tree."""
import subprocess
import sys
import time
from pathlib import Path

import pyatspi

window, evidence = sys.argv[1:]


def walk(node):
    yield node
    for child in node:
        if child is not None:
            yield from walk(child)


def showing(node):
    return node.getState().contains(pyatspi.STATE_SHOWING)


def labels(node):
    yield node.name or ''
    try:
        yield node.queryText().getText(0, -1)
    except NotImplementedError:
        pass


def wait(predicate):
    until = time.monotonic() + 40
    while time.monotonic() < until:
        try:
            for node in walk(pyatspi.Registry.getDesktop(0)):
                if showing(node) and predicate(node):
                    return node
        except RuntimeError:
            # WebKit can replace an accessibility subtree during refresh.
            pass
        time.sleep(0.2)
    raise AssertionError(f'Native preview accessibility check timed out: {predicate!r}')


def control(name):
    return wait(lambda node: node.name == name and node.getRole() in (
        pyatspi.ROLE_PUSH_BUTTON, pyatspi.ROLE_CHECK_BOX,
    ))


def click(name):
    node = control(name)
    assert node.getState().contains(pyatspi.STATE_SENSITIVE), name
    assert node.queryAction().doAction(0), name


def text(value):
    return wait(lambda node: any(value in label for label in labels(node)))


def screenshot(name):
    subprocess.run(['import', '-window', window, str(Path(evidence) / f'{name}.png')], check=True)


try:
    subprocess.run(['xdotool', 'windowfocus', '--sync', window], check=True)
    click('List tmux sessions')
    click('Attach to Packaged SSH worktree')
    click('Create a managed terminal session')
    click('Isolate this task in a Git worktree')
    text('agentc2/packaged-review-')
    assert not control('Archive').getState().contains(pyatspi.STATE_SENSITIVE)
    for label, value in (
        ('Working directory for the new session', '/home/agentc2-qa'),
        ('Base ref', 'HEAD'),
        ('Task slug', 'packaged-review'),
    ):
        field = wait(lambda node: node.name == label)
        # Real typing fires the same input events as a user, unlike setting
        # the native accessibility value directly.
        assert field.queryComponent().grabFocus(), label
        subprocess.run(['xdotool', 'key', 'ctrl+a'], check=True)
        subprocess.run(['xdotool', 'type', '--clearmodifiers', value], check=True)
    wait(lambda node: node.name == 'Start' and node.getRole() == pyatspi.ROLE_PUSH_BUTTON
         and node.getState().contains(pyatspi.STATE_SENSITIVE))
    screenshot('worktree-list')
    click('Create a managed terminal session')
    click('Review worktree diff')
    control('fixture-review.txt')
    text('DIFF EVIDENCE BRAVO')
    drawer = wait(lambda node: node.name == 'Worktree diff')
    assert not any(node.getRole() == pyatspi.ROLE_PUSH_BUTTON and showing(node)
                   and (node.name or '').lower().startswith(('stage', 'revert', 'discard'))
                   for node in walk(drawer))
    screenshot('worktree-diff')
    click('Inspect file')
    artifact = wait(lambda node: node.name == 'Worktree artifact')
    assert any('ARTIFACT EVIDENCE ALPHA' in label for node in walk(artifact) for label in labels(node))
    screenshot('worktree-artifact')
except Exception:
    screenshot('worktree-failure')
    raise
