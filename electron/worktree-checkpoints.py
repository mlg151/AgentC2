"""Non-destructive Git-ref checkpoints for owned managed worktrees."""

from datetime import datetime, timezone
import uuid
import os
import re
import subprocess
import tempfile

CHECKPOINT_ID = re.compile(r"^[a-f0-9]{32}$")
CHECKPOINT_SUBJECT = "AgentC2 checkpoint: "


def checkpoint_git(record, args, env=None):
    try:
        result = subprocess.run(["git", "-C", record["path"], *args], capture_output=True, text=True, timeout=30, env=env, check=False)
    except FileNotFoundError:
        raise ValueError("Git is required for worktree checkpoints")
    except subprocess.TimeoutExpired:
        raise ValueError("Git checkpoint operation timed out")
    if result.returncode:
        raise ValueError((result.stderr or result.stdout).strip()[:500] or "Git checkpoint operation failed")
    return result.stdout.strip()


def checkpoint_unit(payload):
    record = worktree_load(payload.get("operationId"))
    if not record or record.get("state") != "launched" or record.get("name") != payload.get("name"):
        raise ValueError("This unit has no owned worktree")
    status = worktree_state(record, False)
    if not status["owned"]:
        raise ValueError("Checkpoint requires an owned managed worktree")
    if status["active"] and (tmux_option(record["name"], "@hq_worktree") != record["operationId"] or tmux_option(record["name"], "@hq_cwd") != record["path"]):
        raise ValueError("Unit/worktree association is unavailable; refresh inventory")
    return record, status


def checkpoint_ref(record, checkpoint_id):
    if not CHECKPOINT_ID.fullmatch(checkpoint_id or ""):
        raise ValueError("Invalid checkpoint ID")
    return f"refs/agentc2/checkpoints/{record['operationId']}/{checkpoint_id}"


def checkpoint_create_record(record, summary):
    if not isinstance(summary, str):
        raise ValueError("Invalid checkpoint summary")
    summary = " ".join(summary.split())[:200] or "Manual checkpoint"
    head = checkpoint_git(record, ["rev-parse", "HEAD"])
    index_tree = checkpoint_git(record, ["write-tree"])
    descriptor, temporary = tempfile.mkstemp(prefix="agentc2-checkpoint-")
    os.close(descriptor)
    try:
        index_env = {**os.environ, "GIT_INDEX_FILE": temporary}
        checkpoint_git(record, ["read-tree", head], index_env)
        checkpoint_git(record, ["add", "-A"], index_env)
        full_tree = checkpoint_git(record, ["write-tree"], index_env)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)
    created_at = datetime.now(timezone.utc).isoformat().replace("+00:00", "Z")
    identity = {
        **os.environ,
        "GIT_AUTHOR_NAME": "AgentC2",
        "GIT_AUTHOR_EMAIL": "agentc2@localhost",
        "GIT_COMMITTER_NAME": "AgentC2",
        "GIT_COMMITTER_EMAIL": "agentc2@localhost",
        "GIT_AUTHOR_DATE": created_at,
        "GIT_COMMITTER_DATE": created_at,
    }
    index_commit = checkpoint_git(record, ["commit-tree", index_tree, "-p", head, "-m", "AgentC2 checkpoint index"], identity)
    commit = checkpoint_git(record, ["commit-tree", full_tree, "-p", head, "-p", index_commit, "-m", CHECKPOINT_SUBJECT + summary], identity)
    checkpoint_id = uuid.uuid4().hex
    checkpoint_git(record, ["update-ref", checkpoint_ref(record, checkpoint_id), commit])
    return {"id": checkpoint_id, "operationId": record["operationId"], "createdAt": created_at, "summary": summary, "commit": commit}


def checkpoint_create(payload):
    record, _status = checkpoint_unit(payload)
    return checkpoint_create_record(record, payload.get("summary") or "Manual checkpoint")


def checkpoint_list(payload):
    record, _status = checkpoint_unit(payload)
    prefix = f"refs/agentc2/checkpoints/{record['operationId']}/"
    output = checkpoint_git(record, ["for-each-ref", "--format=%(refname)%00%(objectname)%00%(committerdate:unix)%00%(subject)", prefix])
    result = []
    for line in output.splitlines():
        fields = line.split("\0", 3)
        if len(fields) != 4:
            continue
        ref, commit, timestamp, subject = fields
        checkpoint_id = ref.rsplit("/", 1)[-1]
        if not CHECKPOINT_ID.fullmatch(checkpoint_id) or not subject.startswith(CHECKPOINT_SUBJECT):
            continue
        created_at = datetime.fromtimestamp(int(timestamp), timezone.utc).isoformat().replace("+00:00", "Z")
        result.append({"id": checkpoint_id, "operationId": record["operationId"], "createdAt": created_at, "summary": subject[len(CHECKPOINT_SUBJECT):], "commit": commit})
    return sorted(result, key=lambda item: item["createdAt"], reverse=True)[:100]


def apply_checkpoint(record, commit):
    # Restore files, clean later untracked files, then restore the original
    # index from the second parent so staged/unstaged state is retained.
    checkpoint_git(record, ["restore", f"--source={commit}", "--staged", "--worktree", ":/"])
    checkpoint_git(record, ["clean", "-fd"])
    checkpoint_git(record, ["read-tree", f"{commit}^2"])


def checkpoint_restore(payload):
    record, _status = checkpoint_unit(payload)
    checkpoint_id = payload.get("checkpointId")
    ref = checkpoint_ref(record, checkpoint_id)
    commit = checkpoint_git(record, ["rev-parse", "--verify", ref + "^{commit}"])
    subject = checkpoint_git(record, ["show", "-s", "--format=%s", commit])
    if not subject.startswith(CHECKPOINT_SUBJECT):
        raise ValueError("Checkpoint ref is not an AgentC2 checkpoint")
    checkpoint_git(record, ["rev-parse", "--verify", commit + "^2"])
    # Keep the pre-restore state reachable even if Git fails midway through the
    # reset. This is a Git ref, not a separate checkpoint storage subsystem.
    safety = checkpoint_create_record(record, "Before restore " + checkpoint_id[:8])
    try:
        apply_checkpoint(record, commit)
    except Exception as error:
        try:
            apply_checkpoint(record, safety["commit"])
        except Exception as rollback:
            raise ValueError(f"Restore failed and safety checkpoint {safety['id']} could not be reapplied: {rollback}") from error
        raise ValueError(f"Restore failed; current work is preserved in safety checkpoint {safety['id']}: {error}") from error
    return {"restored": checkpoint_id, "safetyCheckpoint": safety["id"], "changed": True}
