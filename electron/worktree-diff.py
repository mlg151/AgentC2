"""Bounded, revision-checked Git diffs for owned managed worktrees."""

import hashlib
import os
import re
import selectors
import stat
import subprocess
import time

DIFF_LIMIT = 512_000
DIFF_FILES_LIMIT = 100


def artifact_read(payload):
    record = worktree_load(payload.get("operationId"))
    if not record or not worktree_state(record, False)["owned"]:
        raise ValueError("Artifact inspection requires an owned managed worktree")
    relative = payload.get("path")
    if not isinstance(relative, str) or not relative or len(relative) > 4096 or relative.startswith("/") or "\\" in relative or "\0" in relative:
        raise ValueError("Artifact path must be relative to the owned worktree")
    parts = relative.split("/")
    if any(part in ("", ".", "..") for part in parts):
        raise ValueError("Artifact path cannot traverse directories")
    if any(part.lower().startswith((".env", "id_rsa", "id_ed25519")) or part.lower() in (".git", ".ssh", ".aws", ".npmrc", ".netrc") or "credential" in part.lower() or "secret" in part.lower() for part in parts):
        raise ValueError("Credential and internal Git files are excluded from artifact inspection")
    descriptors = []
    try:
        directory = os.open(record["path"], os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
        descriptors.append(directory)
        for part in parts[:-1]:
            directory = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=directory)
            descriptors.append(directory)
        fd = os.open(parts[-1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
        descriptors.append(fd)
        before = os.fstat(fd)
        if not stat.S_ISREG(before.st_mode) or before.st_size > 256000:
            raise ValueError("Artifact must be a regular text file at most 256000 bytes")
        data = bytearray()
        while len(data) <= 256000:
            chunk = os.read(fd, 16384)
            if not chunk:
                break
            data.extend(chunk)
        after = os.fstat(fd)
        if len(data) > 256000 or (before.st_size, before.st_mtime_ns) != (after.st_size, after.st_mtime_ns):
            raise ValueError("Artifact changed while reading; refresh and retry")
        if b"\0" in data:
            raise ValueError("Binary artifacts are unsupported")
        revision = hashlib.sha256(data).hexdigest()
        if payload.get("revision") and payload["revision"] != revision:
            raise ValueError("Artifact revision changed; refresh before continuing")
        return {"path": relative, "revision": revision, "sizeBytes": len(data), "text": data.decode("utf-8", "strict")}
    finally:
        for fd in reversed(descriptors):
            os.close(fd)


def diff_git(record, args, data=None, limit=DIFF_LIMIT):
    command = ["git", "-C", record["path"], *args]
    process = subprocess.Popen(command, stdin=subprocess.PIPE if data is not None else subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    if data is not None:
        try:
            process.stdin.write(data)
        except BrokenPipeError:
            pass
        finally:
            process.stdin.close()
    output, errors = bytearray(), bytearray()
    deadline = time.monotonic() + 15
    with selectors.DefaultSelector() as reader:
        reader.register(process.stdout, selectors.EVENT_READ, output)
        reader.register(process.stderr, selectors.EVENT_READ, errors)
        try:
            while reader.get_map():
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise ValueError("Git diff timed out")
                for event, _ in reader.select(remaining):
                    chunk = os.read(event.fd, 65536)
                    if not chunk:
                        reader.unregister(event.fileobj)
                        continue
                    event.data.extend(chunk)
                    if len(output) > limit:
                        raise ValueError("Diff exceeds the 512 KB display limit")
                    if len(errors) > 8192:
                        raise ValueError("Git diff error output exceeds 8 KB")
            if process.wait(timeout=max(0.1, deadline - time.monotonic())):
                raise ValueError(errors.decode("utf-8", "replace")[:500] or "Git diff failed")
            return bytes(output)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait(timeout=3)
            process.stdout.close()
            process.stderr.close()


def diff_unit(payload):
    record = worktree_load(payload.get("operationId"))
    if not record or record.get("state") != "launched" or record.get("name") != payload.get("name"):
        raise ValueError("This unit has no owned worktree")
    status = worktree_state(record, False)
    if not status["owned"] or not status["active"] or tmux_option(record["name"], "@hq_worktree") != record["operationId"] or tmux_option(record["name"], "@hq_cwd") != record["path"]:
        raise ValueError("Unit/worktree association is unavailable; refresh inventory")
    return record


def diff_paths(record):
    base = ["--no-ext-diff", "--no-textconv", "--no-renames", "--name-only", "-z"]
    staged = set(diff_git(record, ["diff", "--cached", *base], limit=DIFF_LIMIT).split(b"\0")) - {b""}
    changed = set(diff_git(record, ["diff", *base], limit=DIFF_LIMIT).split(b"\0")) - {b""}
    untracked = set(diff_git(record, ["ls-files", "--others", "--exclude-standard", "-z"], limit=DIFF_LIMIT).split(b"\0")) - {b""}
    paths = sorted(staged | changed | untracked)
    if len(paths) > DIFF_FILES_LIMIT:
        raise ValueError("More than 100 changed files; narrow the task before opening its diff")
    return [{"id": hashlib.sha256(path).hexdigest(), "path": path.decode("utf-8", "backslashreplace"), "staged": path in staged, "unstaged": path in changed, "untracked": path in untracked, "raw": path} for path in paths]


def diff_files(payload):
    record = diff_unit(payload)
    return [{key: value for key, value in file.items() if key != "raw"} for file in diff_paths(record)]


def diff_file(record, file):
    if file["untracked"]:
        return {"revision": "", "staged": [], "unstaged": [], "summary": "Untracked file; add it with Git before hunk actions.", "binary": False, "large": False}
    option = ["--no-ext-diff", "--no-textconv", "--no-renames", "--unified=3", "--", file["raw"]]
    try:
        unstaged = diff_git(record, ["diff", *option]) if file["unstaged"] else b""
        staged = diff_git(record, ["diff", "--cached", *option]) if file["staged"] else b""
    except ValueError as error:
        if "display limit" in str(error):
            return {"revision": "", "staged": [], "unstaged": [], "summary": "Diff exceeds 512 KB; use Git to inspect this file.", "binary": False, "large": True}
        raise
    revision = hashlib.sha256(staged + b"\0" + unstaged).hexdigest()
    def parse(data):
        lines = data.splitlines(keepends=True)
        positions = [index for index, line in enumerate(lines) if line.startswith(b"@@ ")]
        header = b"".join(lines[:positions[0]]) if positions else data
        binary = b"Binary files " in data or b"GIT binary patch" in data
        mode = any(flag in header for flag in (b"old mode ", b"new mode ", b"new file mode ", b"deleted file mode ", b"rename from ", b"rename to "))
        hunks = []
        for number, start in enumerate(positions):
            end = positions[number + 1] if number + 1 < len(positions) else len(lines)
            raw = b"".join(lines[start:end])
            hunks.append({"id": hashlib.sha256(number.to_bytes(4, "big") + raw).hexdigest(), "text": raw.decode("utf-8", "replace"), "actionable": not mode and not binary})
        return header, hunks, binary, mode
    staged_header, staged_hunks, staged_binary, staged_mode = parse(staged)
    for hunk in staged_hunks:
        hunk["actionable"] = hunk["actionable"] and not staged_mode
    unstaged_header, unstaged_hunks, unstaged_binary, mode = parse(unstaged)
    summary = (unstaged_header or staged_header).decode("utf-8", "replace")[:4000]
    return {"revision": revision, "staged": staged_hunks, "unstaged": unstaged_hunks, "summary": summary, "binary": staged_binary or unstaged_binary, "large": False, "header": unstaged_header, "stagedHeader": staged_header, "mode": mode}


def diff_detail(payload):
    record = diff_unit(payload)
    file = next((item for item in diff_paths(record) if item["id"] == payload.get("fileId")), None)
    if not file:
        raise ValueError("Changed file is unavailable; refresh the diff")
    result = diff_file(record, file)
    return {key: value for key, value in result.items() if key not in ("header", "stagedHeader", "mode")}


def diff_hunk_action(payload):
    action = payload.get("operation")
    if action not in ("stage", "unstage", "revert"):
        raise ValueError("Invalid hunk action")
    record = diff_unit(payload)
    file = next((item for item in diff_paths(record) if item["id"] == payload.get("fileId")), None)
    staged = action == "unstage"
    if not file or not file["staged" if staged else "unstaged"]:
        raise ValueError(("Staged" if staged else "Unstaged") + " file is unavailable; refresh the diff")
    detail = diff_file(record, file)
    if detail["large"] or detail["binary"] or detail["revision"] != payload.get("revision"):
        raise ValueError("The diff changed; refresh before acting")
    hunks = detail["staged" if staged else "unstaged"]
    selected = next((item for item in hunks if item["id"] == payload.get("hunkId")), None)
    if not selected or not selected["actionable"]:
        raise ValueError("This hunk cannot be changed here")
    # Recompute raw bytes instead of accepting a patch supplied by the renderer.
    option = ["--no-ext-diff", "--no-textconv", "--no-renames", "--unified=3", "--", file["raw"]]
    source_args = ["diff", "--cached", *option] if staged else ["diff", *option]
    source = diff_git(record, source_args)
    lines = source.splitlines(keepends=True)
    positions = [index for index, line in enumerate(lines) if line.startswith(b"@@ ")]
    header = detail["stagedHeader" if staged else "header"]
    for number, start in enumerate(positions):
        end = positions[number + 1] if number + 1 < len(positions) else len(lines)
        raw = b"".join(lines[start:end])
        if hashlib.sha256(number.to_bytes(4, "big") + raw).hexdigest() == selected["id"]:
            patch = header + raw
            break
    else:
        raise ValueError("Hunk changed; refresh before acting")
    if diff_file(record, file)["revision"] != payload["revision"]:
        raise ValueError("The diff changed; refresh before acting")
    if staged:
        args = ["apply", "--cached", "--reverse", "--check"]
    else:
        args = ["apply", "--cached", "--check"] if action == "stage" else ["apply", "--reverse", "--check"]
    diff_git(record, args, patch, limit=10_000)
    if staged:
        args = ["apply", "--cached", "--reverse"]
    else:
        args = ["apply", "--cached"] if action == "stage" else ["apply", "--reverse"]
    diff_git(record, args, patch, limit=10_000)
    return {"changed": True}


def review_action(payload):
    """Commit, push, or open a PR for the same owned worktree reviewed above."""
    operation = payload.get("operation")
    if operation not in ("commit", "push", "pr"):
        raise ValueError("Invalid worktree review action")
    reviewed = payload.get("headCommit")
    if not isinstance(reviewed, str) or not re.fullmatch(r"(?:[a-f0-9]{40}|[a-f0-9]{64})", reviewed):
        raise ValueError("A full reviewed HEAD commit is required")
    record = diff_unit(payload)
    if operation == "commit":
        message = payload.get("message")
        if not isinstance(message, str) or not message.strip() or len(message) > 4000 or "\0" in message:
            raise ValueError("Enter a commit message between 1 and 4000 characters")
        staged = diff_git(record, ["diff", "--cached", "--name-only", "-z"], limit=DIFF_LIMIT)
        if not staged.strip(b"\0"):
            raise ValueError("Stage at least one hunk before committing")
    # Check the exact pre-mutation HEAD, including immediately before commit.
    head = diff_git(record, ["rev-parse", "HEAD"], limit=1000).decode("ascii").strip()
    if not re.fullmatch(r"(?:[a-f0-9]{40}|[a-f0-9]{64})", head) or head != reviewed:
        raise ValueError("Worktree HEAD changed; review the commit before continuing")
    if operation == "commit":
        diff_git(record, ["commit", "-m", message], limit=10_000)
        head = diff_git(record, ["rev-parse", "HEAD"], limit=1000).decode("ascii").strip()
        if not re.fullmatch(r"(?:[a-f0-9]{40}|[a-f0-9]{64})", head):
            raise ValueError("Git did not return a full commit")
        return {"changed": True, "headCommit": head}
    if operation == "push":
        assert_matching_remotes(record["path"])
        diff_git(record, ["push", "--set-upstream", "origin", record["branch"]], limit=10_000)
        published = remote_branch_head(record["path"], record["branch"])
        if published != head:
            raise ValueError("Published branch changed during push; inspect it before retrying")
        return {"changed": True, "pushed": True, "headCommit": published}
    title = payload.get("title")
    body = payload.get("body") or title
    base = payload.get("base") or ""
    if not isinstance(title, str) or not title.strip() or len(title) > 250 or "\0" in title:
        raise ValueError("Enter a pull request title between 1 and 250 characters")
    if not isinstance(body, str) or len(body) > 20000 or "\0" in body or not isinstance(base, str) or len(base) > 250 or "\0" in base:
        raise ValueError("Invalid pull request body or base branch")
    origin = diff_git(record, ["remote", "get-url", "origin"], limit=4000).decode("utf-8", "replace").strip().removesuffix(".git")
    match = re.fullmatch(r"(?:https://github\.com/|git@github\.com:|ssh://git@github\.com/)([^/]+/[^/]+)", origin)
    if not match:
        raise ValueError("The worktree origin must be a GitHub repository")
    repo = match[1]
    result = github_request({"repo": repo, "operation": "pr_create", "repository": record["path"], "branch": record["branch"], "base": base, "title": title.strip(), "body": body, "headCommit": head, "name": record["name"], "operationId": record["operationId"]})
    published = result.get("headRefOid")
    if not isinstance(published, str) or not re.fullmatch(r"(?:[a-f0-9]{40}|[a-f0-9]{64})", published) or published != head:
        raise ValueError("Published branch changed; review before recording the pull request")
    result = {**result, "repo": repo, "headRefOid": published, "headCommit": published}
    record["pullRequest"] = {**result, "headRefName": record["branch"]}
    worktree_save(record)
    return result
