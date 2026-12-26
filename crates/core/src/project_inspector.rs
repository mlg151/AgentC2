use std::collections::HashSet;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use toml_edit::{
    Formatted, Item, KeyMut, Value as TomlValue,
    visit_mut::{self, VisitMut},
};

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
    static SENSITIVE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)token|secret|password|api[._-]?key|authorization|credential|private[._-]?key|access[._-]?key").unwrap()
    });
    SENSITIVE.is_match(key)
}

fn is_safe_reference(value: &str) -> bool {
    static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:\$\{[A-Za-z_][A-Za-z0-9_]*\}|\{env:[A-Za-z_][A-Za-z0-9_]*\})$").unwrap()
    });
    REFERENCE.is_match(value.trim())
}

/// Rejects duplicate keys at any nesting depth and rejects non-finite numbers
/// (NaN, Infinity, -Infinity via serde_json).
pub fn validate_json_strict(input: &str) -> Result<Value, String> {
    let value = serde_json::from_str::<Value>(input).map_err(|_| "Invalid project JSON")?;
    reject_duplicate_json_keys(input)?;
    Ok(value)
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
                        return Err("Duplicate project JSON key".into());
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
    redact_json_node(value, false)
}

fn redact_json_node(value: &mut Value, sensitive: bool) -> bool {
    let mut redacted = false;
    match value {
        Value::Object(map) => {
            for (key, child) in map {
                redacted |= redact_json_node(child, sensitive || is_sensitive_key(key));
            }
        }
        Value::Array(items) => {
            for child in items {
                redacted |= redact_json_node(child, sensitive);
            }
        }
        Value::Null => (),
        Value::String(text) if is_safe_reference(text) => (),
        _ if sensitive => {
            *value = Value::String(REDACTED_VALUE.into());
            redacted = true;
        }
        _ => (),
    }
    redacted
}

#[derive(Default)]
struct TomlRedactor {
    sensitive: bool,
    redacted: bool,
}

impl VisitMut for TomlRedactor {
    fn visit_table_like_kv_mut(&mut self, key: KeyMut<'_>, item: &mut Item) {
        let parent_sensitive = self.sensitive;
        self.sensitive |= is_sensitive_key(key.get());
        self.visit_item_mut(item);
        self.sensitive = parent_sensitive;
    }

    fn visit_value_mut(&mut self, value: &mut TomlValue) {
        match value {
            TomlValue::Array(_) | TomlValue::InlineTable(_) => {
                visit_mut::visit_value_mut(self, value)
            }
            TomlValue::String(text) if is_safe_reference(text.value()) => (),
            _ if self.sensitive => {
                let mut replacement = Formatted::new(REDACTED_VALUE.to_owned());
                *replacement.decor_mut() = value.decor().clone();
                *value = TomlValue::String(replacement);
                self.redacted = true;
            }
            _ => (),
        }
    }
}

fn redact_toml_document(input: &str) -> Result<Option<String>, String> {
    let mut document: toml_edit::Document = input.parse().map_err(|_| "Invalid project TOML")?;
    let mut redactor = TomlRedactor::default();
    redactor.visit_document_mut(&mut document);
    Ok(redactor.redacted.then(|| document.to_string()))
}

/// Preserve comments and exact source when no credential is present. Invalid
/// TOML has no trustworthy value boundaries, so expose no part of its source.
pub fn redact_toml_text(input: &str) -> (String, bool) {
    match redact_toml_document(input) {
        Ok(Some(redacted)) => (redacted, true),
        Ok(None) => (input.to_owned(), false),
        Err(_) => (
            "# Invalid TOML. File contents are hidden.\n".to_owned(),
            true,
        ),
    }
}

pub fn redact_project_content(path: &str, content: &str) -> Result<(String, bool), String> {
    if path.ends_with(".json") {
        let mut config = validate_json_strict(content)?;
        if redact_json_value(&mut config) {
            return serde_json::to_string_pretty(&config)
                .map(|content| (content, true))
                .map_err(|_| "Could not display redacted JSON".to_owned());
        }
    } else if path.ends_with(".toml") {
        return Ok(redact_toml_text(content));
    }
    Ok((content.to_owned(), false))
}

pub fn validate_project_edit(req: &ProjectSaveRequest) -> Result<(), String> {
    validate_project_dir(&req.project)?;
    validate_project_file(&req.path)?;
    validate_save_content(&req.content, &req.revision)?;
    let contains_credentials = if req.path.ends_with(".json") {
        redact_json_value(&mut validate_json_strict(&req.content)?)
    } else if req.path.ends_with(".toml") {
        redact_toml_document(&req.content)?.is_some()
    } else {
        false
    };
    if contains_credentials {
        return Err("Use environment references in project inspector edits".into());
    }
    Ok(())
}

#[cfg(unix)]
mod filesystem;
#[cfg(unix)]
pub use filesystem::{inspect_local_project, save_local_project_file_guarded};

pub fn save_local_project_file(req: &ProjectSaveRequest) -> Result<ProjectSaveResult, String> {
    save_local_project_file_guarded(req, || Ok(()))
}

#[cfg(not(unix))]
pub fn inspect_local_project(_req: &ProjectInspectRequest) -> Result<ProjectInspectResult, String> {
    Err("Project inspection is unsupported on this platform: Unix no-follow opens and file modes are required".to_string())
}

#[cfg(not(unix))]
pub fn save_local_project_file_guarded(
    _req: &ProjectSaveRequest,
    _authorize: impl Fn() -> Result<(), String>,
) -> Result<ProjectSaveResult, String> {
    Err("Project saving is unsupported on this platform: Unix no-follow opens and file modes are required".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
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

    #[test]
    fn redacts_structured_toml_values_and_preserves_reference_only_files() {
        let input = r#"
model = "fixture-model"
token = """fixture-token-first
fixture-token-second"""
mcp = { env = { "api.key" = "fixture-inline", API_KEY = "fixture-key", OPT = "keep-option" } }
[[accounts.credentials]]
value = '''fixture-literal-first
fixture-literal-second'''
recovery = ["fixture-array", "{env:RECOVERY_CODE}"]
[auth.token]
value = "fixture-table"
"#;
        let (display, redacted) = redact_toml_text(input);
        assert!(redacted);
        for private in [
            "fixture-token-first",
            "fixture-token-second",
            "fixture-inline",
            "fixture-key",
            "fixture-literal-first",
            "fixture-literal-second",
            "fixture-array",
            "fixture-table",
        ] {
            assert!(
                !display.contains(private),
                "a credential value was retained"
            );
        }
        for visible in ["fixture-model", "keep-option", "{env:RECOVERY_CODE}"] {
            assert!(display.contains(visible));
        }
        let references = "# keep formatting\r\n[auth.credentials]\r\nitems = [\"${TOKEN}\", \"{env:SECOND}\"]\r\n";
        assert_eq!(redact_toml_text(references), (references.into(), false));
    }

    #[test]
    fn malformed_toml_never_exposes_the_unparsed_input() {
        let input = "token = \"\"\"fixture-unfinished\nfixture-private-tail";
        let (display, redacted) = redact_toml_text(input);
        assert!(redacted);
        assert!(!display.contains("fixture-private-tail"));
    }

    #[test]
    fn json_redaction_inherits_credential_scope_through_arrays_and_objects() {
        let mut config = serde_json::json!({
            "credential": {"nested": [{"value": "fixture-secret", "reference": "${TOKEN}"}], "pin": 1234},
            "tokens": ["fixture-array", "{env:SECOND}"],
            "visible": {"value": "fixture-public"},
        });
        assert!(redact_json_value(&mut config));
        assert_eq!(
            config,
            serde_json::json!({
                "credential": {"nested": [{"value": REDACTED_VALUE, "reference": "${TOKEN}"}], "pin": REDACTED_VALUE},
                "tokens": [REDACTED_VALUE, "{env:SECOND}"],
                "visible": {"value": "fixture-public"},
            })
        );
    }

    #[cfg(unix)]
    #[test]
    fn inspector_refuses_new_literal_credentials_and_invalid_mcp_configuration() {
        let dir = TempDir::new().unwrap();
        std::fs::create_dir(dir.path().join(".codex")).unwrap();
        for (path, content) in [
            (
                ".mcp.json",
                r#"{"authorization":{"value":"fixture-private"}}"#,
            ),
            (
                ".codex/config.toml",
                "[auth.token]\nvalue = \"fixture-private\"\n",
            ),
            (".codex/config.toml", "token = \"\"\"fixture-unfinished"),
        ] {
            let req = ProjectSaveRequest {
                host_id: "local".into(),
                project: dir.path().canonicalize().unwrap().to_str().unwrap().into(),
                path: path.into(),
                content: content.into(),
                revision: sha256_hex(b"missing"),
            };
            assert!(save_local_project_file(&req).is_err());
            assert!(!dir.path().join(path).exists());
        }
    }

    #[cfg(unix)]
    #[test]
    fn inspect_and_save_local_project_with_readback_verification() {
        let dir = TempDir::new().unwrap();
        let project = dir
            .path()
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        std::fs::write(dir.path().join("AGENTS.md"), "# Initial\n").unwrap();
        std::fs::set_permissions(
            dir.path().join("AGENTS.md"),
            std::fs::Permissions::from_mode(0o640),
        )
        .unwrap();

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
        assert_eq!(
            std::fs::metadata(dir.path().join("AGENTS.md"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
    }

    #[cfg(unix)]
    #[test]
    fn creates_missing_file_with_revision_and_rejects_stale_save() {
        let dir = TempDir::new().unwrap();
        let project = dir
            .path()
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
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

    #[cfg(unix)]
    #[test]
    fn withdrawn_access_leaves_no_staged_file_or_replacement() {
        use std::cell::Cell;

        let fixture = TempDir::new().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let file = root.join("AGENTS.md");
        std::fs::write(&file, "original").unwrap();
        let request = ProjectSaveRequest {
            host_id: "local".into(),
            project: root.to_str().unwrap().into(),
            path: "AGENTS.md".into(),
            content: "replacement".into(),
            revision: sha256_hex(b"original"),
        };
        let checked = Cell::new(false);
        let result = save_local_project_file_guarded(&request, || {
            if checked.replace(true) {
                assert_eq!(std::fs::read_dir(&root).unwrap().count(), 2);
                return Err("Project access changed".into());
            }
            Ok(())
        });
        assert_eq!(result.unwrap_err(), "Project access changed");
        assert_eq!(std::fs::read_to_string(file).unwrap(), "original");
        assert_eq!(std::fs::read_dir(root).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn inspector_requires_real_project_directory_components() {
        use std::os::unix::fs::symlink;

        let fixture = TempDir::new().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let registered = root.join("registered");
        std::fs::create_dir_all(registered.join("checkout")).unwrap();
        let file = registered.join("checkout/AGENTS.md");
        std::fs::write(&file, "# Fixture\n").unwrap();
        symlink(&registered, root.join("linked-parent")).unwrap();
        symlink(registered.join("checkout"), root.join("linked-checkout")).unwrap();

        for project in [
            root.join("linked-parent/checkout"),
            root.join("linked-checkout"),
        ] {
            let project = project.to_str().unwrap().to_owned();
            let inspect = ProjectInspectRequest {
                host_id: "local".into(),
                project: project.clone(),
                path: Some("AGENTS.md".into()),
            };
            assert!(inspect_local_project(&inspect).is_err());
            let save = ProjectSaveRequest {
                host_id: "local".into(),
                project,
                path: "AGENTS.md".into(),
                content: "# Changed\n".into(),
                revision: sha256_hex(b"# Fixture\n"),
            };
            assert!(save_local_project_file(&save).is_err());
        }
        assert_eq!(std::fs::read_to_string(file).unwrap(), "# Fixture\n");
    }

    #[cfg(unix)]
    #[test]
    fn discovery_lists_the_first_hundred_real_skills_in_path_order() {
        use std::os::unix::fs::symlink;

        let fixture = TempDir::new().unwrap();
        let root = fixture.path().canonicalize().unwrap();
        let profiles = root.join("skills");
        for index in (0..101).rev() {
            let directory = profiles.join(format!("skill-{index:03}"));
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("SKILL.md"), "# Fixture\n").unwrap();
        }
        let linked = profiles.join("alias");
        std::fs::create_dir(&linked).unwrap();
        symlink(profiles.join("skill-000/SKILL.md"), linked.join("SKILL.md")).unwrap();

        let listed = inspect_local_project(&ProjectInspectRequest {
            host_id: "local".into(),
            project: root.to_str().unwrap().into(),
            path: None,
        })
        .unwrap();
        let mut listed = listed
            .files
            .iter()
            .filter(|file| file.kind == ProjectFileKind::Skill);
        for index in 0..100 {
            assert_eq!(
                listed.next().unwrap().path,
                format!("skills/skill-{index:03}/SKILL.md")
            );
        }
        assert!(listed.next().is_none());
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
