use std::collections::HashSet;
#[cfg(unix)]
use std::fs::{File, OpenOptions};
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const PROJECT_GUIDANCE: &[&str] = &["AGENTS.md", "CLAUDE.md"];
pub const PROJECT_MCP: &[&str] = &[
    ".mcp.json",
    ".agents/mcp_config.json",
    "opencode.json",
    ".codex/config.toml",
];
pub const PROJECT_SKILL_ROOTS: &[&str] = &[
    ".agents/skills",
    ".claude/skills",
    ".codex/skills",
    ".opencode/skills",
    "skills",
];
pub const PROJECT_MAX_BYTES: usize = 1_000_000;
pub const REDACTED_VALUE: &str = "[REDACTED]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectFileKind {
    Guidance,
    Mcp,
    Skill,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInspectRequest {
    pub host_id: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSaveRequest {
    pub host_id: String,
    pub project: String,
    pub path: String,
    pub content: String,
    pub revision: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectFileEntry {
    pub path: String,
    pub kind: ProjectFileKind,
    pub exists: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default)]
    pub redacted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectInspectResult {
    pub host_id: String,
    pub project: String,
    pub files: Vec<ProjectFileEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSaveResult {
    pub host_id: String,
    pub project: String,
    pub path: String,
    pub revision: String,
}

pub fn validate_project_dir(project: &str) -> Result<(), String> {
    if !project.starts_with('/')
        || project.len() > 4096
        || project.contains('\0')
        || project.contains('\\')
    {
        return Err("Invalid project directory".to_string());
    }
    for part in project[1..].split('/') {
        if part.is_empty() || part == "." || part == ".." {
            return Err("Invalid project directory".to_string());
        }
    }
    Ok(())
}

pub fn validate_project_file(path: &str) -> Result<ProjectFileKind, String> {
    if path.is_empty()
        || path.len() > 512
        || path.starts_with('/')
        || path.contains('\0')
        || path.contains('\\')
    {
        return Err("Unsupported project file".to_string());
    }
    let parts: Vec<&str> = path.split('/').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || *p == "." || *p == "..")
    {
        return Err("Project path traversal is not allowed".to_string());
    }
    if PROJECT_GUIDANCE.contains(&path) {
        return Ok(ProjectFileKind::Guidance);
    }
    if PROJECT_MCP.contains(&path) {
        return Ok(ProjectFileKind::Mcp);
    }
    if parts.len() >= 3 && parts[parts.len() - 1] == "SKILL.md" {
        let root = parts[..parts.len() - 2].join("/");
        let skill_name = parts[parts.len() - 2];
        let skill_re = Regex::new(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,79}$").unwrap();
        if PROJECT_SKILL_ROOTS.contains(&root.as_str()) && skill_re.is_match(skill_name) {
            return Ok(ProjectFileKind::Skill);
        }
    }
    Err("Unsupported project file".to_string())
}

pub fn validate_save_content(content: &str, revision: &str) -> Result<(), String> {
    if content.contains('\0') || content.len() > PROJECT_MAX_BYTES {
        return Err("Invalid project file save".to_string());
    }
    if revision.len() != 64
        || !revision
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("Invalid project file save".to_string());
    }
    Ok(())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn is_sensitive_key(key: &str) -> bool {
    let re = Regex::new(
        r"(?i)token|secret|password|api[_-]?key|authorization|credential|private[_-]?key|access[_-]?key",
    )
    .unwrap();
    re.is_match(key)
}

fn is_safe_reference(value: &str) -> bool {
    let re =
        Regex::new(r"^(?:\$\{[A-Za-z_][A-Za-z0-9_]*\}|\{env:[A-Za-z_][A-Za-z0-9_]*\})$").unwrap();
    re.is_match(value.trim())
}

/// Rejects duplicate keys at any nesting depth and rejects non-finite numbers
/// (NaN, Infinity, -Infinity via serde_json).
pub fn validate_json_strict(input: &str) -> Result<Value, String> {
    reject_duplicate_json_keys(input)?;
    serde_json::from_str::<Value>(input).map_err(|e| format!("Invalid JSON: {e}"))
}

fn reject_duplicate_json_keys(input: &str) -> Result<(), String> {
    let bytes = input.as_bytes();
    let mut i = 0;

    fn skip_ws(b: &[u8], i: &mut usize) {
        while *i < b.len() && b[*i].is_ascii_whitespace() {
            *i += 1;
        }
    }

    fn parse_json_string(b: &[u8], i: &mut usize) -> Result<String, String> {
        if *i >= b.len() || b[*i] != b'"' {
            return Err("Expected JSON string".to_string());
        }
        *i += 1;
        let start = *i;
        let mut has_escape = false;
        while *i < b.len() {
            match b[*i] {
                b'\\' => {
                    has_escape = true;
                    *i += 2;
                }
                b'"' => {
                    let raw = &b[start..*i];
                    *i += 1;
                    if !has_escape {
                        return std::str::from_utf8(raw)
                            .map(|s| s.to_string())
                            .map_err(|_| "Invalid UTF-8 in JSON string".to_string());
                    }
                    let quoted = format!(
                        "\"{}\"",
                        std::str::from_utf8(raw).map_err(|_| "Invalid UTF-8")?
                    );
                    return serde_json::from_str::<String>(&quoted)
                        .map_err(|e| format!("Invalid JSON string escape: {e}"));
                }
                _ => *i += 1,
            }
        }
        Err("Unterminated JSON string".to_string())
    }

    fn check_value(b: &[u8], i: &mut usize) -> Result<(), String> {
        skip_ws(b, i);
        if *i >= b.len() {
            return Err("Unexpected end of JSON".to_string());
        }
        match b[*i] {
            b'{' => {
                *i += 1;
                let mut seen = HashSet::new();
                skip_ws(b, i);
                if *i < b.len() && b[*i] == b'}' {
                    *i += 1;
                    return Ok(());
                }
                loop {
                    skip_ws(b, i);
                    let key = parse_json_string(b, i)?;
                    if !seen.insert(key.clone()) {
                        return Err(format!("Duplicate JSON key: {key}"));
                    }
                    skip_ws(b, i);
                    if *i >= b.len() || b[*i] != b':' {
                        return Err("Expected ':' in JSON object".to_string());
                    }
                    *i += 1;
                    check_value(b, i)?;
                    skip_ws(b, i);
                    if *i >= b.len() {
                        return Err("Unterminated JSON object".to_string());
                    }
                    if b[*i] == b',' {
                        *i += 1;
                    } else if b[*i] == b'}' {
                        *i += 1;
                        return Ok(());
                    } else {
                        return Err("Expected ',' or '}' in JSON object".to_string());
                    }
                }
            }
            b'[' => {
                *i += 1;
                skip_ws(b, i);
                if *i < b.len() && b[*i] == b']' {
                    *i += 1;
                    return Ok(());
                }
                loop {
                    check_value(b, i)?;
                    skip_ws(b, i);
                    if *i >= b.len() {
                        return Err("Unterminated JSON array".to_string());
                    }
                    if b[*i] == b',' {
                        *i += 1;
                    } else if b[*i] == b']' {
                        *i += 1;
                        return Ok(());
                    } else {
                        return Err("Expected ',' or ']' in JSON array".to_string());
                    }
                }
            }
            b'"' => {
                let _ = parse_json_string(b, i)?;
                Ok(())
            }
            _ => {
                while *i < b.len()
                    && !matches!(b[*i], b',' | b'}' | b']' | b' ' | b'\t' | b'\r' | b'\n')
                {
                    *i += 1;
                }
                Ok(())
            }
        }
    }

    check_value(bytes, &mut i)
}

pub fn redact_json_value(value: &mut Value) -> bool {
    let mut redacted = false;
    match value {
        Value::Object(map) => {
            for (k, v) in map.iter_mut() {
                if is_sensitive_key(k) {
                    if let Value::String(s) = v
                        && !is_safe_reference(s)
                    {
                        *v = Value::String(REDACTED_VALUE.to_string());
                        redacted = true;
                    }
                } else if redact_json_value(v) {
                    redacted = true;
                }
            }
        }
        Value::Array(arr) => {
            for item in arr.iter_mut() {
                if redact_json_value(item) {
                    redacted = true;
                }
            }
        }
        _ => {}
    }
    redacted
}

fn unescape_toml_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.starts_with('\'') && trimmed.ends_with('\'') && trimmed.len() >= 2 {
        return trimmed[1..trimmed.len() - 1].to_string();
    }
    if trimmed.starts_with('"') && trimmed.ends_with('"') && trimmed.len() >= 2 {
        let inner = &trimmed[1..trimmed.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('u') => {
                        let hex: String = chars.by_ref().take(4).collect();
                        if let Ok(code) = u32::from_str_radix(&hex, 16)
                            && let Some(ch) = char::from_u32(code)
                        {
                            out.push(ch);
                            continue;
                        }
                        out.push_str("\\u");
                        out.push_str(&hex);
                    }
                    Some('U') => {
                        let hex: String = chars.by_ref().take(8).collect();
                        if let Ok(code) = u32::from_str_radix(&hex, 16)
                            && let Some(ch) = char::from_u32(code)
                        {
                            out.push(ch);
                            continue;
                        }
                        out.push_str("\\U");
                        out.push_str(&hex);
                    }
                    Some('x') => {
                        let hex: String = chars.by_ref().take(2).collect();
                        if let Ok(code) = u8::from_str_radix(&hex, 16) {
                            out.push(code as char);
                            continue;
                        }
                        out.push_str("\\x");
                        out.push_str(&hex);
                    }
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some('\\') => out.push('\\'),
                    Some('"') => out.push('"'),
                    Some(other) => out.push(other),
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        return out;
    }
    trimmed.to_string()
}

fn split_toml_comment(line: &str) -> (&str, &str) {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_double {
            if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return (&line[..idx], &line[idx..]),
                _ => {}
            }
        }
    }
    (line, "")
}

/// Redacts sensitive TOML assignments (leaf keys, dotted keys, escaped keys)
/// while preserving comments and safe `${VAR}` / `{env:VAR}` references.
pub fn redact_toml_text(input: &str) -> (String, bool) {
    let mut redacted = false;
    let mut out_lines = Vec::new();
    for line in input.lines() {
        let (code, comment) = split_toml_comment(line);
        if let Some(eq_idx) = code.find('=') {
            let lhs = &code[..eq_idx];
            let rhs = &code[eq_idx + 1..];
            let key_parts: Vec<String> = lhs.split('.').map(unescape_toml_key).collect();
            let sensitive = key_parts.iter().any(|part| is_sensitive_key(part));
            let rhs_trimmed = rhs.trim();
            let unquoted = if (rhs_trimmed.starts_with('"')
                && rhs_trimmed.ends_with('"')
                && rhs_trimmed.len() >= 2)
                || (rhs_trimmed.starts_with('\'')
                    && rhs_trimmed.ends_with('\'')
                    && rhs_trimmed.len() >= 2)
            {
                &rhs_trimmed[1..rhs_trimmed.len() - 1]
            } else {
                rhs_trimmed
            };
            if sensitive && !rhs_trimmed.is_empty() && !is_safe_reference(unquoted) {
                redacted = true;
                let ws_suffix = if comment.is_empty() { "" } else { " " };
                out_lines.push(format!(
                    "{}= \"{}\"{}{}",
                    lhs, REDACTED_VALUE, ws_suffix, comment
                ));
                continue;
            }
        }
        out_lines.push(line.to_string());
    }
    let mut result = out_lines.join("\n");
    if input.ends_with('\n') {
        result.push('\n');
    }
    (result, redacted)
}

#[cfg(unix)]
fn flock_exclusive(file: &File) -> Result<(), String> {
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(format!(
            "Failed to acquire cooperative flock: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn check_identity(path: &Path, expected_dev: u64, expected_ino: u64) -> Result<(), String> {
    let meta =
        std::fs::symlink_metadata(path).map_err(|e| format!("Identity check failed: {e}"))?;
    if meta.dev() != expected_dev || meta.ino() != expected_ino {
        return Err("Project file changed remotely; reload before saving".to_string());
    }
    Ok(())
}

#[cfg(unix)]
fn real_parents(root: &Path, child: &str) -> Result<(), String> {
    let mut directory = root.to_owned();
    for segment in child.split('/').take(child.matches('/').count()) {
        directory.push(segment);
        match std::fs::symlink_metadata(&directory) {
            Ok(meta) if meta.is_dir() => (),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
            _ => return Err("Unsafe project file parent".into()),
        }
    }
    Ok(())
}

#[cfg(unix)]
pub fn inspect_local_project(req: &ProjectInspectRequest) -> Result<ProjectInspectResult, String> {
    validate_project_dir(&req.project)?;
    let root = Path::new(&req.project);
    if !root.is_dir() {
        return Err("Project must be a real absolute directory".to_string());
    }

    let mut targets: Vec<String> = if let Some(ref p) = req.path {
        validate_project_file(p)?;
        vec![p.clone()]
    } else {
        PROJECT_GUIDANCE
            .iter()
            .chain(PROJECT_MCP.iter())
            .map(|s| (*s).to_string())
            .collect()
    };

    if req.path.is_none() {
        for base in PROJECT_SKILL_ROOTS {
            real_parents(root, &format!("{base}/SKILL.md"))?;
            if let Ok(entries) = std::fs::read_dir(root.join(base)) {
                for entry in entries.take(100).flatten() {
                    let path = format!("{base}/{}/SKILL.md", entry.file_name().to_string_lossy());
                    if entry.file_type().is_ok_and(|ty| ty.is_dir())
                        && validate_project_file(&path).is_ok()
                        && root.join(&path).is_file()
                    {
                        targets.push(path);
                    }
                }
            }
        }
        targets.sort();
    }
    let mut bytes_read = 0;
    let mut files = Vec::with_capacity(targets.len());
    for rel in targets {
        let kind = validate_project_file(&rel)?;
        real_parents(root, &rel)?;
        let full = root.join(&rel);
        let missing = match std::fs::symlink_metadata(&full) {
            Ok(_) => false,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => return Err(format!("Failed to stat {rel}: {error}")),
        };
        if missing {
            files.push(ProjectFileEntry {
                path: rel,
                kind,
                exists: false,
                revision: Some(sha256_hex(b"missing")),
                content: Some(String::new()),
                redacted: false,
            });
            continue;
        }
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&full)
            .map_err(|e| format!("Failed to open {rel}: {e}"))?;
        let meta = f
            .metadata()
            .map_err(|e| format!("Stat failed for {rel}: {e}"))?;
        if !meta.is_file() || meta.nlink() != 1 || meta.len() > PROJECT_MAX_BYTES as u64 {
            return Err(format!("Project file {rel} exceeds maximum size"));
        }
        let mut buf = Vec::new();
        f.take(PROJECT_MAX_BYTES as u64 + 1)
            .read_to_end(&mut buf)
            .map_err(|e| format!("Read failed for {rel}: {e}"))?;
        bytes_read += buf.len();
        if buf.len() > PROJECT_MAX_BYTES || bytes_read > 3_000_000 {
            return Err("Inspector read limit exceeded".into());
        }
        let revision = sha256_hex(&buf);
        let raw_text =
            String::from_utf8(buf).map_err(|_| format!("Project file {rel} is not valid UTF-8"))?;

        let (content, redacted) = if rel.ends_with(".json") {
            let mut val = validate_json_strict(&raw_text)?;
            let r = redact_json_value(&mut val);
            let out = if r {
                serde_json::to_string_pretty(&val).unwrap_or(raw_text)
            } else {
                raw_text
            };
            (out, r)
        } else if rel.ends_with(".toml") {
            redact_toml_text(&raw_text)
        } else {
            (raw_text, false)
        };

        files.push(ProjectFileEntry {
            path: rel,
            kind,
            exists: true,
            revision: Some(revision),
            content: Some(content),
            redacted,
        });
    }

    Ok(ProjectInspectResult {
        host_id: req.host_id.clone(),
        project: req.project.clone(),
        files,
    })
}

#[cfg(unix)]
pub fn save_local_project_file(req: &ProjectSaveRequest) -> Result<ProjectSaveResult, String> {
    validate_project_dir(&req.project)?;
    validate_project_file(&req.path)?;
    validate_save_content(&req.content, &req.revision)?;

    if req.path.ends_with(".json") {
        validate_json_strict(&req.content)?;
    }

    let root = Path::new(&req.project);
    if !root.is_dir() {
        return Err("Project directory is unavailable".into());
    }
    real_parents(root, &req.path)?;
    let current = inspect_local_project(&ProjectInspectRequest {
        host_id: req.host_id.clone(),
        project: req.project.clone(),
        path: Some(req.path.clone()),
    })?;
    if current.files[0].redacted {
        return Err("Files containing credentials are read-only".into());
    }
    if current.files[0].revision.as_deref() != Some(req.revision.as_str()) {
        return Err("Project file changed remotely; reload before saving".into());
    }
    let target = root.join(&req.path);
    let parent = target
        .parent()
        .ok_or_else(|| "Invalid project file parent".to_string())?;
    std::fs::create_dir_all(parent)
        .map_err(|e| format!("Failed to create parent directory: {e}"))?;

    let target_exists = match std::fs::symlink_metadata(&target) {
        Ok(_) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(format!("Failed to stat target: {error}")),
    };
    if target_exists {
        let existing = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&target)
            .map_err(|e| format!("Failed to open target for locking: {e}"))?;
        flock_exclusive(&existing)?;
        let meta = existing
            .metadata()
            .map_err(|e| format!("Failed to stat target: {e}"))?;
        let mut current_bytes = Vec::new();
        (&existing)
            .take(PROJECT_MAX_BYTES as u64 + 1)
            .read_to_end(&mut current_bytes)
            .map_err(|e| format!("Failed to read target: {e}"))?;
        if sha256_hex(&current_bytes) != req.revision {
            return Err("Project file changed remotely; reload before saving".to_string());
        }
        check_identity(&target, meta.dev(), meta.ino())?;
    } else if req.revision != sha256_hex(b"missing") {
        return Err("Project file changed remotely; reload before saving".to_string());
    }

    let tmp_name = format!(".agentc2-inspector-{}.tmp", uuid::Uuid::new_v4());
    let tmp_path: PathBuf = parent.join(tmp_name);
    {
        let mut tmp_file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp_path)
            .map_err(|e| format!("Failed to create 0600 temp file: {e}"))?;
        let tmp_meta = tmp_file
            .metadata()
            .map_err(|e| format!("Failed to stat temp file: {e}"))?;
        if tmp_meta.permissions().mode() & 0o777 != 0o600 {
            let _ = std::fs::remove_file(&tmp_path);
            return Err("Temp file permissions are not 0600".to_string());
        }
        tmp_file
            .write_all(req.content.as_bytes())
            .map_err(|e| format!("Failed to write temp file: {e}"))?;
        tmp_file
            .sync_all()
            .map_err(|e| format!("Failed to sync temp file: {e}"))?;
    }

    std::fs::rename(&tmp_path, &target)
        .map_err(|e| format!("Failed to replace project file: {e}"))?;

    // Post-replace readback verification
    let mut verify_file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&target)
        .map_err(|e| format!("Post-replace readback failed: {e}"))?;
    let mut verify_bytes = Vec::new();
    verify_file
        .read_to_end(&mut verify_bytes)
        .map_err(|e| format!("Post-replace readback read failed: {e}"))?;
    let new_revision = sha256_hex(&verify_bytes);
    if new_revision != sha256_hex(req.content.as_bytes()) {
        return Err("Post-replace readback verification mismatch".to_string());
    }

    Ok(ProjectSaveResult {
        host_id: req.host_id.clone(),
        project: req.project.clone(),
        path: req.path.clone(),
        revision: new_revision,
    })
}

#[cfg(not(unix))]
pub fn inspect_local_project(_req: &ProjectInspectRequest) -> Result<ProjectInspectResult, String> {
    Err("Project inspection is unsupported on this platform: Unix no-follow opens and file modes are required".to_string())
}

#[cfg(not(unix))]
pub fn save_local_project_file(_req: &ProjectSaveRequest) -> Result<ProjectSaveResult, String> {
    Err("Project saving is unsupported on this platform: Unix no-follow opens and file modes are required".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use tempfile::TempDir;

    #[test]
    fn rejects_duplicate_json_keys_and_non_finite() {
        assert!(validate_json_strict(r#"{"a": 1, "a": 2}"#).is_err());
        assert!(validate_json_strict(r#"{"nested": {"\u0061": 1, "a": 2}}"#).is_err());
        assert!(validate_json_strict(r#"{"x": NaN}"#).is_err());
        assert!(validate_json_strict(r#"{"x": Infinity}"#).is_err());
        assert!(validate_json_strict(r#"{"a": 1, "b": {"c": 2}}"#).is_ok());
    }

    #[test]
    fn redacts_toml_leaf_dotted_escaped_and_comments() {
        let input = "\
model = \"gpt-5\"\n\
api_key = \"sk-secret-123\" # inline comment\n\
mcp.github.token = \"ghp_secret\"\n\
\"\\u0074oken\" = \"escaped-secret\"\n\
safe_token = \"${GITHUB_TOKEN}\"\n";
        let (out, redacted) = redact_toml_text(input);
        assert!(redacted);
        assert!(out.contains("model = \"gpt-5\""));
        assert!(out.contains("api_key = \"[REDACTED]\" # inline comment"));
        assert!(out.contains("mcp.github.token = \"[REDACTED]\""));
        assert!(out.contains("\"\\u0074oken\" = \"[REDACTED]\""));
        assert!(out.contains("safe_token = \"${GITHUB_TOKEN}\""));
    }

    #[cfg(unix)]
    #[test]
    fn inspect_and_save_local_project_with_readback_verification() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().to_str().unwrap().to_string();
        std::fs::write(dir.path().join("AGENTS.md"), "# Initial\n").unwrap();

        let inspected = inspect_local_project(&ProjectInspectRequest {
            host_id: "local".to_string(),
            project: project.clone(),
            path: Some("AGENTS.md".to_string()),
        })
        .unwrap();
        assert_eq!(inspected.files.len(), 1);
        let rev = inspected.files[0].revision.clone().unwrap();

        let saved = save_local_project_file(&ProjectSaveRequest {
            host_id: "local".to_string(),
            project: project.clone(),
            path: "AGENTS.md".to_string(),
            content: "# Updated\n".to_string(),
            revision: rev,
        })
        .unwrap();
        assert_ne!(saved.revision, "");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("AGENTS.md")).unwrap(),
            "# Updated\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn creates_missing_file_with_revision_and_rejects_stale_save() {
        let dir = TempDir::new().unwrap();
        let project = dir.path().to_str().unwrap().to_string();
        let inspected = inspect_local_project(&ProjectInspectRequest {
            host_id: "local".to_string(),
            project: project.clone(),
            path: Some("CLAUDE.md".to_string()),
        })
        .unwrap();
        let missing = &inspected.files[0];
        assert!(!missing.exists);
        let revision = missing.revision.clone().unwrap();
        assert_eq!(missing.content.as_deref(), Some(""));
        save_local_project_file(&ProjectSaveRequest {
            host_id: "local".to_string(),
            project: project.clone(),
            path: "CLAUDE.md".to_string(),
            content: "# Created\n".to_string(),
            revision: revision.clone(),
        })
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("CLAUDE.md")).unwrap(),
            "# Created\n"
        );
        assert!(
            save_local_project_file(&ProjectSaveRequest {
                host_id: "local".to_string(),
                project,
                path: "CLAUDE.md".to_string(),
                content: "stale".to_string(),
                revision,
            })
            .is_err()
        );
    }

    #[test]
    fn rejects_path_traversal() {
        assert!(validate_project_dir("relative/path").is_err());
        assert!(validate_project_dir("/tmp/../etc").is_err());
        assert!(validate_project_file("../secret").is_err());
        assert!(validate_project_file(".codex/config.toml").is_ok());
        assert!(validate_project_file(".claude/skills/my-skill/SKILL.md").is_ok());
    }
}
