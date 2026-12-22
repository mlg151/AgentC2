//! Owned-worktree records and diff review logic — the pure half of the
//! deployed `electron/worktrees.py` and `electron/worktree-diff.py`.
//!
//! Records are the same private JSON ownership files the deployed v0.4.19
//! helper writes under `~/.cache/agent-hq/worktrees/records/`, so a worktree
//! owned by the deployed app opens here unchanged. The digests are computed
//! with a Python-`json.dumps`-compatible serializer: the deployed helper's
//! `requestDigest` uses `json.dumps(request, sort_keys=True)` (default
//! separators, `ensure_ascii=True`) and its recovery revision uses
//! `separators=(",", ":")` with `ensure_ascii=False`. A Rust retry of a
//! deployed record must reproduce those bytes exactly or every recovery check
//! would fail.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

/// The deployed ownership-record root, under the user's cache directory.
pub const WORKTREE_ROOT_RELPATH: [&str; 3] = [".cache", "agent-hq", "worktrees"];
/// The deployed SitRep patch ceiling: 512 KB, binary patches refused.
pub const SITREP_PATCH_LIMIT: usize = 512_000;
/// The deployed per-file diff display limit.
pub const DIFF_LIMIT: usize = 512_000;
/// The deployed changed-file ceiling for one diff review.
pub const DIFF_FILES_LIMIT: usize = 100;
/// The deployed artifact-inspection size ceiling.
pub const ARTIFACT_LIMIT: u64 = 256_000;

/// The deployed `WORKTREE_ID`: 32 lowercase hex characters.
pub fn valid_operation_id(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The deployed `WORKTREE_SLUG`: lowercase letters, digits, and hyphens,
/// starting with a letter or digit, at most 40 characters.
pub fn valid_slug(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 40
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// The deployed `worktree_file`: the private record path for one operation.
pub fn record_path(root: &Path, operation_id: &str) -> Result<PathBuf, String> {
    if !valid_operation_id(operation_id) {
        return Err("Invalid worktree operation ID".into());
    }
    Ok(root.join("records").join(format!("{operation_id}.json")))
}

/// The deployed `token`: the SHA-256 of the operation ID, in hex.
pub fn token(operation_id: &str) -> String {
    sha256_hex(operation_id.as_bytes())
}

/// The deterministic branch, tmux name, and owned path one operation derives.
pub struct Derived {
    pub branch: String,
    pub name: String,
    pub path: PathBuf,
}

/// The deployed derivations: `agentc2/<slug>-<token[:16]>`, `hq-<token[:12]>`,
/// and `WORKTREE_ROOT/paths/<sha256(repository)[:16]>/<operationId>`.
pub fn derive(root: &Path, operation_id: &str, repository: &str, slug: &str) -> Derived {
    let digest = token(operation_id);
    let repository_digest = sha256_hex(repository.as_bytes());
    Derived {
        branch: format!("agentc2/{slug}-{}", &digest[..16]),
        name: format!("hq-{}", &digest[..12]),
        path: root
            .join("paths")
            .join(&repository_digest[..16])
            .join(operation_id),
    }
}

/// Whether a record's recorded identity still matches the deterministic
/// derivation for its operation ID and repository (the deployed
/// `worktree_state` ownership test's first half).
pub fn identity_matches(record: &Value, root: &Path) -> bool {
    let (Some(operation_id), Some(repository), Some(slug)) = (
        record.get("operationId").and_then(Value::as_str),
        record.get("repository").and_then(Value::as_str),
        record.get("slug").and_then(Value::as_str),
    ) else {
        return false;
    };
    if !valid_operation_id(operation_id) || !valid_slug(slug) {
        return false;
    }
    let derived = derive(root, operation_id, repository, slug);
    record.get("name").and_then(Value::as_str) == Some(derived.name.as_str())
        && record.get("branch").and_then(Value::as_str) == Some(derived.branch.as_str())
        && record.get("path").and_then(Value::as_str).map(Path::new) == Some(derived.path.as_path())
}

/// The deployed `worktree_save` serialization: `json.dumps(record,
/// sort_keys=True)` — sorted keys, default separators, ASCII-escaped strings.
pub fn save_bytes(record: &Value) -> Vec<u8> {
    python_dumps(record)
}

/// The deployed recovery-revision serialization:
/// `json.dumps(snapshot, sort_keys=True, separators=(",", ":"),
/// ensure_ascii=False)`.
pub fn revision_bytes(snapshot: &Value) -> Vec<u8> {
    python_dumps_compact(snapshot)
}

/// The deployed `requestDigest`: SHA-256 over `json.dumps(request,
/// sort_keys=True)` bytes.
pub fn request_digest(request: &Value) -> String {
    sha256_hex(&save_bytes(request))
}

/// The deployed recovery revision: SHA-256 over the compact, raw-UTF-8
/// serialization of the record-plus-status snapshot.
pub fn revision_digest(snapshot: &Value) -> String {
    sha256_hex(&revision_bytes(snapshot))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

// ---------------------------------------------------------------------------
// Python-`json.dumps`-compatible serialization. Only the value shapes the
// deployed helper produces appear in these documents: objects, arrays,
// strings, booleans, null, and integers.
// ---------------------------------------------------------------------------

/// `json.dumps(value, sort_keys=True)` with the default separators and
/// `ensure_ascii=True`.
fn python_dumps(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    python_write(&mut out, value, true, ", ", ": ", true);
    out
}

/// `json.dumps(value, sort_keys=True, separators=(",", ":"),
/// ensure_ascii=False)`.
fn python_dumps_compact(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    python_write(&mut out, value, true, ",", ":", false);
    out
}

fn python_write(
    out: &mut Vec<u8>,
    value: &Value,
    sort_keys: bool,
    item: &str,
    key: &str,
    ascii: bool,
) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(flag) => out.extend_from_slice(if *flag { b"true" } else { b"false" }),
        Value::Number(number) => {
            // Records carry integers only; a float would need Python's repr,
            // which never occurs in an ownership record or SitRep source.
            if let Some(integer) = number.as_i64() {
                out.extend_from_slice(integer.to_string().as_bytes());
            } else if let Some(integer) = number.as_u64() {
                out.extend_from_slice(integer.to_string().as_bytes());
            } else {
                out.extend_from_slice(number.to_string().as_bytes());
            }
        }
        Value::String(text) => python_string(out, text, ascii),
        Value::Array(items) => {
            out.push(b'[');
            for (index, entry) in items.iter().enumerate() {
                if index > 0 {
                    out.extend_from_slice(item.as_bytes());
                }
                python_write(out, entry, sort_keys, item, key, ascii);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            if sort_keys {
                keys.sort();
            }
            out.push(b'{');
            for (index, entry_key) in keys.iter().enumerate() {
                if index > 0 {
                    out.extend_from_slice(item.as_bytes());
                }
                python_string(out, entry_key, ascii);
                out.extend_from_slice(key.as_bytes());
                python_write(out, &map[*entry_key], sort_keys, item, key, ascii);
            }
            out.push(b'}');
        }
    }
}

/// One JSON string with Python's escaping: `"` and `\` always, the five
/// two-character control shortcuts, `\u00XX` for the remaining C0 controls,
/// and — with `ensure_ascii` — `\uXXXX` (lowercase, surrogate pairs above
/// U+FFFF) for every non-ASCII code point.
fn python_string(out: &mut Vec<u8>, text: &str, ascii: bool) {
    out.push(b'"');
    for character in text.chars() {
        match character {
            '"' => out.extend_from_slice(b"\\\""),
            '\\' => out.extend_from_slice(b"\\\\"),
            '\u{08}' => out.extend_from_slice(b"\\b"),
            '\u{0c}' => out.extend_from_slice(b"\\f"),
            '\n' => out.extend_from_slice(b"\\n"),
            '\r' => out.extend_from_slice(b"\\r"),
            '\t' => out.extend_from_slice(b"\\t"),
            character if character < '\u{20}' => {
                out.extend_from_slice(format!("\\u{:04x}", character as u32).as_bytes());
            }
            character if ascii && character > '\u{7f}' => {
                let code = character as u32;
                if code <= 0xFFFF {
                    out.extend_from_slice(format!("\\u{code:04x}").as_bytes());
                } else {
                    let shifted = code - 0x1_0000;
                    let high = 0xD800 + (shifted >> 10);
                    let low = 0xDC00 + (shifted & 0x3FF);
                    out.extend_from_slice(format!("\\u{high:04x}\\u{low:04x}").as_bytes());
                }
            }
            character => {
                let mut buffer = [0u8; 4];
                out.extend_from_slice(character.encode_utf8(&mut buffer).as_bytes());
            }
        }
    }
    out.push(b'"');
}

/// The deployed `worktree_load` integrity check: a record whose
/// `operationId` differs from the file name has changed underneath us. The
/// file-safety guards (symlink, owner) live with the host-side IO, which is
/// where `rustix` provides them.
pub fn record_matches_file(document: &Value, operation_id: &str) -> bool {
    document.get("operationId").and_then(Value::as_str) == Some(operation_id)
}

// ---------------------------------------------------------------------------
// Diff parsing (the pure half of `electron/worktree-diff.py`).
// ---------------------------------------------------------------------------

/// One changed file of an owned worktree, as the deployed `diff_paths`
/// reports it: the sorted union of staged, unstaged, and untracked
/// NUL-separated names, each with its stable opaque ID and raw path bytes.
pub struct DiffPath {
    pub id: String,
    pub path: Vec<u8>,
    pub staged: bool,
    pub unstaged: bool,
    pub untracked: bool,
}

/// The deployed `diff_paths` assembly with raw path bytes (the host needs
/// them verbatim as `git` arguments).
pub fn diff_paths(
    staged: &[u8],
    unstaged: &[u8],
    untracked: &[u8],
) -> Result<Vec<DiffPath>, String> {
    let names = |data: &[u8]| -> Vec<Vec<u8>> {
        data.split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(<[u8]>::to_vec)
            .collect::<Vec<_>>()
    };
    let staged = names(staged);
    let unstaged = names(unstaged);
    let untracked = names(untracked);
    let mut paths: Vec<Vec<u8>> = staged
        .iter()
        .chain(unstaged.iter())
        .chain(untracked.iter())
        .cloned()
        .collect();
    paths.sort();
    paths.dedup();
    if paths.len() > DIFF_FILES_LIMIT {
        return Err("More than 100 changed files; narrow the task before opening its diff".into());
    }
    let contains = |needle: &[Vec<u8>], path: &[u8]| needle.iter().any(|entry| entry == path);
    Ok(paths
        .iter()
        .map(|path| DiffPath {
            id: sha256_hex(path),
            path: path.clone(),
            staged: contains(&staged, path),
            unstaged: contains(&unstaged, path),
            untracked: contains(&untracked, path),
        })
        .collect())
}

/// The renderer-facing changed-file list: the same assembly as `diff_paths`,
/// serialized without the raw path bytes.
pub fn diff_path_list(
    staged: &[u8],
    unstaged: &[u8],
    untracked: &[u8],
) -> Result<Vec<Value>, String> {
    Ok(diff_paths(staged, unstaged, untracked)?
        .into_iter()
        .map(|entry| {
            json!({
                "id": entry.id,
                "path": String::from_utf8_lossy(&entry.path),
                "staged": entry.staged,
                "unstaged": entry.unstaged,
                "untracked": entry.untracked,
            })
        })
        .collect())
}

/// One parsed hunk: its stable ID, raw text, and whether an action applies.
pub struct ParsedHunk {
    pub id: String,
    pub text: String,
    pub actionable: bool,
}

/// Whether `needle` occurs anywhere in `haystack`.
fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .windows(needle.len())
        .any(|window| window == needle)
}

/// The deployed `parse`: split a diff on `@@ ` lines, keeping the header,
/// detecting binary changes and file-mode changes, and giving each hunk the
/// ID the deployed renderer acts on.
pub fn parse_diff(data: &[u8]) -> (Vec<u8>, Vec<ParsedHunk>, bool, bool) {
    let lines = split_lines_keep_ends(data);
    let positions: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.starts_with(b"@@ "))
        .map(|(index, _)| index)
        .collect();
    let header = if positions.is_empty() {
        data.to_vec()
    } else {
        lines[..positions[0]].concat()
    };
    let binary =
        contains_bytes(data, b"Binary files ") || contains_bytes(data, b"GIT binary patch");
    let flags: [&[u8]; 6] = [
        b"old mode ",
        b"new mode ",
        b"new file mode ",
        b"deleted file mode ",
        b"rename from ",
        b"rename to ",
    ];
    let mode = flags.iter().any(|flag| contains_bytes(&header, flag));
    let mut hunks = Vec::new();
    for (number, start) in positions.iter().enumerate() {
        let end = positions.get(number + 1).copied().unwrap_or(lines.len());
        let raw: Vec<u8> = lines[*start..end].concat();
        hunks.push(ParsedHunk {
            id: hunk_id(number, &raw),
            text: String::from_utf8_lossy(&raw).into_owned(),
            actionable: !mode && !binary,
        });
    }
    (header, hunks, binary, mode)
}

/// The deployed hunk ID: SHA-256 over the hunk index as four big-endian bytes
/// followed by the raw hunk text.
pub fn hunk_id(number: usize, raw: &[u8]) -> String {
    let mut digest = Sha256::new();
    digest.update((number as u32).to_be_bytes());
    digest.update(raw);
    sha256_hex(&digest.finalize())
}

/// Python `bytes.splitlines(keepends=True)`: split on `\r\n`, `\r`, and `\n`,
/// keeping the terminators. Git diff text never contains the other
/// universal-newline forms.
/// Split `data` into lines keeping their terminators, as Python's
/// `bytes.splitlines(keepends=True)` does.
pub fn split_lines_keep_ends(data: &[u8]) -> Vec<&[u8]> {
    let mut lines = Vec::new();
    let mut start = 0;
    let mut index = 0;
    while index < data.len() {
        match data[index] {
            b'\r' => {
                lines.push(&data[start..index + 1]);
                start = index + 1;
                if data.get(index + 1) == Some(&b'\n') {
                    index += 1;
                }
            }
            b'\n' => {
                lines.push(&data[start..index + 1]);
                start = index + 1;
            }
            _ => {}
        }
        index += 1;
    }
    if start < data.len() {
        lines.push(&data[start..]);
    }
    lines
}

/// The deployed artifact-path validation: relative, no traversal, and no
/// credential or internal Git files. Returns the split components.
pub fn validate_artifact_path(relative: &str) -> Result<Vec<String>, String> {
    if relative.is_empty()
        || relative.len() > 4096
        || relative.starts_with('/')
        || relative.contains('\\')
        || relative.contains('\0')
    {
        return Err("Artifact path must be relative to the owned worktree".into());
    }
    let parts: Vec<String> = relative.split('/').map(str::to_owned).collect();
    if parts
        .iter()
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err("Artifact path cannot traverse directories".into());
    }
    for part in &parts {
        let lower = part.to_lowercase();
        if lower.starts_with(".env")
            || lower.starts_with("id_rsa")
            || lower.starts_with("id_ed25519")
            || matches!(
                lower.as_str(),
                ".git" | ".ssh" | ".aws" | ".npmrc" | ".netrc"
            )
            || lower.contains("credential")
            || lower.contains("secret")
        {
            return Err(
                "Credential and internal Git files are excluded from artifact inspection".into(),
            );
        }
    }
    Ok(parts)
}

/// The deployed SitRep transfer validation: a 64-hex digest, a base64 patch
/// within the size ceiling whose SHA-256 matches, and no binary content.
pub fn validate_sitrep(patch_base64: &str, digest: &str) -> Result<Vec<u8>, String> {
    if !valid_sha256_hex(digest) {
        return Err("Invalid SitRep transfer".into());
    }
    let patch = decode_sitrep_patch(patch_base64)?;
    if sha256_hex(&patch) != digest {
        return Err("SitRep patch is too large, binary, or changed".into());
    }
    Ok(patch)
}

/// Decode the reviewed tracked patch before calculating its transfer digest.
pub fn decode_sitrep_patch(patch_base64: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    let patch = base64::engine::general_purpose::STANDARD
        .decode(patch_base64)
        .map_err(|_| "Invalid SitRep patch".to_owned())?;
    if patch.len() > SITREP_PATCH_LIMIT
        || patch.windows(16).any(|w| w == b"GIT binary patch")
        || patch.windows(13).any(|w| w == b"Binary files ")
    {
        return Err("SitRep patch is too large, binary, or changed".into());
    }
    Ok(patch)
}

pub fn valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The deployed admission validation shared by every worktree launch field
/// check: the base ref must be a short, non-flag string.
pub fn valid_base_ref(value: &str) -> bool {
    !value.is_empty() && value.len() <= 200 && !value.starts_with('-')
}

/// The isolated-task admission rule: a worktree launch needs a new agent,
/// never a resumed conversation or an existing background agent.
pub fn isolated_launch_allowed(
    provider: &str,
    conversation_id: Option<&Value>,
    agent_id: Option<&Value>,
) -> bool {
    matches!(provider, "codex" | "claude" | "antigravity" | "opencode")
        && conversation_id.is_none()
        && agent_id.is_none()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operation_ids_and_slugs_follow_the_deployed_shapes() {
        assert!(valid_operation_id(&"a".repeat(32)));
        assert!(valid_operation_id("0123456789abcdef0123456789abcdef"));
        assert!(!valid_operation_id(&"A".repeat(32)));
        assert!(!valid_operation_id(&"a".repeat(31)));
        assert!(!valid_operation_id("../record"));
        assert!(valid_slug("task"));
        assert!(valid_slug("a-b-c"));
        assert!(valid_slug(&"9".repeat(40)));
        assert!(!valid_slug(""));
        assert!(!valid_slug("-task"));
        assert!(!valid_slug("UPPER"));
        assert!(!valid_slug(&"a".repeat(41)));
        assert!(!valid_slug("ta_sk"));
    }

    #[test]
    fn derivations_are_deterministic_and_stable() {
        let root = Path::new("/owned");
        let first = derive(root, &"a".repeat(32), "/repo", "task");
        let again = derive(root, &"a".repeat(32), "/repo", "task");
        assert_eq!(first.branch, again.branch);
        assert_eq!(first.name, again.name);
        assert_eq!(first.path, again.path);
        assert!(first.branch.starts_with("agentc2/task-"));
        assert!(first.name.starts_with("hq-"));
        assert_eq!(first.name.len(), 15);
        assert!(first.branch.ends_with(&token(&"a".repeat(32))[..16]));
        let other = derive(root, &"b".repeat(32), "/repo", "task");
        assert_ne!(first.path, other.path);
        // A different repository root moves the owned path.
        let moved = derive(root, &"a".repeat(32), "/elsewhere", "task");
        assert_ne!(first.path, moved.path);
    }

    #[test]
    fn identity_matches_rejects_tampered_records() {
        use serde_json::Map;
        let root = Path::new("/owned");
        let derived = derive(root, &"c".repeat(32), "/repo", "task");
        let mut record = Map::new();
        record.insert("operationId".into(), json!("c".repeat(32)));
        record.insert("repository".into(), json!("/repo"));
        record.insert("slug".into(), json!("task"));
        record.insert("name".into(), json!(derived.name));
        record.insert("branch".into(), json!(derived.branch));
        record.insert("path".into(), json!(derived.path.to_string_lossy()));
        assert!(identity_matches(&Value::Object(record.clone()), root));
        record.insert("name".into(), json!("unrelated"));
        assert!(!identity_matches(&Value::Object(record.clone()), root));
        record.remove("name");
        assert!(!identity_matches(&Value::Object(record.clone()), root));
    }

    #[test]
    fn python_json_matches_the_deployed_dumps_forms() {
        // The deployed `json.dumps(request, sort_keys=True)`: sorted keys,
        // ", " and ": " separators, ASCII-escaped strings.
        let request = json!({"b": 1, "a": "x", "nested": {"z": true, "y": Value::Null}});
        assert_eq!(
            String::from_utf8(save_bytes(&request)).unwrap(),
            "{\"a\": \"x\", \"b\": 1, \"nested\": {\"y\": null, \"z\": true}}"
        );
        // The recovery revision: compact separators, raw UTF-8.
        let unicode = json!({"t": "café ✓", "n": [1, 2]});
        assert_eq!(
            String::from_utf8(revision_bytes(&unicode)).unwrap(),
            "{\"n\":[1,2],\"t\":\"café ✓\"}"
        );
        // Control characters and quotes escape in both forms; non-ASCII does
        // not in the compact form but does (with surrogate pairs) in the
        // ASCII form.
        let control = json!({"s": "a\u{1}b\"c\\d\ne\u{1F600}f"});
        let compact = String::from_utf8(revision_bytes(&control)).unwrap();
        assert!(
            compact.contains("a\\u0001b\\\"c\\\\d\\ne\u{1F600}f"),
            "{compact}"
        );
        let ascii = String::from_utf8(save_bytes(&control)).unwrap();
        assert!(ascii.contains("\\ud83d\\ude00"), "{ascii}");
        assert!(ascii.contains("\\u0001"));
    }

    #[test]
    fn digests_are_stable_across_key_order() {
        let first = json!({"a": "1", "b": {"c": "d"}});
        let reordered = json!({"b": {"c": "d"}, "a": "1"});
        assert_eq!(request_digest(&first), request_digest(&reordered));
        assert_eq!(revision_digest(&first), revision_digest(&reordered));
        assert_ne!(request_digest(&first), revision_digest(&first));
        // Known-answer vectors pin both deployed forms: the request digest is
        // the ASCII-escaped `{"a": "1"}` serialization and the revision is the
        // compact raw `{"a":"1"}` one.
        assert_eq!(
            request_digest(&json!({"a": "1"})),
            sha256_hex(b"{\"a\": \"1\"}")
        );
        assert_eq!(
            revision_digest(&json!({"a": "1"})),
            sha256_hex(b"{\"a\":\"1\"}")
        );
        // Non-ASCII separates the two forms: the request form escapes, the
        // revision form keeps raw UTF-8.
        let unicode = json!({"t": "café"});
        assert_eq!(
            request_digest(&unicode),
            sha256_hex(b"{\"t\": \"caf\\u00e9\"}")
        );
        assert_eq!(
            revision_digest(&unicode),
            sha256_hex("{\"t\":\"café\"}".as_bytes())
        );
    }

    #[test]
    fn path_lists_are_sorted_deduplicated_and_capped() {
        let staged = b"a.txt\0b.txt\0";
        let unstaged = b"b.txt\0c.txt\0";
        let untracked = b"c.txt\0d.txt\0";
        let paths = diff_path_list(staged, unstaged, untracked).unwrap();
        let names: Vec<&str> = paths.iter().map(|p| p["path"].as_str().unwrap()).collect();
        assert_eq!(names, ["a.txt", "b.txt", "c.txt", "d.txt"]);
        assert_eq!(paths[1]["staged"], true);
        assert_eq!(paths[1]["unstaged"], true);
        assert_eq!(paths[2]["untracked"], true);
        assert_eq!(paths[2]["unstaged"], true);
        assert_eq!(paths[0]["id"].as_str().unwrap().len(), 64);
        // The deployed ceiling refuses the review before any hunk action.
        let mut payload = Vec::new();
        for index in 0..101 {
            if index > 0 {
                payload.push(0);
            }
            payload.extend_from_slice(format!("file-{index:03}.txt").as_bytes());
        }
        payload.push(0);
        assert!(diff_path_list(&payload, b"", b"").is_err());
    }

    #[test]
    fn hunk_parsing_matches_the_deployed_ids_and_flags() {
        let diff = b"diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n@@ -1,2 +1,2 @@\n-old\n+new\n@@ -10,2 +10,2 @@\n-x\n+y\n";
        let (header, hunks, binary, mode) = parse_diff(diff);
        assert_eq!(
            header,
            b"diff --git a/f.txt b/f.txt\n--- a/f.txt\n+++ b/f.txt\n"
        );
        assert!(!binary);
        assert!(!mode);
        assert_eq!(hunks.len(), 2);
        assert!(hunks.iter().all(|hunk| hunk.actionable));
        assert_eq!(hunks[0].text, "@@ -1,2 +1,2 @@\n-old\n+new\n");
        // The ID is the deployed SHA-256 over the index bytes plus raw text.
        let mut digest = Sha256::new();
        digest.update(0u32.to_be_bytes());
        digest.update(hunks[0].text.as_bytes());
        assert_eq!(hunks[0].id, sha256_hex(&digest.finalize()));
        assert_ne!(hunks[0].id, hunks[1].id);
        // Binary and mode changes lose actionability.
        let binary = b"diff --git a/b.bin b/b.bin\nBinary files a/b.bin and b/b.bin differ\n";
        let (_, _, binary, _) = parse_diff(binary);
        assert!(binary);
        let mode = b"diff --git a/f b/f\nold mode 100644\nnew mode 100755\n";
        let (_, hunks, _, mode) = parse_diff(mode);
        assert!(mode);
        assert!(hunks.is_empty());
    }

    #[test]
    fn artifact_paths_exclude_traversal_and_credentials() {
        assert_eq!(
            validate_artifact_path("src/main.rs").unwrap(),
            ["src", "main.rs"]
        );
        for invalid in [
            "",
            "../x",
            "/etc/passwd",
            "a//b",
            "./x",
            "a/./b",
            "C:\\x",
            ".env",
            "a/.git/config",
            "id_rsa",
            "keys/secret.txt",
            ".npmrc",
            "deep/.aws/x",
        ] {
            assert!(validate_artifact_path(invalid).is_err(), "{invalid}");
        }
        // Case-insensitive credential rules.
        assert!(validate_artifact_path(".ENV").is_err());
        assert!(validate_artifact_path("creds/CREDENTIAL").is_err());
    }

    #[test]
    fn sitrep_validation_pins_size_digest_and_binary_rules() {
        use base64::Engine;
        let patch = b"diff --git a/f b/f\n";
        let digest = sha256_hex(patch);
        let encoded = base64::engine::general_purpose::STANDARD.encode(patch);
        assert_eq!(validate_sitrep(&encoded, &digest).unwrap(), patch);
        // A changed patch fails its digest.
        assert!(validate_sitrep(&encoded, &sha256_hex(b"other")).is_err());
        // Binary markers are refused even with a matching digest.
        let binary = b"GIT binary patch\nx\n";
        assert!(
            validate_sitrep(
                &base64::engine::general_purpose::STANDARD.encode(binary),
                &sha256_hex(binary)
            )
            .is_err()
        );
        assert!(validate_sitrep(&encoded, &"z".repeat(64)).is_err());
        // Oversized patches are refused.
        let large = vec![b'x'; SITREP_PATCH_LIMIT + 1];
        assert!(
            validate_sitrep(
                &base64::engine::general_purpose::STANDARD.encode(&large),
                &sha256_hex(&large)
            )
            .is_err()
        );
    }

    #[test]
    fn digests_match_the_deployed_python_byte_for_byte() {
        // Vectors captured from the deployed `electron/worktrees.py`
        // serialization (`json.dumps` with the two deployed forms) on the
        // v0.4.19 toolchain. A Rust retry of a deployed record must reproduce
        // these bytes or every cross-version recovery check would fail.
        let rich = json!({
            "operationId": "a".repeat(32),
            "title": "café ✓",
            "hasInstructions": true,
            "sitrepSource": Value::Null,
            "nested": {"z": [1, 2, {"k": "v"}], "a": Value::Null},
            "ctrl": "a\u{1}b\"c\\d\ne\u{1F600}f",
        });
        assert_eq!(
            String::from_utf8(save_bytes(&rich)).unwrap(),
            "{\"ctrl\": \"a\\u0001b\\\"c\\\\d\\ne\\ud83d\\ude00f\", \"hasInstructions\": true, \"nested\": {\"a\": null, \"z\": [1, 2, {\"k\": \"v\"}]}, \"operationId\": \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\", \"sitrepSource\": null, \"title\": \"caf\\u00e9 \\u2713\"}"
        );
        assert_eq!(
            request_digest(&rich),
            "899a1d99ecf5f84e637b6e6c6b97dbbdbee630e3485a3b24dd6813a475cf682a"
        );
        assert_eq!(
            String::from_utf8(revision_bytes(&rich)).unwrap(),
            "{\"ctrl\":\"a\\u0001b\\\"c\\\\d\\ne\u{1F600}f\",\"hasInstructions\":true,\"nested\":{\"a\":null,\"z\":[1,2,{\"k\":\"v\"}]},\"operationId\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\",\"sitrepSource\":null,\"title\":\"café ✓\"}"
        );
        assert_eq!(
            revision_digest(&rich),
            "ad590ed2001d2d797218a684dea9777055639c62252b1d0d570f92f83c692705"
        );
        let simple = json!({"b": 1, "a": "x", "y": true, "z": Value::Null});
        assert_eq!(
            request_digest(&simple),
            "c0061d336fe99a8bc12ae3156a6dd6143c7c60836880082733cd076af8763f4e"
        );
        assert_eq!(
            revision_digest(&simple),
            "59c63441b101708086ab6d26ccab4691b098c593793b26cda8226babd301f2ee"
        );
        let escapes = json!({"emoji": "\u{1F600}", "quote": "he said \"hi\"", "back": "a\\b", "nl": "l1\nl2\r\nl3\rl4"});
        assert_eq!(
            request_digest(&escapes),
            "f7743150cfa895fb3ddd4649f37ccb65d3a04997d28943d7599b4f421f86fd53"
        );
        assert_eq!(
            revision_digest(&escapes),
            "9e3313028e4af017b1643dc2d576cefc261106a2c6878f97976e5798d1824b41"
        );
    }

    #[test]
    fn admission_rules_match_the_deployed_refusals() {
        assert!(valid_base_ref("HEAD"));
        assert!(valid_base_ref("main~2"));
        assert!(!valid_base_ref(""));
        assert!(!valid_base_ref("-HEAD"));
        assert!(!valid_base_ref(&"a".repeat(201)));
        assert!(isolated_launch_allowed("codex", None, None));
        assert!(!isolated_launch_allowed("terminal", None, None));
        assert!(!isolated_launch_allowed(
            "codex",
            Some(&json!("conv")),
            None
        ));
        assert!(!isolated_launch_allowed(
            "codex",
            None,
            Some(&json!("agent"))
        ));
    }

    #[test]
    fn github_and_remote_normalization_matches_electron_port() {
        assert_eq!(
            github_repository("https://github.com/mlg151/AgentC2.git/"),
            Some("mlg151/AgentC2".to_string())
        );
        assert_eq!(
            github_repository("git@github.com:mlg151/AgentC2.git"),
            Some("mlg151/AgentC2".to_string())
        );
        assert_eq!(
            github_repository("ssh://git@github.com/mlg151/AgentC2/"),
            Some("mlg151/AgentC2".to_string())
        );
        assert_eq!(
            github_repository("https://github.com/mlg151/AgentC2/extra"),
            None
        );
        assert_eq!(
            github_repository("https://gitlab.com/mlg151/AgentC2.git"),
            None
        );

        assert_eq!(
            assert_matching_remotes(
                "https://github.com/MLG151/AgentC2.git",
                "git@github.com:mlg151/agentc2/"
            ),
            Ok(Some("MLG151/AgentC2".to_string()))
        );
        assert_eq!(
            assert_matching_remotes("https://example.com/repo/", "https://example.com/repo"),
            Ok(None)
        );
        assert!(
            assert_matching_remotes(
                "https://github.com/mlg151/AgentC2.git",
                "https://github.com/mlg151/Other.git"
            )
            .is_err()
        );
        assert!(assert_matching_remotes("", "https://github.com/mlg151/AgentC2.git").is_err());
    }
}

fn valid_github_segment(segment: &str) -> bool {
    !segment.is_empty()
        && segment
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

/// Normalize a GitHub remote URL (https, git@, or ssh://) into `owner/repo`.
pub fn github_repository(url: &str) -> Option<String> {
    let mut value = url.trim().trim_end_matches('/');
    if let Some(stripped) = value.strip_suffix(".git") {
        value = stripped;
    }
    let rest = value
        .strip_prefix("https://github.com/")
        .or_else(|| value.strip_prefix("git@github.com:"))
        .or_else(|| value.strip_prefix("ssh://git@github.com/"))?;
    let (owner, repo) = rest.split_once('/')?;
    if repo.contains('/') || !valid_github_segment(owner) || !valid_github_segment(repo) {
        return None;
    }
    Some(rest.to_string())
}

/// Normalize a fetch or push remote URL into a comparable repository identity.
pub fn repository_identity(url: &str) -> Option<(&'static str, String)> {
    if let Some(repo) = github_repository(url) {
        return Some(("github", repo.to_ascii_lowercase()));
    }
    let value = url.trim();
    if value.is_empty() {
        return None;
    }
    let trimmed = value.trim_end_matches('/');
    let normalized = if trimmed.is_empty() { value } else { trimmed };
    Some(("other", normalized.to_string()))
}

/// Ensure fetch and push origin URLs identify the same repository.
pub fn assert_matching_remotes(fetch: &str, push: &str) -> Result<Option<String>, String> {
    let fetch_key = repository_identity(fetch);
    let push_key = repository_identity(push);
    if fetch_key.is_none() || fetch_key != push_key {
        return Err("Fetch and push origins must identify the same repository".into());
    }
    Ok(github_repository(fetch))
}
