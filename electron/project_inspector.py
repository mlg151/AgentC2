"""Project-scoped guidance, MCP, and skill inspection for the ephemeral helper."""
import ctypes
import errno
import fcntl
import hashlib
import json
import os
import re
import stat
import tempfile

try:
    import tomllib
except ModuleNotFoundError:  # Python 3.10: use the conservative text validator.
    tomllib = None


PROJECT_GUIDANCE = ("AGENTS.md", "CLAUDE.md")
PROJECT_MCP = (".mcp.json", ".agents/mcp_config.json", "opencode.json", ".codex/config.toml")
PROJECT_PATHS = PROJECT_GUIDANCE + PROJECT_MCP
PROJECT_SKILL_ROOTS = (".agents/skills", ".claude/skills", ".codex/skills", ".opencode/skills", "skills")
PROJECT_SKILL_NAME = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,79}$")
PROJECT_SENSITIVE_TEXT = re.compile(r"token|secret|password|api[_-]?key|authorization|credential|private[_-]?key|access[_-]?key", re.I)
PROJECT_MAX_BYTES = 1_000_000
PROJECT_DIRECTORY_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
PROJECT_FILE_FLAGS = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
PROJECT_SAFE_REFERENCE = re.compile(r"([\"'])(?:\$\{[A-Za-z_][A-Za-z0-9_]*\}|\{env:[A-Za-z_][A-Za-z0-9_]*\})\1")
PROJECT_TOML_ASSIGNMENT = re.compile(
    r"(?P<key>\"(?:[^\"\\]|\\.)*\"|'[^']*'|[A-Za-z0-9_.-]+)[ \t]*=[ \t]*"
    r"(?P<value>\"__AGENTC2_SAFE_REFERENCE__\"|'__AGENTC2_SAFE_REFERENCE__')"
)
PROJECT_TOML_ESCAPE = re.compile(r"\\(?:u([0-9A-Fa-f]{4})|U([0-9A-Fa-f]{8})|x([0-9A-Fa-f]{2})|(.))", re.S)


def project_root(payload):
    value = payload.get("project")
    if not isinstance(value, str) or not value.startswith("/") or len(value) > 4096 or "\0" in value or "\\" in value:
        raise ValueError("Invalid project directory")
    parts = value[1:].split("/")
    if any(part in ("", ".", "..") for part in parts):
        raise ValueError("Invalid project directory")
    current = None
    try:
        current = os.open("/", PROJECT_DIRECTORY_FLAGS)
        for part in parts:
            following = os.open(part, PROJECT_DIRECTORY_FLAGS, dir_fd=current)
            os.close(current)
            current = following
        return current
    except OSError:
        if current is not None:
            os.close(current)
        raise ValueError("Project must be a real absolute directory") from None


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
    return parts, project_kind(value)


def project_directory_identity(info):
    return info.st_dev, info.st_ino


def project_rename_noreplace(directory, source, destination):
    try:
        renameat2 = ctypes.CDLL(None, use_errno=True).renameat2
    except (AttributeError, OSError):
        raise ValueError("Safe project parent creation is unavailable on this host") from None
    renameat2.argtypes = [ctypes.c_int, ctypes.c_char_p, ctypes.c_int, ctypes.c_char_p, ctypes.c_uint]
    renameat2.restype = ctypes.c_int
    if renameat2(directory, os.fsencode(source), directory, os.fsencode(destination), 1) == 0:
        return
    error = ctypes.get_errno()
    if error in (errno.EEXIST, errno.ENOENT, errno.ENOTDIR, errno.ELOOP, errno.ENOTEMPTY):
        raise ValueError("Project parent changed remotely; reload before saving")
    raise ValueError("Safe project parent creation is unavailable on this host")


def project_create_directory(directory, name):
    temporary = None
    for _ in range(100):
        candidate = ".agentc2-inspector-dir-" + next(tempfile._get_candidate_names())
        try:
            os.mkdir(candidate, mode=0o700, dir_fd=directory)
            temporary = candidate
            break
        except FileExistsError:
            continue
    if temporary is None:
        raise ValueError("Could not allocate a project inspector directory")
    descriptor = None
    info = None
    try:
        path_info = os.stat(temporary, dir_fd=directory, follow_symlinks=False)
        info = path_info
        descriptor = os.open(temporary, PROJECT_DIRECTORY_FLAGS, dir_fd=directory)
        info = os.fstat(descriptor)
        if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid()
                or stat.S_IMODE(info.st_mode) != 0o700
                or project_directory_identity(path_info) != project_directory_identity(info)):
            raise ValueError("Project parent changed remotely; reload before saving")
        # Install the already-open staging inode without replacing an existing
        # directory. A substituted destination therefore fails instead of
        # redirecting subsequent descriptor-relative writes outside the root.
        project_rename_noreplace(directory, temporary, name)
        installed = os.stat(name, dir_fd=directory, follow_symlinks=False)
        if project_directory_identity(installed) != project_directory_identity(info):
            raise ValueError("Project parent changed remotely; reload before saving")
        return descriptor, project_directory_identity(info)
    except BaseException as error:
        if info is not None:
            try:
                current_info = os.stat(temporary, dir_fd=directory, follow_symlinks=False)
                if project_directory_identity(current_info) == project_directory_identity(info):
                    os.rmdir(temporary, dir_fd=directory)
            except OSError:
                pass
        if descriptor is not None:
            os.close(descriptor)
        if isinstance(error, OSError):
            raise ValueError("Project parent changed remotely; reload before saving") from None
        raise


def project_open_directory(root, parts, create=False, created=None):
    owned_root = None
    if not isinstance(root, int):
        owned_root = project_root({"project": str(root)})
        root = owned_root
    current = None
    try:
        current = os.dup(root)
        for index, part in enumerate(parts):
            following = None
            try:
                if create:
                    # Existing prefixes are safe only when the no-follow open,
                    # path stat, and descriptor identity all agree. Verify the
                    # preceding prefix again before creating a child below it.
                    if created:
                        project_verify_created(root, created)
                    try:
                        following = os.open(part, PROJECT_DIRECTORY_FLAGS, dir_fd=current)
                    except FileNotFoundError:
                        following, identity = project_create_directory(current, part)
                    else:
                        path_info = os.stat(part, dir_fd=current, follow_symlinks=False)
                        info = os.fstat(following)
                        if (not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid()
                                or not stat.S_ISDIR(path_info.st_mode)
                                or project_directory_identity(path_info) != project_directory_identity(info)):
                            raise ValueError("Project parent changed remotely; reload before saving")
                        identity = project_directory_identity(info)
                    if created is not None:
                        created.append((tuple(parts[:index + 1]), identity))
                else:
                    following = os.open(part, PROJECT_DIRECTORY_FLAGS, dir_fd=current)
                os.close(current)
                current = following
                following = None
            except BaseException:
                if following is not None:
                    os.close(following)
                raise
        return current
    except BaseException:
        if current is not None:
            os.close(current)
        raise
    finally:
        if owned_root is not None:
            os.close(owned_root)


def project_directory(root, relative):
    try:
        return project_open_directory(root, relative.split("/"))
    except OSError:
        return None


def project_exists(root, parts):
    parent = None
    descriptor = None
    try:
        parent = project_open_directory(root, parts[:-1])
        descriptor = os.open(parts[-1], PROJECT_FILE_FLAGS, dir_fd=parent)
        return stat.S_ISREG(os.fstat(descriptor).st_mode)
    except (OSError, ValueError):
        return False
    finally:
        if descriptor is not None:
            os.close(descriptor)
        if parent is not None:
            os.close(parent)


def project_files(root):
    entries = []
    for value in PROJECT_PATHS:
        try:
            parts, kind = project_path(root, value)
            exists = project_exists(root, parts)
        except (OSError, ValueError):
            exists, kind = False, project_kind(value)
        entries.append({"path": value, "kind": kind, "exists": exists})
    for skill_root in PROJECT_SKILL_ROOTS:
        directory = project_directory(root, skill_root)
        if directory is None:
            continue
        try:
            children = os.listdir(directory)
        except OSError:
            continue
        finally:
            os.close(directory)
        for name in children:
            if not PROJECT_SKILL_NAME.fullmatch(name):
                continue
            value = f"{skill_root}/{name}/SKILL.md"
            try:
                parts, kind = project_path(root, value)
                if project_exists(root, parts):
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


def project_toml_unescape(value):
    def replace(match):
        digits = match.group(1) or match.group(2) or match.group(3)
        if digits:
            try:
                return chr(int(digits, 16))
            except (ValueError, OverflowError):
                return match.group(0)
        escaped = match.group(4)
        return {"b": "\b", "t": "\t", "n": "\n", "f": "\f", "r": "\r"}.get(escaped, escaped)
    return PROJECT_TOML_ESCAPE.sub(replace, value)


def project_toml_safe(value, path=(), dotted=True):
    if isinstance(value, dict):
        for key, item in value.items():
            key_path = path + (str(key),)
            sensitive = project_sensitive_key(key) or (dotted and project_sensitive_key(".".join(key_path)))
            if sensitive and not project_safe_reference(item):
                return False
            if not project_toml_safe(item, key_path, dotted):
                return False
    elif isinstance(value, list):
        return all(project_toml_safe(item, path, dotted) for item in value)
    elif isinstance(value, str) and not project_safe_reference(value):
        return not PROJECT_SENSITIVE_TEXT.search(value)
    return True


def project_toml_sensitive(text):
    decoded = project_toml_unescape(text)
    return bool(PROJECT_SENSITIVE_TEXT.search(text)
                or PROJECT_SENSITIVE_TEXT.search(re.sub(r"\s+", "", text))
                or project_sensitive_key(decoded))


def project_toml_comments(text):
    comments = []
    index = 0
    while index < len(text):
        if text[index] == "#":
            end = text.find("\n", index)
            if end < 0:
                end = len(text)
            comments.append(text[index:end])
            index = end
            continue
        if text[index] not in "'\"":
            index += 1
            continue
        quote = text[index]
        triple = text.startswith(quote * 3, index)
        index += 3 if triple else 1
        closed = False
        while index < len(text):
            if quote == '"' and text[index] == "\\":
                index += 2
                continue
            if triple and text.startswith(quote * 3, index):
                index += 3
                closed = True
                break
            if not triple and text[index] == quote:
                index += 1
                closed = True
                break
            index += 1
        if not closed:
            return None
    return comments


def project_toml_safe_text(text):
    comments = project_toml_comments(text)
    # A backslash in a comment is ambiguous on tomllib hosts; fail closed just
    # as the Python 3.10 text fallback does rather than risking an escaped key.
    if comments is None or any(project_toml_sensitive(comment) or "\\" in comment for comment in comments):
        return False
    masked = PROJECT_SAFE_REFERENCE.sub('"__AGENTC2_SAFE_REFERENCE__"', text)

    def mask_safe_assignment(match):
        key = project_toml_unescape(match.group("key").strip("\"'"))
        return 'safe = ""' if project_sensitive_key(key) else match.group(0)

    masked = PROJECT_TOML_ASSIGNMENT.sub(mask_safe_assignment, masked)
    return not project_toml_sensitive(masked)


def project_json_reject_constant(value):
    raise ValueError("Non-finite JSON number")


def project_json_loads(text):
    def unique_object(pairs):
        result = {}
        for key, value in pairs:
            if key in result:
                raise ValueError("Duplicate JSON key")
            result[key] = value
        return result
    return json.loads(text, object_pairs_hook=unique_object, parse_constant=project_json_reject_constant)


def project_redact(text, path):
    path = str(path)
    if path.endswith(".json"):
        try:
            document = project_json_loads(text)
        except (TypeError, ValueError):
            return "[redacted]\n", True
        if not project_toml_safe(document, dotted=False):
            return "[redacted]\n", True
        return text, False
    if path.endswith(".toml"):
        if tomllib is not None:
            try:
                document = tomllib.loads(text)
            except (TypeError, ValueError):
                return "[redacted MCP configuration]\n", True
            if not project_toml_safe(document) or not project_toml_safe_text(text):
                return "[redacted MCP configuration]\n", True
            return text, False
        # Without tomllib we cannot safely decode TOML escapes in keys.
        # Fail closed for any backslash instead of returning original text that
        # a different parser could interpret as a credential-bearing key.
        if "\\" in text or not project_toml_safe_text(text):
            return "[redacted MCP configuration]\n", True
        return text, False
    return text, False


def project_file_state(info):
    return (info.st_dev, info.st_ino, info.st_mode, info.st_uid, info.st_nlink, info.st_size, info.st_mtime_ns, info.st_ctime_ns)


def project_read_fd(descriptor):
    before = os.fstat(descriptor)
    if before.st_size > PROJECT_MAX_BYTES:
        raise ValueError("Project file exceeds 1 MB")
    data = bytearray()
    while True:
        chunk = os.read(descriptor, 65536)
        if not chunk:
            break
        data.extend(chunk)
        if len(data) > PROJECT_MAX_BYTES:
            raise ValueError("Project file exceeds 1 MB")
    after = os.fstat(descriptor)
    if project_file_state(before) != project_file_state(after):
        raise ValueError("Project file changed while reading")
    return bytes(data), after


def project_missing(value, kind):
    return {"path": value, "kind": kind, "exists": False, "content": "", "revision": project_revision(None), "readOnly": False}


def project_os_error(error):
    if error.errno == errno.ELOOP:
        return ValueError("Project paths may not contain symlinks")
    return ValueError("Project path is unsafe or unavailable")


def project_read(root, value, snapshot=None):
    root_path = None if isinstance(root, int) else str(root)
    owned_root = None
    if root_path is not None:
        owned_root = project_root({"project": root_path})
        root = owned_root
    parent = None
    descriptor = None
    try:
        parts, kind = project_path(root, value)
        try:
            parent = project_open_directory(root, parts[:-1])
            descriptor = os.open(parts[-1], PROJECT_FILE_FLAGS, dir_fd=parent)
        except FileNotFoundError:
            result = project_missing(value, kind)
            if snapshot is not None:
                snapshot.update(parent=parent, identity=None, info=None, revision=result["revision"])
                parent = None
            return result
        except OSError as error:
            raise project_os_error(error) from None
        info = os.fstat(descriptor)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_nlink != 1:
            raise ValueError("Project file is not a safe regular file")
        data, info = project_read_fd(descriptor)
        try:
            path_info = os.stat(parts[-1], dir_fd=parent, follow_symlinks=False)
        except OSError:
            raise ValueError("Project file changed while reading") from None
        if project_file_state(path_info) != project_file_state(info):
            raise ValueError("Project file changed while reading")
        project_parent_matches(root, parts, parent)
        if root_path is not None:
            project_root_matches(root, root_path)
        try:
            text = data.decode("utf-8")
        except UnicodeDecodeError:
            raise ValueError("Project files must be UTF-8") from None
        read_only = False
        if kind == "mcp":
            text, read_only = project_redact(text, value)
        result = {"path": value, "kind": kind, "exists": True, "content": text, "revision": project_revision(data), "readOnly": read_only}
        if snapshot is not None:
            snapshot.update(parent=parent, identity=(info.st_dev, info.st_ino), info=info, revision=result["revision"])
            parent = None
        return result
    finally:
        if descriptor is not None:
            os.close(descriptor)
        if parent is not None:
            os.close(parent)
        if owned_root is not None:
            os.close(owned_root)


def project_inspect(payload):
    root = project_root(payload)
    try:
        # Inspect and save cooperate through the project directory itself.
        # A shared lock keeps a save from replacing files during this snapshot.
        try:
            fcntl.flock(root, fcntl.LOCK_SH)
        except OSError:
            raise ValueError("Project directory locking is unavailable; inspect was not performed") from None
        project_root_matches(root, payload["project"])
        result = {"project": payload["project"], "files": project_files(root)}
        if payload.get("path") is not None:
            result["file"] = project_read(root, payload["path"])
        project_root_matches(root, payload["project"])
        return result
    finally:
        os.close(root)


def project_same_directory(first, second):
    left, right = os.fstat(first), os.fstat(second)
    return (left.st_dev, left.st_ino) == (right.st_dev, right.st_ino)


def project_root_matches(root, project):
    try:
        other = project_root({"project": project})
    except ValueError:
        raise ValueError("Project directory changed remotely; reload before saving") from None
    try:
        if not project_same_directory(root, other):
            raise ValueError("Project directory changed remotely; reload before saving")
    finally:
        os.close(other)


def project_parent_matches(root, parts, parent):
    try:
        actual = project_open_directory(root, parts[:-1])
    except OSError:
        raise ValueError("Project parent changed remotely; reload before saving") from None
    try:
        if not project_same_directory(actual, parent):
            raise ValueError("Project parent changed remotely; reload before saving")
    finally:
        os.close(actual)


def project_verify_created(root, created):
    for prefix, expected in created:
        actual = None
        try:
            actual = project_open_directory(root, list(prefix))
            if project_directory_identity(os.fstat(actual)) != expected:
                raise ValueError("Project parent changed remotely; reload before saving")
        except (OSError, ValueError):
            raise ValueError("Project parent changed remotely; reload before saving") from None
        finally:
            if actual is not None:
                os.close(actual)


def project_verify_target(parent, name, snapshot):
    try:
        descriptor = os.open(name, PROJECT_FILE_FLAGS, dir_fd=parent)
    except FileNotFoundError:
        if snapshot["identity"] is not None:
            raise ValueError("Project file changed remotely; reload before saving. Cooperating editors must flock the project directory; non-cooperating writers are not fenced") from None
        return
    except OSError as error:
        raise project_os_error(error) from None
    try:
        info = os.fstat(descriptor)
        if snapshot["identity"] is None or (info.st_dev, info.st_ino) != snapshot["identity"] or project_file_state(info) != project_file_state(snapshot["info"]):
            raise ValueError("Project file changed remotely; reload before saving. Cooperating editors must flock the project directory; non-cooperating writers are not fenced")
        try:
            data, current_info = project_read_fd(descriptor)
        except ValueError:
            raise ValueError("Project file changed remotely; reload before saving. Cooperating editors must flock the project directory; non-cooperating writers are not fenced") from None
        if project_revision(data) != snapshot["revision"]:
            raise ValueError("Project file changed remotely; reload before saving. Cooperating editors must flock the project directory; non-cooperating writers are not fenced")
        try:
            path_info = os.stat(name, dir_fd=parent, follow_symlinks=False)
        except OSError:
            raise ValueError("Project file changed remotely; reload before saving. Cooperating editors must flock the project directory; non-cooperating writers are not fenced") from None
        if project_file_state(path_info) != project_file_state(current_info):
            raise ValueError("Project file changed remotely; reload before saving. Cooperating editors must flock the project directory; non-cooperating writers are not fenced")
    finally:
        os.close(descriptor)


def project_temporary(parent):
    if os.path.isdir("/proc/self/fd"):
        # mkstemp has no dir_fd argument; this procfs path stays anchored to
        # the already opened parent directory on Linux.
        descriptor, temporary = tempfile.mkstemp(prefix=".agentc2-inspector-", dir=f"/proc/self/fd/{parent}")
        return os.path.basename(temporary), descriptor
    for _ in range(100):
        name = ".agentc2-inspector-" + next(tempfile._get_candidate_names())
        try:
            descriptor = os.open(name, os.O_CREAT | os.O_EXCL | os.O_WRONLY | os.O_NOFOLLOW, 0o600, dir_fd=parent)
            return name, descriptor
        except FileExistsError:
            continue
    raise ValueError("Could not allocate a project inspector temporary file")


def project_save(payload):
    root = project_root(payload)
    parent = None
    temporary = None
    temporary_path = None
    created = []
    try:
        # Cooperating inspectors use LOCK_SH and editors use LOCK_EX on this
        # directory for the whole read/validate/replace transaction. This is a
        # cooperative protocol, not a compare-and-swap for arbitrary writers.
        try:
            fcntl.flock(root, fcntl.LOCK_EX)
        except OSError:
            raise ValueError("Project directory locking is unavailable; save was not performed") from None
        project_root_matches(root, payload["project"])
        value = payload.get("path")
        parts, kind = project_path(root, value)
        content = payload.get("content")
        if not isinstance(content, str) or "\0" in content:
            raise ValueError("Invalid project file content")
        try:
            data = content.encode("utf-8")
        except UnicodeEncodeError:
            raise ValueError("Invalid project file content") from None
        if len(data) > PROJECT_MAX_BYTES:
            raise ValueError("Project file exceeds 1 MB")
        snapshot = {}
        current = project_read(root, value, snapshot)
        parent = snapshot.pop("parent", None)
        if current["revision"] != payload.get("revision"):
            raise ValueError("Project file changed remotely; reload before saving. Cooperating editors must flock the project directory; non-cooperating writers are not fenced")
        if kind == "mcp":
            if current["readOnly"]:
                raise ValueError("MCP configuration is read-only because it contains credentials or cannot be validated safely; use environment variable references")
            if value.endswith(".json"):
                try:
                    document = project_json_loads(content)
                except (TypeError, ValueError):
                    raise ValueError("MCP JSON configuration must be valid JSON with unique keys") from None
                if not isinstance(document, dict):
                    raise ValueError("MCP JSON configuration must be an object")
            _, redacted = project_redact(content, value)
            if redacted:
                raise ValueError("Do not write credentials or ambiguous MCP configuration; use environment variable references")
        if parent is None:
            # The initial read proved at least one parent was missing. Open and
            # identity-check any existing safe prefix, creating only the missing
            # components and retaining every prefix identity for revalidation.
            parent = project_open_directory(root, parts[:-1], create=True, created=created)
            project_verify_created(root, created)
        # Check the path-backed location before even creating a temporary file.
        project_root_matches(root, payload["project"])
        project_parent_matches(root, parts, parent)
        mode = stat.S_IMODE(snapshot["info"].st_mode) if snapshot["info"] is not None else 0o644
        temporary, descriptor = project_temporary(parent)
        temporary_path = "/".join(parts[:-1] + [temporary])
        with os.fdopen(descriptor, "wb") as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
            # Revalidate the target and every newly created parent after temp
            # creation. Cooperating writers are excluded by the directory flock;
            # a non-cooperating writer can still win after the final check, so
            # this is deliberately not advertised as arbitrary-writer CAS.
            project_verify_target(parent, parts[-1], snapshot)
            project_verify_created(root, created)
            project_root_matches(root, payload["project"])
            project_parent_matches(root, parts, parent)
            # Resolve both names from the project descriptor, not from a parent
            # directory that a non-cooperating writer may have moved outside it.
            try:
                os.replace(temporary_path, "/".join(parts), src_dir_fd=root, dst_dir_fd=root)
            except OSError:
                raise ValueError("Project file changed remotely or could not be replaced; reload before saving") from None
            temporary = None
            temporary_path = None
            # The open descriptor still names our inode after the rename. Apply
            # the final mode only now, after the content has left the staging
            # name; the staging inode was 0600 through write and fsync.
            os.fchmod(stream.fileno(), mode)
        result = project_read(root, value)
        if result["revision"] != project_revision(data) or result.get("content") != content:
            raise ValueError("Project file changed remotely during save; reload before saving")
        project_verify_created(root, created)
        project_root_matches(root, payload["project"])
        project_parent_matches(root, parts, parent)
        return result
    finally:
        if temporary is not None and parent is not None:
            try:
                # This fd still names the inode where our staging file was
                # created, even if a non-cooperating writer moved that inode.
                # Only unlink our random staging name, never the target path.
                os.unlink(temporary, dir_fd=parent)
            except OSError:
                pass
        if parent is not None:
            os.close(parent)
        os.close(root)
