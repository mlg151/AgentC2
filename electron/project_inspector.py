"""Project-scoped guidance, MCP, and skill inspection for the ephemeral helper."""
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import tempfile

try:
    import tomllib
except ModuleNotFoundError:  # Python 3.10: retain the conservative text fallback.
    tomllib = None


PROJECT_GUIDANCE = ("AGENTS.md", "CLAUDE.md")
PROJECT_MCP = (".mcp.json", ".agents/mcp_config.json", "opencode.json", ".codex/config.toml")
PROJECT_PATHS = PROJECT_GUIDANCE + PROJECT_MCP
PROJECT_SKILL_ROOTS = (".agents/skills", ".claude/skills", ".codex/skills", ".opencode/skills", "skills")
PROJECT_SKILL_NAME = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,79}$")
PROJECT_SENSITIVE_TEXT = re.compile(r"token|secret|password|api[_-]?key|authorization|credential|private[_-]?key|access[_-]?key", re.I)
PROJECT_MAX_BYTES = 1_000_000


def project_root(payload):
    value = payload.get("project")
    if not isinstance(value, str) or not value.startswith("/") or len(value) > 4096 or "\0" in value or "\\" in value:
        raise ValueError("Invalid project directory")
    if any(part in ("", ".", "..") for part in value[1:].split("/")):
        raise ValueError("Invalid project directory")
    root = Path(value)
    if root.is_symlink() or not root.is_dir() or root.resolve() != root:
        raise ValueError("Project must be a real absolute directory")
    return root


def project_kind(value):
    if value in PROJECT_GUIDANCE:
        return "guidance"
    if value in PROJECT_MCP:
        return "mcp"
    if isinstance(value, str):
        parts = value.split("/")
        if len(parts) >= 3 and parts[-1] == "SKILL.md" and "/".join(parts[:-2]) in PROJECT_SKILL_ROOTS and PROJECT_SKILL_NAME.fullmatch(parts[-2]):
            return "skill"
    raise ValueError("Unsupported project file")


def project_path(root, value):
    if not isinstance(value, str) or not value or len(value) > 512 or value.startswith("/") or "\0" in value or "\\" in value:
        raise ValueError("Unsupported project file")
    parts = value.split("/")
    if any(part in ("", ".", "..") for part in parts):
        raise ValueError("Project path traversal is not allowed")
    kind = project_kind(value)
    path = root.joinpath(*parts)
    current = root
    for part in parts:
        current = current / part
        if current.is_symlink():
            raise ValueError("Project paths may not contain symlinks")
    try:
        path.resolve().relative_to(root)
    except (OSError, RuntimeError, ValueError):
        raise ValueError("Project path escapes the selected directory")
    return path, kind


def project_directory(root, relative):
    current = root
    for part in relative.split("/"):
        current = current / part
        if current.is_symlink():
            return None
        if current.exists() and not current.is_dir():
            return None
    return current if current.is_dir() else None


def project_files(root):
    entries = []
    for value in PROJECT_PATHS:
        try:
            path, kind = project_path(root, value)
            exists = path.is_file()
        except (OSError, ValueError):
            exists, kind = False, project_kind(value)
        entries.append({"path": value, "kind": kind, "exists": exists})
    for skill_root in PROJECT_SKILL_ROOTS:
        directory = project_directory(root, skill_root)
        if directory is None:
            continue
        try:
            children = list(directory.iterdir())
        except OSError:
            continue
        for child in children:
            if not PROJECT_SKILL_NAME.fullmatch(child.name) or child.is_symlink() or not child.is_dir():
                continue
            value = f"{skill_root}/{child.name}/SKILL.md"
            try:
                path, kind = project_path(root, value)
                if path.is_file():
                    entries.append({"path": value, "kind": kind, "exists": True})
            except (OSError, ValueError):
                continue
    return sorted(entries, key=lambda item: item["path"])[:200]


def project_revision(data):
    return hashlib.sha256(b"missing" if data is None else b"file\0" + data).hexdigest()


def project_safe_reference(value):
    return isinstance(value, str) and (re.fullmatch(r"\$\{[A-Za-z_][A-Za-z0-9_]*\}", value) or re.fullmatch(r"\{env:[A-Za-z_][A-Za-z0-9_]*\}", value))


def project_sensitive_key(key):
    normalized = re.sub(r"[^a-z0-9]", "", str(key).lower())
    return any(word in normalized for word in ("token", "secret", "password", "apikey", "authorization", "credential", "privatekey", "accesskey"))


def project_toml_safe(value):
    if isinstance(value, dict):
        for key, item in value.items():
            if project_sensitive_key(key) and not project_safe_reference(item):
                return False
            if not project_toml_safe(item):
                return False
    elif isinstance(value, list):
        return all(project_toml_safe(item) for item in value)
    elif isinstance(value, str) and not project_safe_reference(value):
        return not PROJECT_SENSITIVE_TEXT.search(value)
    return True


def project_redact_json(value):
    found = False
    if isinstance(value, dict):
        for key, item in list(value.items()):
            if project_sensitive_key(key) and not project_safe_reference(item):
                value[key] = "[redacted]"
                found = True
            else:
                found = project_redact_json(item) or found
    elif isinstance(value, list):
        for item in value:
            found = project_redact_json(item) or found
    return found


def project_redact(text, path):
    if path.suffix == ".json":
        try:
            document = json.loads(text)
        except (TypeError, ValueError):
            if PROJECT_SENSITIVE_TEXT.search(text):
                return "[redacted invalid MCP configuration]", True
            return text, False
        found = project_redact_json(document)
        return (json.dumps(document, indent=2, ensure_ascii=False) + "\n", True) if found else (text, False)
    if tomllib is not None:
        try:
            document = tomllib.loads(text)
        except (TypeError, ValueError):
            pass
        else:
            return (text, False) if project_toml_safe(document) else ("[redacted MCP configuration]", True)
    lines = text.splitlines(keepends=True)
    found = False
    for index, line in enumerate(lines):
        match = re.match(r"^(\s*([A-Za-z0-9_.-]+)\s*=\s*)(.*?)(\r?\n)?$", line)
        if match and project_sensitive_key(match.group(2)) and not project_safe_reference(match.group(3).strip()):
            ending = match.group(4) or ""
            lines[index] = match.group(1) + '"[redacted]"' + ending
            found = True
    if found:
        return "".join(lines), True
    if PROJECT_SENSITIVE_TEXT.search(text):
        return "[redacted MCP configuration]", True
    return text, False


def project_read(root, value):
    path, kind = project_path(root, value)
    if not path.exists():
        return {"path": value, "kind": kind, "exists": False, "content": "", "revision": project_revision(None), "readOnly": False}
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_nlink != 1:
        raise ValueError("Project file is not a safe regular file")
    if info.st_size > PROJECT_MAX_BYTES:
        raise ValueError("Project file exceeds 1 MB")
    data = path.read_bytes()
    try:
        text = data.decode("utf-8")
    except UnicodeDecodeError:
        raise ValueError("Project files must be UTF-8")
    read_only = False
    if kind == "mcp":
        text, read_only = project_redact(text, path)
    return {"path": value, "kind": kind, "exists": True, "content": text, "revision": project_revision(data), "readOnly": read_only}


def project_inspect(payload):
    root = project_root(payload)
    result = {"project": payload["project"], "files": project_files(root)}
    if payload.get("path") is not None:
        result["file"] = project_read(root, payload["path"])
    return result


def project_parent(root, path):
    current = root
    for part in path.relative_to(root).parts[:-1]:
        current = current / part
        if current.is_symlink():
            raise ValueError("Project paths may not contain symlinks")
        if current.exists():
            if not current.is_dir():
                raise ValueError("Project parent is not a directory")
        else:
            current.mkdir(mode=0o755)


def project_save(payload):
    root = project_root(payload)
    path, kind = project_path(root, payload.get("path"))
    content = payload.get("content")
    if not isinstance(content, str) or "\0" in content:
        raise ValueError("Invalid project file content")
    try:
        data = content.encode("utf-8")
    except UnicodeEncodeError:
        raise ValueError("Invalid project file content")
    if len(data) > PROJECT_MAX_BYTES:
        raise ValueError("Project file exceeds 1 MB")
    current = project_read(root, payload["path"])
    if current["revision"] != payload.get("revision"):
        raise ValueError("Project file changed remotely; reload before saving")
    if kind == "mcp":
        if current["readOnly"]:
            raise ValueError("Credential-bearing MCP configuration is read-only; use environment variable references")
        _, redacted = project_redact(content, path)
        if redacted:
            raise ValueError("Do not write credentials to MCP configuration; use environment variable references")
        if path.suffix == ".json":
            try:
                document = json.loads(content)
            except (TypeError, ValueError):
                raise ValueError("MCP JSON configuration must be valid JSON")
            if not isinstance(document, dict):
                raise ValueError("MCP JSON configuration must be an object")
    project_parent(root, path)
    mode = stat.S_IMODE(path.stat().st_mode) if path.exists() else 0o644
    descriptor, temporary = tempfile.mkstemp(prefix=".agentc2-inspector-", dir=str(path.parent))
    try:
        with os.fdopen(descriptor, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        os.chmod(temporary, mode)
        os.replace(temporary, path)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)
    return project_read(root, payload["path"])
