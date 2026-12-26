//! CENTCOM control contract engine (Rust port of the deployed CENTCOM state
//! machine, `electron/centcom*.cjs`).
//!
//! The engine owns the durable orchestration state: configuration and
//! authority, the outcome journal, request-ID deduplication, directive
//! staging/approval/execution, automation drafts, coordination (mission)
//! records, alert scheduling, and budgets. Everything that needs live host or
//! provider access goes through injected traits so the contract can be proven
//! against synthetic providers and temporary fixtures, exactly like the
//! deployed test harness.
//!
//! The provider turn lifecycle (submission receipts, journal cursors,
//! cancellation reconciliation) is represented by its durable data
//! (`providerTurn`) and the reconciliation rules that decide completion; the
//! live polling loop lives in the desktop service layer.

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

pub const ENVELOPE_VERSION: i64 = 1;
const CONTEXT_REVISION: i64 = 2;
const OUTCOME_RETENTION: usize = 2000;
const AUDIT_LIMIT: usize = 100;

pub const AUTOMATION_KINDS: [&str; 4] =
    ["specops_workflow", "oporder", "preset", "centcom_trigger"];
/// Permanent configuration changes require Watch Officer review in both
/// authority modes (deployed control contract).
pub const PERMANENT_OPERATIONS: [&str; 4] = [
    "configuration.save",
    "specops.configure",
    "oporder.enroll",
    "automation.apply",
];
pub const PROVIDERS: [&str; 4] = ["codex", "claude", "antigravity", "opencode"];
pub const AUTHORITIES: [&str; 2] = ["gated", "autonomous"];
const PRECONDITION_KEYS: [&str; 7] = [
    "sessionKey",
    "state",
    "processId",
    "startedAt",
    "turnId",
    "revision",
    "stage",
];

fn validate_preconditions(value: &Value) -> Result<(), String> {
    let Some(object) = value.as_object() else {
        return Err("Unknown or malformed approval precondition".into());
    };
    if object
        .keys()
        .any(|key| !PRECONDITION_KEYS.contains(&key.as_str()))
    {
        return Err("Unknown or malformed approval precondition".into());
    }
    for (key, value) in object {
        if value
            .as_str()
            .map(|text| text.is_empty() || text.contains('\0') || js_len(text) > 1000)
            .unwrap_or(true)
        {
            return Err(format!("Invalid approval precondition: {key}"));
        }
    }
    Ok(())
}

fn mission_object<'a>(
    value: &'a Value,
    required: &[&str],
    optional: &[&str],
) -> Result<&'a serde_json::Map<String, Value>, String> {
    let object = value
        .as_object()
        .ok_or_else(|| "Malformed mission plan".to_string())?;
    if required.iter().any(|key| !object.contains_key(*key))
        || object
            .keys()
            .any(|key| !required.contains(&key.as_str()) && !optional.contains(&key.as_str()))
    {
        return Err("Malformed mission plan".into());
    }
    Ok(object)
}

fn mission_text(value: &Value, max: usize) -> Result<(), String> {
    let text = value
        .as_str()
        .ok_or_else(|| "Malformed mission plan".to_string())?;
    if text.is_empty() || text.contains('\0') || js_len(text) > max {
        return Err("Malformed mission plan".into());
    }
    Ok(())
}

fn mission_id(value: &Value) -> Result<(), String> {
    mission_text(value, 80)?;
    if !value
        .as_str()
        .unwrap()
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || character == '_' || character == '-')
    {
        return Err("Malformed mission plan".into());
    }
    Ok(())
}

fn mission_array<'a>(
    object: &'a serde_json::Map<String, Value>,
    key: &str,
    min: usize,
    max: usize,
) -> Result<&'a Vec<Value>, String> {
    let values = object
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| "Malformed mission plan".to_string())?;
    if values.len() < min || values.len() > max {
        return Err("Malformed mission plan".into());
    }
    Ok(values)
}

fn mission_strings(
    value: &Value,
    min: usize,
    max: usize,
    text_max: usize,
    id: bool,
) -> Result<(), String> {
    let values = value
        .as_array()
        .ok_or_else(|| "Malformed mission plan".to_string())?;
    if values.len() < min || values.len() > max {
        return Err("Malformed mission plan".into());
    }
    let mut seen = BTreeSet::new();
    for value in values {
        if id {
            mission_id(value)?;
        } else {
            mission_text(value, text_max)?;
        }
        if !seen.insert(value.as_str().unwrap().to_string()) {
            return Err("Malformed mission plan".into());
        }
    }
    Ok(())
}

fn mission_choice(value: &Value, choices: &[&str]) -> Result<(), String> {
    if !value
        .as_str()
        .map(|text| choices.contains(&text))
        .unwrap_or(false)
    {
        return Err("Malformed mission plan".into());
    }
    Ok(())
}

fn validate_mission_plan(plan: &Value) -> Result<(), String> {
    let object = mission_object(
        plan,
        &[
            "title",
            "links",
            "owners",
            "dependencies",
            "acceptanceCriteria",
            "blockers",
            "nextActions",
        ],
        &[],
    )?;
    mission_text(&object["title"], 150)?;
    for link in mission_array(object, "links", 1, 30)? {
        let link = mission_object(
            link,
            &["key", "kind", "externalId"],
            &["hostId", "repository", "revision"],
        )?;
        mission_id(&link["key"])?;
        mission_choice(
            &link["kind"],
            &["mission", "issue", "pr", "job", "artifact"],
        )?;
        mission_text(&link["externalId"], 300)?;
        if let Some(host) = link.get("hostId") {
            mission_id(host)?;
        }
        if let Some(repository) = link.get("repository") {
            mission_text(repository, 4096)?;
        }
        if let Some(revision) = link.get("revision") {
            mission_text(revision, 200)?;
        }
    }
    for owner in mission_array(object, "owners", 1, 20)? {
        let owner = mission_object(owner, &["sessionKey", "linkKeys"], &[])?;
        mission_text(&owner["sessionKey"], 300)?;
        mission_strings(&owner["linkKeys"], 1, 30, 80, true)?;
    }
    for dependency in mission_array(object, "dependencies", 0, 30)? {
        let dependency = mission_object(
            dependency,
            &["linkKey", "requires", "status", "evidenceOutcomeIds"],
            &[],
        )?;
        mission_id(&dependency["linkKey"])?;
        mission_strings(&dependency["requires"], 1, 30, 80, true)?;
        mission_choice(
            &dependency["status"],
            &["unknown", "blocked", "claimed_satisfied"],
        )?;
        mission_strings(&dependency["evidenceOutcomeIds"], 0, 10, 100, false)?;
    }
    for criterion in mission_array(object, "acceptanceCriteria", 0, 30)? {
        let criterion = mission_object(
            criterion,
            &["id", "text", "linkKeys", "status", "evidenceOutcomeIds"],
            &[],
        )?;
        mission_id(&criterion["id"])?;
        mission_text(&criterion["text"], 1000)?;
        mission_strings(&criterion["linkKeys"], 1, 30, 80, true)?;
        mission_choice(
            &criterion["status"],
            &["unverified", "blocked", "claimed_satisfied"],
        )?;
        mission_strings(&criterion["evidenceOutcomeIds"], 0, 10, 100, false)?;
    }
    for section in ["blockers", "nextActions"] {
        for note in mission_array(object, section, 0, 30)? {
            let note = mission_object(note, &["id", "text", "linkKeys"], &[])?;
            mission_id(&note["id"])?;
            mission_text(&note["text"], 1000)?;
            mission_strings(&note["linkKeys"], 1, 30, 80, true)?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct Limits {
    pub queries: usize,
    pub directives: usize,
    pub automations: usize,
    pub query_hops: usize,
    pub result_bytes: usize,
    pub page_size: usize,
    pub envelope_bytes: usize,
    pub coordination_records: usize,
    pub coordination_plan_bytes: usize,
    pub coordination_evidence: usize,
    pub coordination_record_bytes: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            queries: 5,
            directives: 20,
            automations: 10,
            query_hops: 3,
            result_bytes: 64_000,
            page_size: 50,
            envelope_bytes: 256_000,
            coordination_records: 100,
            coordination_plan_bytes: 24_000,
            coordination_evidence: 50,
            coordination_record_bytes: 64_000,
        }
    }
}

pub fn limits() -> Limits {
    Limits::default()
}

// ---------------------------------------------------------------------------
// JavaScript-faithful text helpers. Length limits count UTF-16 units like
// JavaScript, so an astral character uses two (workspace_store precedent).
// ---------------------------------------------------------------------------

pub fn js_len(value: &str) -> usize {
    value.encode_utf16().count()
}

pub fn js_slice(value: &str, max: usize) -> String {
    if js_len(value) <= max {
        return value.to_string();
    }
    let mut units = 0;
    for (index, ch) in value.char_indices() {
        let width = if (ch as u32) > 0xFFFF { 2 } else { 1 };
        if units + width > max {
            return value[..index].to_string();
        }
        units += width;
    }
    value.to_string()
}

fn is_object(value: &Value) -> bool {
    value.is_object()
}

fn text_field(value: &Value, max: usize, label: &str) -> Result<String, String> {
    let value = value.as_str().ok_or_else(|| format!("Invalid {label}"))?;
    if value.trim().is_empty() || js_len(value) > max || value.contains('\0') {
        return Err(format!("Invalid {label}"));
    }
    Ok(value.trim().to_string())
}

fn json_bytes(value: &Value) -> usize {
    value.to_string().len()
}

fn non_null(value: Value) -> Option<Value> {
    if value.is_null() { None } else { Some(value) }
}

fn string_value(value: Value) -> Option<Value> {
    if value.is_string() { Some(value) } else { None }
}

fn array_value(value: Value) -> Option<Value> {
    if value.is_array() { Some(value) } else { None }
}

fn empty_array() -> &'static Vec<Value> {
    static EMPTY: OnceLock<Vec<Value>> = OnceLock::new();
    EMPTY.get_or_init(Vec::new)
}
fn object_or(value: &Value, default: Value) -> Value {
    if value.is_object() {
        value.clone()
    } else {
        default
    }
}

fn null_filter(value: Value) -> Value {
    if value.is_null() { Value::Null } else { value }
}

fn optional_str(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

// ---------------------------------------------------------------------------
// Contract helpers: fingerprint, redaction, bounding.
// ---------------------------------------------------------------------------

/// Deterministic canonical JSON with sorted object keys, matching the deployed
/// `JSON.stringify(canonical(v))` fingerprint input.
pub fn canonical_json(value: &Value) -> String {
    match value {
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap(),
                        canonical_json(&map[*key])
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Number(number) => {
            if let Some(int) = number.as_i64() {
                int.to_string()
            } else if let Some(uint) = number.as_u64() {
                uint.to_string()
            } else {
                number.to_string()
            }
        }
        other => other.to_string(),
    }
}

/// Bounded, redacted summary of a directive's reviewed scope (its
/// preconditions): credentials masked, output capped, safe to journal and
/// to render on the approval card.
pub fn reviewed_scope_summary(scope: &Value) -> String {
    js_slice(&canonical_json(&redact(scope)), 160)
}

fn binding_summary(binding: &Value) -> Value {
    let evidence = binding.get("evidence").cloned().unwrap_or(Value::Null);
    if evidence.get("targets").and_then(Value::as_array).is_none() {
        return Value::Null;
    }
    let targets = evidence["targets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|target| {
            json!({
                "identity": bounded(target.get("identity").unwrap_or(&Value::Null), 8000),
                "controller": bounded(target.get("controller").unwrap_or(&Value::Null), 8000),
                "revision": bounded(target.get("revision").unwrap_or(&Value::Null), 8000),
            })
        })
        .collect::<Vec<_>>();
    json!({
        "version": binding.get("version").cloned().unwrap_or(Value::Null),
        "requestHash": binding.get("requestHash").cloned().unwrap_or(Value::Null),
        "evidenceHash": binding.get("evidenceHash").cloned().unwrap_or(Value::Null),
        "admissionUnknowns": bounded(evidence.get("admissionUnknowns").unwrap_or(&Value::Null), 8000),
        "worktreeRecoveries": bounded(evidence.get("worktreeRecoveries").unwrap_or(&Value::Null), 8000),
        "targets": targets,
        "authority": bounded(evidence.get("authority").unwrap_or(&Value::Null), 8000),
        "request": bounded(evidence.get("requestEvidence").unwrap_or(&Value::Null), 8000),
        "operation": bounded(evidence.get("operationEvidence").unwrap_or(&Value::Null), 8000),
    })
}

pub fn fingerprint(value: &Value) -> String {
    let mut hasher = Sha256::new();
    hasher.update(canonical_json(value).as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn regex(pattern: &str) -> &'static regex::Regex {
    static REDACT_KEY: OnceLock<regex::Regex> = OnceLock::new();
    static REDACT_KEY_KEEP: OnceLock<regex::Regex> = OnceLock::new();
    static PRIVATE_KEY_BLOCK: OnceLock<regex::Regex> = OnceLock::new();
    static TOKEN_VALUE: OnceLock<regex::Regex> = OnceLock::new();
    static CREDENTIAL_ASSIGNMENT: OnceLock<regex::Regex> = OnceLock::new();
    // Distinct statics per pattern so each caches independently.
    match pattern {
        "key" => REDACT_KEY.get_or_init(|| regex::Regex::new(r"(?i)password|secret|token|credential|privatekey|authorization").unwrap()),
        "key_keep" => REDACT_KEY_KEEP.get_or_init(|| regex::Regex::new(r"(?i)tokens|tokenCount").unwrap()),
        "private_key" => PRIVATE_KEY_BLOCK.get_or_init(|| regex::Regex::new(r"-----BEGIN [^-]*PRIVATE KEY-----[\s\S]*?-----END [^-]*PRIVATE KEY-----").unwrap()),
        "token" => TOKEN_VALUE.get_or_init(|| regex::Regex::new(r"\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|sk-(?:proj-)?[A-Za-z0-9_-]{20,}|AKIA[A-Z0-9]{16})\b").unwrap()),
        "assignment" => CREDENTIAL_ASSIGNMENT.get_or_init(|| regex::Regex::new(r"(?i)\b(Bearer\s+|(?:password|api[_-]?key|token|secret)\s*[:=]\s*)[^\s,;]+").unwrap()),
        _ => unreachable!("unknown redaction pattern"),
    }
}

/// Evidence can contain pasted credentials. Never persist them in the outcome
/// journal (deployed `redact`).
pub fn redact(value: &Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (key, item) in map {
                let redacted = regex("key").is_match(key) && !regex("key_keep").is_match(key);
                out.insert(
                    key.clone(),
                    if redacted {
                        json!("[REDACTED]")
                    } else {
                        redact(item)
                    },
                );
            }
            Value::Object(out)
        }
        Value::String(text) => {
            let mut out = regex("private_key")
                .replace_all(text, "[REDACTED PRIVATE KEY]")
                .into_owned();
            out = regex("token")
                .replace_all(&out, "[REDACTED TOKEN]")
                .into_owned();
            out = regex("assignment")
                .replace_all(&out, "${1}[REDACTED]")
                .into_owned();
            Value::String(out)
        }
        other => other.clone(),
    }
}

pub fn bounded(value: &Value, max_bytes: usize) -> Value {
    let safe = redact(value);
    let serialized = safe.to_string();
    if serialized.len() <= max_bytes {
        return safe;
    }
    // Preview is the first max/2 bytes cut at a character boundary.
    let preview = {
        let mut end = max_bytes / 2;
        while end > 0 && !serialized.is_char_boundary(end) {
            end -= 1;
        }
        &serialized[..end]
    };
    json!({
        "truncated": true,
        "originalBytes": serialized.len(),
        "reason": "Result byte limit exceeded; narrow filters or read a smaller page.",
        "preview": preview,
    })
}

// ---------------------------------------------------------------------------
// Envelope parsing (deployed `parseCentcomEnvelope`).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub enum EnvelopeParse {
    /// No actionable block; the turn finishes as regular advisory.
    None,
    /// Hard parse error, delivered as a `malformed_envelope` diagnostic.
    Error(String),
    Ok(Envelope),
}

#[derive(Clone, Debug)]
pub struct Envelope {
    pub version: i64,
    pub rationale: String,
    pub diagnostics: Vec<Value>,
    pub queries: Vec<Value>,
    pub directives: Vec<Value>,
    pub automations: Vec<Value>,
}

/// Scans `​```agentc2-c2` fenced blocks the way the deployed regex does.
/// Returns the block bodies plus whether one block is unterminated.
fn find_envelope_blocks(text: &str) -> (Vec<&str>, bool) {
    let mut blocks = Vec::new();
    let mut unterminated = false;
    let mut rest = text;
    while let Some(pos) = rest.find("```agentc2-c2") {
        let after = &rest[pos + "```agentc2-c2".len()..];
        let body_start = if let Some(stripped) = after.strip_prefix("\r\n") {
            stripped
        } else if let Some(stripped) = after.strip_prefix('\n') {
            stripped
        } else {
            // Opening fence without a newline: not a match; keep scanning.
            rest = after;
            continue;
        };
        let bytes = body_start.as_bytes();
        let mut close: Option<(usize, usize)> = None; // (content_end, next_start)
        let mut search = 0;
        while search + 3 <= bytes.len() {
            if bytes[search] == b'\r'
                && bytes.get(search + 1) == Some(&b'\n')
                && bytes[search + 2..].starts_with(b"```")
            {
                close = Some((search, search + 2 + 3));
                break;
            }
            if bytes[search] == b'\n' && bytes[search + 1..].starts_with(b"```") {
                close = Some((search, search + 1 + 3));
                break;
            }
            search += 1;
        }
        match close {
            Some((end, next)) => {
                blocks.push(&body_start[..end]);
                rest = &body_start[next..];
            }
            None => {
                unterminated = true;
                break;
            }
        }
    }
    (blocks, unterminated)
}

pub fn parse_envelope(raw_text: &str) -> EnvelopeParse {
    if raw_text.trim().is_empty() {
        return EnvelopeParse::None;
    }
    let (blocks, unterminated) = find_envelope_blocks(raw_text);
    if blocks.is_empty() {
        return if raw_text.contains("```agentc2-c2") || unterminated {
            EnvelopeParse::Error("Unterminated agentc2-c2 block".into())
        } else {
            EnvelopeParse::None
        };
    }
    if unterminated || blocks.len() != 1 {
        return EnvelopeParse::Error("Exactly one agentc2-c2 block is allowed".into());
    }
    let body = blocks[0];
    if body.len() > limits().envelope_bytes {
        return EnvelopeParse::Error("Envelope byte limit exceeded".into());
    }
    let parsed: Value = match serde_json::from_str(body) {
        Ok(value) => value,
        Err(_) => return EnvelopeParse::Error("Malformed JSON in agentc2-c2 block".into()),
    };
    if !is_object(&parsed)
        || parsed.get("version").and_then(Value::as_i64) != Some(ENVELOPE_VERSION)
    {
        return EnvelopeParse::Error(format!("Envelope requires version: {ENVELOPE_VERSION}"));
    }
    let mut diagnostics = Vec::new();
    let rationale = match parsed.get("rationale").and_then(Value::as_str) {
        Some(value) => {
            if js_len(value) > 2000 {
                diagnostics.push(json!({"code": "truncated", "field": "rationale", "originalLength": js_len(value), "limit": 2000}));
            }
            js_slice(value, 2000)
        }
        None => String::new(),
    };
    for key in parsed.as_object().unwrap().keys() {
        if ![
            "version",
            "rationale",
            "queries",
            "directives",
            "automations",
        ]
        .contains(&key.as_str())
        {
            diagnostics.push(
                json!({"code": "invalid_field", "field": key, "message": "Unknown envelope field"}),
            );
        }
    }
    let mut collections = serde_json::Map::new();
    for collection in ["queries", "directives", "automations"] {
        collections.insert(collection.to_string(), json!([]));
    }
    let limit_for = |collection: &str| -> usize {
        match collection {
            "queries" => limits().queries,
            "directives" => limits().directives,
            _ => limits().automations,
        }
    };
    for collection in ["queries", "directives", "automations"] {
        let Some(value) = parsed.get(collection) else {
            continue;
        };
        let Some(array) = value.as_array() else {
            diagnostics.push(json!({"code": "invalid_collection", "collection": collection, "message": "Expected an array"}));
            continue;
        };
        let entries = collections
            .get_mut(collection)
            .unwrap()
            .as_array_mut()
            .unwrap();
        for (index, request) in array.iter().enumerate() {
            let client_request_id = request
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string);
            let diagnostic = json!({"collection": collection, "index": index, "clientRequestId": client_request_id});
            let push = |diagnostics: &mut Vec<Value>, entry: &Value, code: &str, message: &str| {
                let mut entry = entry.clone();
                entry
                    .as_object_mut()
                    .unwrap()
                    .insert("code".into(), json!(code));
                entry
                    .as_object_mut()
                    .unwrap()
                    .insert("message".into(), json!(message));
                diagnostics.push(entry);
            };
            if index >= limit_for(collection) {
                push(
                    &mut diagnostics,
                    &diagnostic,
                    "over_limit",
                    &format!("{collection} limit is {}", limit_for(collection)),
                );
                continue;
            }
            let kind = request.get("kind").or_else(|| request.get("type"));
            let invalid_shape = !is_object(request)
                || kind.and_then(Value::as_str).is_none()
                || (request.get("kind").is_some()
                    && request.get("type").is_some()
                    && request.get("kind") != request.get("type"))
                || request
                    .get("id")
                    .map(|id| {
                        !id.is_string()
                            || id.as_str().unwrap().is_empty()
                            || id.as_str().unwrap().contains('\0')
                            || js_len(id.as_str().unwrap()) > 200
                    })
                    .unwrap_or(false)
                || request
                    .get("params")
                    .map(|params| !is_object(params))
                    .unwrap_or(false)
                || request
                    .get("preconditions")
                    .map(|pre| !is_object(pre))
                    .unwrap_or(false);
            if invalid_shape {
                push(
                    &mut diagnostics,
                    &diagnostic,
                    "invalid_request",
                    "Expected kind, optional string id, and object params/preconditions",
                );
                continue;
            }
            let fields: &[&str] = if collection == "automations" {
                &["id", "kind", "title", "rationale", "evidence", "payload"]
            } else {
                &[
                    "id",
                    "kind",
                    "type",
                    "params",
                    "summary",
                    "rationale",
                    "preconditions",
                ]
            };
            let invalid_field: Option<String> = request
                .as_object()
                .unwrap()
                .keys()
                .find(|key| !fields.contains(&key.as_str()))
                .cloned();
            let invalid_text: Option<String> = ["title", "summary", "rationale"]
                .iter()
                .find(|key| {
                    request
                        .get(*key)
                        .map(|value| {
                            value
                                .as_str()
                                .map(|text| {
                                    js_len(text) > if **key == "rationale" { 2000 } else { 150 }
                                })
                                .unwrap_or(true)
                        })
                        .unwrap_or(false)
                })
                .map(|key| key.to_string());
            if let Some(field) = invalid_field.or(invalid_text) {
                push(
                    &mut diagnostics,
                    &diagnostic,
                    "invalid_request",
                    &format!("Invalid request field: {field}"),
                );
                continue;
            }
            if let Some(evidence) = request.get("evidence") {
                let bad = evidence
                    .as_array()
                    .map(|items| {
                        items.len() > 10
                            || items.iter().any(|item| {
                                item.as_str()
                                    .map(|text| js_len(text) > 2000)
                                    .unwrap_or(true)
                            })
                    })
                    .unwrap_or(true);
                if bad {
                    push(
                        &mut diagnostics,
                        &diagnostic,
                        "invalid_request",
                        "Evidence must contain at most ten strings, each at most 2000 characters",
                    );
                    continue;
                }
            }
            entries.push(request.clone());
        }
    }
    EnvelopeParse::Ok(Envelope {
        version: ENVELOPE_VERSION,
        rationale,
        diagnostics,
        queries: collections["queries"].as_array().unwrap().clone(),
        directives: collections["directives"].as_array().unwrap().clone(),
        automations: collections["automations"].as_array().unwrap().clone(),
    })
}

// ---------------------------------------------------------------------------
// Configuration (deployed `defaults`/`validateConfig`).
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Triggers {
    pub on_specops_halt: bool,
    pub on_loop_fault: bool,
    pub on_flash_traffic: bool,
    pub on_unit_failed: bool,
    pub on_unit_completed: bool,
    pub on_dependency_change: bool,
    pub fallback_seconds: i64,
    pub cooldown_seconds: i64,
    pub max_auto_turns_per_hour: i64,
}

impl Default for Triggers {
    fn default() -> Self {
        Self {
            on_specops_halt: true,
            on_loop_fault: true,
            on_flash_traffic: true,
            on_unit_failed: true,
            on_unit_completed: true,
            on_dependency_change: true,
            fallback_seconds: 600,
            cooldown_seconds: 60,
            max_auto_turns_per_hour: 12,
        }
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CentcomConfig {
    pub version: i64,
    pub host_id: String,
    pub provider: String,
    pub model: String,
    pub authority: String,
    pub objective: String,
    pub triggers: Triggers,
    pub max_directives_per_turn: i64,
    pub max_budget_usd: Option<f64>,
    pub turn_deadline_seconds: i64,
    pub cancellation_deadline_seconds: i64,
}

pub fn defaults(default_host_id: &str) -> CentcomConfig {
    CentcomConfig {
        version: 1,
        host_id: default_host_id.to_string(),
        provider: "codex".into(),
        model: "gpt-6-astra".into(),
        authority: "gated".into(),
        objective: String::new(),
        triggers: Triggers::default(),
        max_directives_per_turn: 5,
        max_budget_usd: Some(10.0),
        turn_deadline_seconds: 600,
        cancellation_deadline_seconds: 10,
    }
}

fn integer_in(value: Option<&Value>, min: i64, max: i64) -> Result<i64, String> {
    let value = value
        .and_then(Value::as_i64)
        .ok_or_else(|| "Invalid value".to_string())?;
    if value < min || value > max {
        return Err("Invalid value".into());
    }
    Ok(value)
}

pub fn validate_config(input: &Value) -> Result<CentcomConfig, String> {
    if !is_object(input) || input.get("version").and_then(Value::as_i64) != Some(1) {
        return Err("Invalid CENTCOM configuration".into());
    }
    let host_id = text_field(input.get("hostId").unwrap_or(&Value::Null), 80, "host ID")?;
    let provider = input
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !PROVIDERS.contains(&provider) {
        return Err("Unsupported provider for CENTCOM".into());
    }
    let model = text_field(input.get("model").unwrap_or(&Value::Null), 200, "model ID")?;
    let authority = input
        .get("authority")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !AUTHORITIES.contains(&authority) {
        return Err("Invalid authority mode".into());
    }
    if let Some(objective) = input.get("objective")
        && !objective.is_null()
    {
        let objective = objective
            .as_str()
            .ok_or_else(|| "Invalid standing assignment".to_string())?;
        if js_len(objective) > 8000 || objective.contains('\0') {
            return Err("Invalid standing assignment".into());
        }
    }
    let triggers_value = input
        .get("triggers")
        .cloned()
        .unwrap_or(Value::Object(serde_json::Map::new()));
    let bool_field = |name: &str| -> Result<bool, String> {
        triggers_value
            .get(name)
            .and_then(Value::as_bool)
            .ok_or_else(|| "Invalid event trigger configuration".into())
    };
    let on_specops_halt = bool_field("onSpecopsHalt")?;
    let on_loop_fault = bool_field("onLoopFault")?;
    let on_flash_traffic = bool_field("onFlashTraffic")?;
    let on_unit_failed = bool_field("onUnitFailed")?;
    let cooldown_seconds = integer_in(triggers_value.get("cooldownSeconds"), 10, 3600)
        .map_err(|_| "Invalid event trigger configuration".to_string())?;
    let max_auto_turns_per_hour = integer_in(triggers_value.get("maxAutoTurnsPerHour"), 1, 100)
        .map_err(|_| "Invalid event trigger configuration".to_string())?;
    let optional_bool = |name: &str| -> Result<bool, String> {
        match triggers_value.get(name) {
            None | Some(Value::Null) => Ok(true),
            Some(value) => value
                .as_bool()
                .ok_or_else(|| "Invalid event trigger configuration".into()),
        }
    };
    let on_unit_completed = optional_bool("onUnitCompleted")?;
    let on_dependency_change = optional_bool("onDependencyChange")?;
    let fallback_seconds = match triggers_value.get("fallbackSeconds") {
        None | Some(Value::Null) => 600,
        Some(value) => {
            let value = value
                .as_i64()
                .ok_or_else(|| "Fallback must be disabled or at least ten minutes".to_string())?;
            if value != 0 && !(600..=86400).contains(&value) {
                return Err("Fallback must be disabled or at least ten minutes".into());
            }
            value
        }
    };
    let max_directives_per_turn = integer_in(input.get("maxDirectivesPerTurn"), 1, 20)
        .map_err(|_| "maxDirectivesPerTurn must be between 1 and 20".to_string())?;
    let max_budget_usd = match input.get("maxBudgetUsd") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let value = value
                .as_f64()
                .filter(|value| value.is_finite() && *value > 0.0)
                .ok_or_else(|| "Invalid budget threshold".to_string())?;
            Some(value)
        }
    };
    let turn_deadline_seconds = match input.get("turnDeadlineSeconds") {
        None | Some(Value::Null) => 600,
        Some(value) => {
            integer_in(Some(value), 1, 86400).map_err(|_| "Invalid turn deadline".to_string())?
        }
    };
    let cancellation_deadline_seconds = match input.get("cancellationDeadlineSeconds") {
        None | Some(Value::Null) => 10,
        Some(value) => integer_in(Some(value), 1, 120)
            .map_err(|_| "Invalid cancellation deadline".to_string())?,
    };
    Ok(CentcomConfig {
        version: 1,
        host_id,
        provider: provider.into(),
        model,
        authority: authority.into(),
        objective: input
            .get("objective")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_string(),
        triggers: Triggers {
            on_specops_halt,
            on_loop_fault,
            on_flash_traffic,
            on_unit_failed,
            on_unit_completed,
            on_dependency_change,
            fallback_seconds,
            cooldown_seconds,
            max_auto_turns_per_hour,
        },
        turn_deadline_seconds,
        cancellation_deadline_seconds,
        max_directives_per_turn,
        max_budget_usd,
    })
}

// ---------------------------------------------------------------------------
// Durable records.
// ---------------------------------------------------------------------------

/// Executable adapter for directive operations (synthetic providers in tests,
/// live host services in the desktop layer).
pub trait DirectiveExecutor: Send + Sync {
    fn query(&self, operation: &str, _input: &Value) -> Result<Value, String> {
        Err(format!(
            "Query {operation} has no wired executor in this build; no live fleet evidence"
        ))
    }

    fn execute_reviewed(
        &self,
        operation: &str,
        input: &Value,
        preconditions: &Value,
        _evidence: &Value,
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> Result<Value, DirectiveFailure> {
        authorize().map_err(DirectiveFailure::new)?;
        self.execute(operation, input, preconditions)
    }

    /// Capture the current target, controller, revision, and authorization
    /// evidence used to bind a directive before review or dispatch.
    fn capture_evidence(
        &self,
        operation: &str,
        input: &Value,
        preconditions: &Value,
        authority: &Value,
    ) -> Result<Value, String>;

    fn execute(
        &self,
        operation: &str,
        input: &Value,
        preconditions: &Value,
    ) -> Result<Value, DirectiveFailure>;
}

#[derive(Clone, Debug)]
pub struct DirectiveFailure {
    pub message: String,
    pub uncertain: bool,
    pub command_id: Option<String>,
    pub session_id: Option<String>,
}

impl DirectiveFailure {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            uncertain: false,
            command_id: None,
            session_id: None,
        }
    }
    pub fn uncertain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            uncertain: true,
            command_id: None,
            session_id: None,
        }
    }
}

/// Persistence adapter for automation drafts (settings store, SPECOPS
/// definition, commander triggers). Preview is read-only; saving a draft never
/// applies its configuration.
pub trait AutomationAdapter: Send + Sync {
    fn applies_commander_triggers(&self) -> bool {
        false
    }
    /// Validate and normalize a draft payload; returns `{ payload, artifact, before, baseRevision }`.
    fn validate(&self, kind: &str, payload: &Value) -> Result<Value, String>;
    /// Read the saved artifact back from disk for a draft; `None` when absent.
    fn readback(&self, kind: &str, payload: &Value) -> Result<Option<Value>, String>;
    /// Persist the reviewed artifact.
    fn apply(&self, kind: &str, payload: &Value) -> Result<Value, String>;
}

/// One entry of the operations registry the engine validates against. The
/// full deployed 69-operation catalog lives in the Electron engine until the
/// operations port lands; the Rust engine consumes whatever registry it is
/// given and rejects unknown operations, exactly like the deployed catalog.
#[derive(Clone, Debug)]
pub struct OperationSpec {
    pub operation: &'static str,
    pub classification: &'static str, // "query" | "action"
    pub review_required: bool,
    pub available: bool,
    pub unavailable_reason: Option<&'static str>,
}

/// Minimal registry covering the operations this issue restores; callers may
/// extend it with their own entries.
pub fn default_operations() -> Vec<OperationSpec> {
    vec![
        OperationSpec {
            operation: "units.list",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "unit.inspect",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "hosts.inspect",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "capabilities.read",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "outcomes.read",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "missions.read",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "mission.inspect",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "history.read",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "context.read",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "artifact.read",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "diff.files",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "diff.detail",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "admission.check",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "automation.validate",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "automation.preview",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "automation.read",
            classification: "query",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "unit.create",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "unit.stop",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "unit.interrupt",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "unit.send",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "unit.steer",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "mission.update",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "specops.launch",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "specops.control",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "specops.configure",
            classification: "action",
            review_required: true,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "exercise.create",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "exercise.control",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "sitrep.handoff",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "flash.decide",
            classification: "action",
            review_required: false,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "configuration.save",
            classification: "action",
            review_required: true,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "oporder.enroll",
            classification: "action",
            review_required: true,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "automation.apply",
            classification: "action",
            review_required: true,
            available: true,
            unavailable_reason: None,
        },
        OperationSpec {
            operation: "unit.resume",
            classification: "action",
            review_required: false,
            available: false,
            unavailable_reason: Some(
                "Unit resume is unsupported; use explicit create or control operations",
            ),
        },
        OperationSpec {
            operation: "history.discover",
            classification: "query",
            review_required: false,
            available: false,
            unavailable_reason: Some("History discovery is unsupported"),
        },
        OperationSpec {
            operation: "history.cleanup",
            classification: "action",
            review_required: false,
            available: false,
            unavailable_reason: Some("History cleanup is unsupported"),
        },
    ]
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

fn uuid_hex() -> String {
    Uuid::new_v4().simple().to_string()
}

fn ensure_private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn write_private_json(path: &Path, value: &Value) -> io::Result<()> {
    let temp = path.with_extension("tmp");
    let bytes = serde_json::to_vec_pretty(value)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    fs::write(&temp, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o600))?;
    }
    fs::rename(&temp, path)?;
    Ok(())
}

pub struct CentcomEngine {
    directory: PathBuf,
    state: Value,
    operations: Vec<OperationSpec>,
    executor: Option<Arc<dyn DirectiveExecutor>>,
    automations: Option<Arc<dyn AutomationAdapter>>,
    now: Box<dyn Fn() -> i64 + Send + Sync>,
    disposed: bool,
}

impl CentcomEngine {
    pub fn open(directory: impl AsRef<Path>) -> Result<Self, String> {
        Self::open_with(directory, default_operations(), None, None)
    }

    pub fn open_with(
        directory: impl AsRef<Path>,
        operations: Vec<OperationSpec>,
        executor: Option<Box<dyn DirectiveExecutor>>,
        automations: Option<Box<dyn AutomationAdapter>>,
    ) -> Result<Self, String> {
        let directory = directory.as_ref().to_path_buf();
        ensure_private_dir(&directory)
            .map_err(|err| format!("Cannot create CENTCOM directory: {err}"))?;
        let state_file = directory.join("centcom.json");
        let mut state = json!({
            "version": 1,
            "config": defaults("default"),
            "session": null,
            "contextRevision": CONTEXT_REVISION,
            "commanderIdentities": [],
            "consoleCommands": {},
            "status": "idle",
            "activeLogicalTurn": null,
            "providerTurn": null,
            "seenEventSignatures": {},
            "autoTurnsLastHour": [],
            "costUsd": 0.0,
            "costKnown": true,
            "paused": false,
            "directives": [],
            "automations": [],
            "auditLog": [],
            "outcomes": [],
            "outcomeSequence": 0,
            "outcomeVersions": {},
            "requests": {},
            "pendingAlerts": [],
            "inFlightAlerts": [],
            "observedUnits": {},
            "observedMissions": {},
            "coordination": [],
            "lastAutoWakeAt": 0,
            "lastAssessmentAt": 0,
        });
        if state_file.exists() {
            let saved: Value =
                serde_json::from_slice(&fs::read(&state_file).map_err(|err| err.to_string())?)
                    .map_err(|err| format!("Could not load CENTCOM state: {err}"))?;
            if saved.get("version").and_then(Value::as_i64) == Some(1) {
                let saved_config = saved
                    .get("config")
                    .cloned()
                    .unwrap_or_else(|| json!(defaults("default")));
                let validated = validate_config(&saved_config)?;
                let config = serde_json::to_value(&validated).map_err(|err| err.to_string())?;
                if let Some(object) = state.as_object_mut() {
                    for (key, value) in saved.as_object().unwrap() {
                        object.insert(key.clone(), value.clone());
                    }
                    object.insert("config".into(), config);
                    for key in [
                        "commanderIdentities",
                        "directives",
                        "automations",
                        "auditLog",
                        "coordination",
                        "pendingAlerts",
                        "inFlightAlerts",
                        "autoTurnsLastHour",
                        "outcomes",
                    ] {
                        if !object
                            .get(key)
                            .map(|value| value.is_array())
                            .unwrap_or(false)
                        {
                            object.insert(key.into(), json!([]));
                        }
                    }
                    for key in [
                        "consoleCommands",
                        "seenEventSignatures",
                        "outcomeVersions",
                        "requests",
                        "observedUnits",
                        "observedMissions",
                    ] {
                        if !object
                            .get(key)
                            .map(|value| value.is_object())
                            .unwrap_or(false)
                        {
                            object.insert(key.into(), json!({}));
                        }
                    }
                }
            }
        }
        let mut engine = Self {
            directory,
            state,
            operations,
            executor: executor.map(Arc::from),
            automations: automations.map(Arc::from),
            now: Box::new(now_millis),
            disposed: false,
        };
        engine.apply_load_invariants();
        Ok(engine)
    }

    pub fn with_clock(mut self, clock: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.now = Box::new(clock);
        self
    }

    fn now(&self) -> i64 {
        (self.now)()
    }

    pub fn directory(&self) -> &Path {
        &self.directory
    }

    pub fn state_file(&self) -> PathBuf {
        self.directory.join("centcom.json")
    }

    // -----------------------------------------------------------------------
    // Crash / restart recovery invariants (deployed engine).
    // -----------------------------------------------------------------------

    fn apply_load_invariants(&mut self) {
        let status = self.state["status"].as_str().unwrap_or("idle").to_string();
        if ["starting", "running"].contains(&status.as_str()) {
            self.state["status"] = json!("halted");
            self.state["error"] =
                json!("Application restarted during CENTCOM turn. Inspect state before resuming.");
        }
        for directive in self.state["directives"]
            .as_array_mut()
            .into_iter()
            .flatten()
        {
            if directive["state"].as_str() == Some("executing") {
                directive["state"] = json!("uncertain");
                directive["error"] = json!(
                    "Application restarted during directive execution; recheck target before retrying."
                );
            }
        }
        // Assign legacy journal rows stable identities before the migration saves.
        for entry in self.state["outcomes"].as_array_mut().into_iter().flatten() {
            let object = entry.as_object_mut().unwrap();
            if object.get("outcomeId").map(|v| v.is_null()).unwrap_or(true) {
                object.insert("outcomeId".into(), json!(uuid_hex()));
            }
            if object.get("serverId").map(|v| v.is_null()).unwrap_or(true) {
                object.insert("serverId".into(), json!(uuid_hex()));
            }
            if object.get("status").map(|v| v.is_null()).unwrap_or(true) {
                let status = object
                    .get("record")
                    .and_then(|record| record.get("state").or_else(|| record.get("outcome")))
                    .or_else(|| object.get("code"))
                    .or_else(|| object.get("phase"))
                    .and_then(Value::as_str)
                    .unwrap_or("observed");
                object.insert("status".into(), json!(status));
            }
        }
        // Interrupted queries become explicitly uncertain on restart. Mirror the
        // deployed recovery: for each query serverId only the LATEST correlated
        // row decides, so a later success (or failure) row supersedes an earlier
        // "running" row and a query that already reached a conclusion is never
        // re-reported as interrupted.
        let mut latest: BTreeMap<String, Value> = BTreeMap::new();
        for entry in self.state["outcomes"].as_array().into_iter().flatten() {
            let is_query = entry["collection"].as_str() == Some("query")
                || entry["requestCollection"].as_str() == Some("queries");
            if !is_query {
                continue;
            }
            let server_id = entry["serverId"].as_str().unwrap_or_default().to_string();
            latest.insert(server_id, entry.clone());
        }
        for entry in latest.values() {
            if entry["status"].as_str() == Some("running") {
                let server_id = entry["serverId"].as_str().unwrap_or_default().to_string();
                self.diagnostic_value(json!({
                    "code": "query_interrupted",
                    "collection": "queries",
                    "serverId": server_id,
                    "clientRequestId": entry["clientRequestId"].clone(),
                    "turnId": entry["turnId"].clone(),
                    "kind": entry["kind"].clone(),
                    "status": "uncertain",
                    "message": "Application restarted before query completion was persisted. Read-only queries may be submitted again.",
                }));
            }
        }
        for auto in self.state["automations"]
            .as_array_mut()
            .into_iter()
            .flatten()
        {
            if auto["state"].as_str() == Some("applying") {
                auto["state"] = json!("uncertain");
                auto["error"] = json!(
                    "Application restarted during automation persistence; inspect the saved artifact before retrying."
                );
            }
        }
        // Queued alerts survive restart; in-flight alerts requeue.
        if let Some(object) = self.state.as_object_mut() {
            let pending = object
                .get("pendingAlerts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let in_flight = object
                .get("inFlightAlerts")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            let mut merged = in_flight;
            merged.extend(pending);
            object.insert("pendingAlerts".into(), Value::Array(merged));
            object.insert("inFlightAlerts".into(), json!([]));
        }
        // Commander identity bookkeeping and context revision gate.
        self.record_commander_identity_current();
        let revision = self.state["contextRevision"].as_i64().unwrap_or(0);
        if revision != CONTEXT_REVISION {
            self.retire_session();
            self.state["contextRevision"] = json!(CONTEXT_REVISION);
        }
    }

    fn record_commander_identity_current(&mut self) {
        if let Some(identity) = self.commander_identity(&self.state["session"]) {
            let identities = self.state["commanderIdentities"].as_array_mut().unwrap();
            let known = identities.iter().any(|item| {
                item["hostId"].as_str() == identity["hostId"].as_str()
                    && item["key"].as_str() == identity["key"].as_str()
            });
            if !known {
                identities.push(identity);
            }
        }
    }

    fn commander_identity(&self, session: &Value) -> Option<Value> {
        let host_id = session["hostId"].as_str()?;
        let key = session["key"].as_str()?;
        Some(json!({
            "hostId": host_id,
            "key": key,
            "name": session["name"].clone(),
            "chatSessionId": session["chatSessionId"].clone(),
        }))
    }

    fn retire_session(&mut self) {
        if let Some(identity) = self.commander_identity(&self.state["session"]) {
            let identities = self.state["commanderIdentities"].as_array_mut().unwrap();
            let known = identities.iter().any(|item| {
                item["hostId"].as_str() == identity["hostId"].as_str()
                    && item["key"].as_str() == identity["key"].as_str()
            });
            if !known {
                identities.push(identity);
            }
        }
        self.state["session"] = Value::Null;
    }

    // -----------------------------------------------------------------------
    // Persistence and the outcome journal.
    // -----------------------------------------------------------------------

    pub fn save(&mut self) -> Result<(), String> {
        if self.disposed {
            return Ok(());
        }
        self.sync_outcomes();
        write_private_json(&self.state_file(), &self.state).map_err(|err| err.to_string())
    }

    fn sync_outcomes(&mut self) {
        let directives = self.state["directives"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let automations = self.state["automations"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        let audit = self.state["auditLog"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        for (collection, records) in [
            ("directive", directives),
            ("automation", automations),
            ("audit", audit),
        ] {
            for record in records {
                let key = format!("{collection}:{}", record["id"].as_str().unwrap_or_default());
                let version = fingerprint(&record);
                {
                    let versions = self.state["outcomeVersions"].as_object_mut().unwrap();
                    if versions.get(&key).and_then(Value::as_str) == Some(version.as_str()) {
                        continue;
                    }
                    versions.insert(key, json!(version));
                }
                let directive = if collection == "audit" {
                    self.state["directives"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find(|d| d["id"] == record["id"])
                        .cloned()
                } else {
                    None
                };
                let source = directive.as_ref().unwrap_or(&record);
                let client_request_id = non_null(record["clientRequestId"].clone());
                let client_request_id = client_request_id.or_else(|| {
                    directive
                        .as_ref()
                        .and_then(|d| non_null(d["clientRequestId"].clone()))
                });
                let turn_id = non_null(record["turnId"].clone());
                let turn_id = turn_id.or_else(|| {
                    directive
                        .as_ref()
                        .and_then(|d| non_null(d["turnId"].clone()))
                });
                let mut outcome = json!({
                    "collection": collection,
                    "serverId": record["id"].clone(),
                    "clientRequestId": client_request_id.unwrap_or(Value::Null),
                    "turnId": turn_id.unwrap_or(Value::Null),
                    "kind": record["kind"].clone(),
                });
                if collection == "directive" {
                    outcome["action"] =
                        json!({"operation": source["kind"], "state": source["state"]});
                }
                if collection == "directive" || collection == "audit" {
                    outcome["facts"] = Self::action_facts(source);
                }
                outcome["record"] = record.clone();
                self.record_outcome_value(outcome);
            }
        }
    }

    fn action_facts(record: &Value) -> Value {
        let result = record.get("result");
        let submission = result
            .and_then(|r| r.get("state").or_else(|| r.get("delivery")))
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| {
                match record["state"].as_str().unwrap_or_default() {
                    "pending" => "not_submitted",
                    "denied" => "not_submitted",
                    "executing" => "dispatching",
                    "completed" => "completed",
                    _ => "unknown",
                }
                .to_string()
            });
        json!({
            "submission": submission,
            "commandId": null_filter(result.and_then(|r| r.get("commandId")).cloned().unwrap_or(Value::Null)),
            "sessionId": null_filter(result.and_then(|r| r.get("sessionId")).cloned().unwrap_or(Value::Null)),
            "providerTurnId": null_filter(result.and_then(|r| r.get("result")).and_then(|r| r.get("turnId")).cloned().unwrap_or(Value::Null)),
            "providerTurnCompletion": "unverified",
            "projectAcceptance": "unverified",
        })
    }

    fn record_outcome_value(&mut self, value: Value) -> Value {
        // Redact and bound the whole record exactly like the deployed engine.
        let mut safe = redact(&value);
        let object = safe.as_object_mut().unwrap();
        for (key, item) in object.iter_mut().collect::<Vec<_>>() {
            let replacement = match &*item {
                Value::String(text) if js_len(text) > 4000 => {
                    Value::String(format!("{} [truncated]", js_slice(text, 4000)))
                }
                Value::Array(entries) if key == "result" => {
                    bounded(&Value::Array(entries.clone()), 12_000)
                }
                Value::Object(_) | Value::Array(_) => bounded(item, 16_000),
                other => other.clone(),
            };
            *item = replacement;
        }
        let sequence = self.state["outcomeSequence"].as_i64().unwrap_or(0) + 1;
        self.state["outcomeSequence"] = json!(sequence);
        let mut entry = object.clone();
        entry.insert("outcomeId".into(), json!(uuid_hex()));
        let server_id = value
            .get("serverId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .map(str::to_string);
        entry.insert("serverId".into(), json!(server_id.unwrap_or_else(uuid_hex)));
        let status = value
            .get("status")
            .or_else(|| value.get("record").and_then(|r| r.get("state")))
            .or_else(|| value.get("record").and_then(|r| r.get("outcome")))
            .or_else(|| value.get("code"))
            .or_else(|| value.get("phase"))
            .and_then(Value::as_str)
            .unwrap_or("observed");
        entry.insert("status".into(), json!(status));
        entry.insert("sequence".into(), json!(sequence));
        entry.insert("recordedAt".into(), json!(self.now()));
        let outcomes = self.state["outcomes"].as_array_mut().unwrap();
        outcomes.push(Value::Object(entry.clone()));
        // Cursor gaps are explicit when the retention window has moved.
        if outcomes.len() > OUTCOME_RETENTION {
            let drain = outcomes.len() - OUTCOME_RETENTION;
            outcomes.drain(0..drain);
        }
        Value::Object(entry)
    }

    pub fn diagnostic_value(&mut self, mut value: Value) -> Value {
        let request_collection = value.as_object_mut().unwrap().remove("collection");
        if let Some(object) = value.as_object_mut() {
            object.insert(
                "requestCollection".into(),
                request_collection.unwrap_or(Value::Null),
            );
            object.insert("collection".into(), json!("diagnostic"));
        }
        self.record_outcome_value(value)
    }

    // -----------------------------------------------------------------------
    // Outcomes read (deployed `readOutcomes`).
    // -----------------------------------------------------------------------

    pub fn read_outcomes(&self, input: &Value) -> Result<Value, String> {
        let after = input.get("after").and_then(Value::as_i64).unwrap_or(0);
        let limit = input.get("limit").and_then(Value::as_i64).unwrap_or(20) as usize;
        if after < 0 || limit < 1 || limit > limits().page_size {
            return Err("Invalid outcome cursor or limit".into());
        }
        let collection = input.get("collection").and_then(Value::as_str);
        if let Some(collection) = collection
            && ![
                "directive",
                "automation",
                "approval",
                "audit",
                "diagnostic",
                "query",
                "provider",
            ]
            .contains(&collection)
        {
            return Err("Invalid outcome collection".into());
        }
        let client_request_id = input.get("clientRequestId").and_then(Value::as_str);
        let server_id = input.get("serverId").and_then(Value::as_str);
        let outcomes = self.state["outcomes"].as_array().unwrap();
        let matches: Vec<&Value> = outcomes
            .iter()
            .filter(|entry| {
                entry["sequence"].as_i64().unwrap_or(0) > after
                    && collection
                        .map(|c| entry["collection"].as_str() == Some(c))
                        .unwrap_or(true)
                    && client_request_id
                        .map(|id| entry["clientRequestId"].as_str() == Some(id))
                        .unwrap_or(true)
                    && server_id
                        .map(|id| entry["serverId"].as_str() == Some(id))
                        .unwrap_or(true)
            })
            .collect();
        let mut entries = Vec::new();
        let mut bytes = 0usize;
        for entry in matches.iter().take(limit) {
            let mut item = (*entry).clone();
            if let Some(object) = item.as_object_mut() {
                for key in ["record", "result"] {
                    if let Some(value) = object.get(key).cloned() {
                        object.insert(key.into(), bounded(&value, 12_000));
                    }
                }
            }
            let size = item.to_string().len();
            if !entries.is_empty() && bytes + size > limits().result_bytes - 1000 {
                break;
            }
            bytes += size;
            entries.push(item);
        }
        let first = outcomes
            .first()
            .and_then(|entry| entry["sequence"].as_i64())
            .unwrap_or(1);
        Ok(json!({
            "entries": entries,
            "cursor": entries.last().and_then(|e| e["sequence"].as_i64()).unwrap_or(after),
            "hasMore": matches.len() > entries.len(),
            "retainedFrom": first,
            "truncated": after < first.saturating_sub(1),
        }))
    }

    // -----------------------------------------------------------------------
    // Request deduplication (deployed `duplicateRequest`/`rememberRequest`).
    // -----------------------------------------------------------------------

    fn request_key(&self, collection: &str, request: &Value) -> String {
        // The deployed engine keys staged requests by
        // `JSON.stringify([chatSessionId, collection, id])`. Matching that key
        // byte for byte lets an upgraded desktop recognize requests Electron
        // already staged instead of dispatching a duplicate after the upgrade;
        // a missing session serializes to `null`, exactly as the JSON array does.
        let session = match &self.state["session"]["chatSessionId"] {
            Value::String(_) => self.state["session"]["chatSessionId"].clone(),
            _ => Value::Null,
        };
        let id = request["id"].as_str().unwrap_or_default();
        serde_json::to_string(&json!([session, collection, id])).unwrap_or_default()
    }

    pub fn duplicate_request(&self, collection: &str, request: &Value) -> Option<Value> {
        if request["id"].as_str().map(str::is_empty).unwrap_or(true) {
            return None; // Legacy requests without IDs cannot be retried safely.
        }
        let key = self.request_key(collection, request);
        let previous = self.state["requests"].get(&key)?;
        let hash = fingerprint(request);
        let matches = previous["fingerprint"].as_str() == Some(hash.as_str());
        Some(json!({
            "clientRequestId": request["id"].clone(),
            "serverId": previous["serverId"].clone(),
            "code": if matches { "duplicate_request" } else { "request_id_conflict" },
            "message": if matches { "Original request retained; use outcomes.read for its state." } else { "Request ID was already used with different input." },
        }))
    }

    fn remember_request(&mut self, collection: &str, request: &Value, server_id: &str) {
        if request["id"].as_str().map(str::is_empty).unwrap_or(true) {
            return;
        }
        let key = self.request_key(collection, request);
        self.state["requests"].as_object_mut().unwrap().insert(
            key,
            json!({"fingerprint": fingerprint(request), "serverId": server_id}),
        );
    }

    // -----------------------------------------------------------------------
    // Approvals.
    // -----------------------------------------------------------------------

    fn record_approval(&mut self, record: &Value, decision: &str, target_collection: &str) {
        let binding_hash = record
            .get("binding")
            .and_then(|b| b.get("evidenceHash"))
            .or_else(|| record.get("preview").and_then(|p| p.get("revision")))
            .and_then(Value::as_str)
            .map(str::to_string);
        let status = match decision {
            "approve" | "apply" => "approved",
            "deny" => "denied",
            "dismiss" => "dismissed",
            _ => "observed",
        };
        self.record_outcome_value(json!({
            "collection": "approval",
            "targetCollection": target_collection,
            "serverId": record["id"].clone(),
            "clientRequestId": string_value(record["clientRequestId"].clone()),
            "turnId": record["turnId"].clone(),
            "kind": record["kind"].clone(),
            "status": status,
            "decision": decision,
            "actor": "watch_officer",
            "bindingHash": binding_hash,
        }));
        let _ = self.save();
    }

    /// Bind a review to the exact set shown, including authorization and
    /// target evidence. Never use the changing UI clock as a revision.
    pub fn review_state(&self) -> Value {
        let mut state = self.public_state();
        state["configRevision"] = json!(self.config_revision());
        state["revision"] = json!(fingerprint(&json!([
            self.state["config"],
            self.state["session"],
            self.state["directives"],
            self.state["automations"]
        ])));
        for field in ["directives", "automations"] {
            if let Some(rows) = state[field].as_array_mut() {
                for row in rows {
                    row["generation"] = json!(fingerprint(row));
                }
            }
        }
        state["outcomes"] = self
            .read_outcomes(
                &json!({"after":(self.state["outcomeSequence"].as_i64().unwrap_or(0)-20).max(0)}),
            )
            .unwrap_or_default();
        state["lastMessage"] = self.state["lastMessage"].clone();
        state
    }

    pub fn decide_reviewed(
        &mut self,
        decision: &str,
        ids: &[String],
        revision: &str,
        bulk: bool,
    ) -> Result<(), String> {
        self.decide_reviewed_with_authority(decision, ids, revision, bulk, &|| Ok(()))
    }

    pub fn decide_reviewed_with_authority(
        &mut self,
        decision: &str,
        ids: &[String],
        revision: &str,
        bulk: bool,
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        if self.review_state()["revision"] != revision
            || ids.is_empty()
            || (bulk && ids != self.pending_directives())
            || (!bulk && ids.len() != 1)
        {
            return Err("The reviewed set changed. Refresh before deciding.".into());
        }
        for id in ids {
            self.decide_directive_with_authority(id, decision, authorize)?;
        }
        Ok(())
    }

    pub fn provider_reservation(&self) -> Value {
        self.state["providerTurn"].clone()
    }

    pub fn finish_advisory(
        &mut self,
        text: &str,
        turn: &str,
        cost: Option<f64>,
    ) -> Result<(), String> {
        self.state["lastMessage"] = redact(&json!(js_slice(text, 12000)));
        self.account_cost(cost);
        match parse_envelope(text) {
            EnvelopeParse::Ok(envelope) => {
                for query in envelope.queries {
                    self.run_query(&query, turn);
                }
                for directive in envelope
                    .directives
                    .into_iter()
                    .take(self.config()["maxDirectivesPerTurn"].as_u64().unwrap_or(0) as usize)
                {
                    self.submit_directive(&directive, turn, "commander");
                }
                for draft in envelope.automations {
                    self.propose_automation(&draft, turn);
                }
            }
            EnvelopeParse::Error(message) => {
                self.set_error(Some(&message));
            }
            EnvelopeParse::None => {}
        }
        self.set_provider_turn(None);
        self.set_status("idle");
        self.save()
    }

    /// Decide one staged directive (deployed `decideDirective`).
    pub fn decide_directive(&mut self, id: &str, decision: &str) -> Result<(), String> {
        self.decide_directive_with_authority(id, decision, &|| Ok(()))
    }

    fn decide_directive_with_authority(
        &mut self,
        id: &str,
        decision: &str,
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        if !["approve", "deny"].contains(&decision) {
            return Err("Invalid directive decision".into());
        }
        let index = self.state["directives"]
            .as_array()
            .unwrap()
            .iter()
            .position(|d| d["id"].as_str() == Some(id))
            .ok_or_else(|| "Directive not found or already resolved".to_string())?;
        if self.state["directives"][index]["state"].as_str() != Some("pending") {
            return Err("Directive not found or already resolved".into());
        }
        self.apply_decision(index, decision, authorize)
    }

    /// Decide every staged directive (deployed `decideAllDirectives`), against
    /// a snapshot of the pending set so new arrivals do not race the decision.
    pub fn decide_all_directives(&mut self, decision: &str) -> Result<(), String> {
        if !["approve", "deny"].contains(&decision) {
            return Err("Invalid directive decision".into());
        }
        let pending: Vec<String> = self.pending_directives();
        for id in pending {
            let _ = self.decide_directive(&id, decision);
        }
        Ok(())
    }

    fn authorization_scope(&self) -> Value {
        let mut scope = json!({
            "mode": self.state["config"]["authority"].clone(),
            "commander": self.state["session"]["chatSessionId"].clone(),
        });
        if let Some(objective) = self.state["config"]["objective"]
            .as_str()
            .filter(|objective| !objective.is_empty())
        {
            scope["objectiveHash"] = json!(fingerprint(&json!(objective)));
        }
        scope
    }

    fn capture_evidence(&self, record: &Value) -> Result<Value, String> {
        let (operation, input) = Self::operation_request(record, "action")?;
        let executor = self.executor.as_ref().ok_or_else(|| {
            "No live target evidence is wired; fresh review is required".to_string()
        })?;
        let evidence = executor.capture_evidence(
            &operation,
            &input,
            &record["preconditions"],
            &self.authorization_scope(),
        )?;
        if !evidence.is_object() {
            return Err("Target evidence must be an object".into());
        }
        Ok(evidence)
    }

    /// Re-validate the exact request and current target evidence before any
    /// side effect (deployed `bindings.assert`). Both approval and autonomous
    /// dispatch route through this check.
    fn assert_binding(&self, record: &Value) -> Result<(), String> {
        let binding = record
            .get("binding")
            .ok_or("Approval has no reviewed identity binding; propose the action again")?;
        if binding.get("version").and_then(Value::as_i64) != Some(1) {
            return Err(
                "Approval has no reviewed identity binding; propose the action again".into(),
            );
        }
        let (operation, input) = Self::operation_request(record, "action")
            .map_err(|error| format!("Reviewed action parameters or binding changed: {error}"))?;
        let expected_request = fingerprint(&json!({
            "operation": operation,
            "input": input,
            "preconditions": record["preconditions"],
        }));
        let expected_evidence = binding.get("evidence").cloned().unwrap_or(Value::Null);
        let expected_evidence_hash = fingerprint(&expected_evidence);
        if binding.get("requestHash").and_then(Value::as_str) != Some(expected_request.as_str())
            || binding.get("evidenceHash").and_then(Value::as_str)
                != Some(expected_evidence_hash.as_str())
        {
            return Err("Reviewed action parameters or binding changed".into());
        }
        let current = self
            .capture_evidence(record)
            .map_err(|error| format!("Approval evidence changed: {error}"))?;
        if fingerprint(&current) != expected_evidence_hash {
            return Err(
                "Approval evidence changed: target incarnation, control, revision, stage, or authorization scope requires fresh review"
                    .into(),
            );
        }
        Ok(())
    }

    fn apply_decision(
        &mut self,
        index: usize,
        decision: &str,
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        authorize()?;
        let record = self.state["directives"][index].clone();
        if decision == "approve" {
            // The binding is the reviewed identity; revalidate it against the
            // exact current request before recording or dispatching anything.
            self.assert_binding(&record)?;
        }
        self.record_approval(&record, decision, "directive");
        if decision == "deny" {
            self.state["directives"][index]["state"] = json!("denied");
            self.state["directives"][index]["resolvedAt"] = json!(self.now());
            self.audit_log_push(&record, "denied", None, None);
        } else {
            self.state["directives"][index]["state"] = json!("executing");
            self.state["directives"][index]["approvedAt"] = json!(self.now());
            // Durable intent is a precondition for a side effect: if the approval
            // cannot be persisted, a crash could replay or lose it, so do not dispatch.
            if let Err(error) = self.save() {
                let directive = self.state["directives"][index].as_object_mut().unwrap();
                directive.insert("state".into(), json!("pending"));
                directive.remove("approvedAt");
                directive.insert(
                    "error".into(),
                    json!(format!(
                        "Approval could not be persisted before dispatch: {error}"
                    )),
                );
                return Err(format!(
                    "Approval could not be persisted before dispatch: {error}"
                ));
            }
            match self.run_directive(&record, authorize) {
                Ok(result) => {
                    let state = Self::result_state(&result);
                    self.state["directives"][index]["state"] = json!(state);
                    self.state["directives"][index]["result"] = redact(&result);
                    self.state["directives"][index]["resolvedAt"] = json!(self.now());
                    let result = self.state["directives"][index]["result"].clone();
                    self.audit_log_push(&record, state, Some(&result), None);
                }
                Err(failure) => {
                    let state = if failure.uncertain {
                        "uncertain"
                    } else {
                        "failed"
                    };
                    if let (Some(command_id), Some(session_id)) =
                        (&failure.command_id, &failure.session_id)
                    {
                        self.state["directives"][index]["result"] = json!({
                            "commandId": command_id,
                            "sessionId": session_id,
                            "delivery": "uncertain",
                            "taskCompletion": "unverified",
                        });
                    }
                    self.state["directives"][index]["state"] = json!(state);
                    self.state["directives"][index]["error"] = json!(failure.message);
                    self.state["directives"][index]["resolvedAt"] = json!(self.now());
                    let result = self.state["directives"][index]["result"].clone();
                    self.audit_log_push(
                        &record,
                        state,
                        non_null(result).as_ref(),
                        Some(&failure.message),
                    );
                }
            }
        }
        let pending = self.state["directives"]
            .as_array()
            .unwrap()
            .iter()
            .any(|d| d["state"].as_str() == Some("pending"));
        self.state["status"] = json!(if pending { "awaiting_approval" } else { "idle" });
        self.save()?;
        Ok(())
    }

    fn audit_log_push(
        &mut self,
        record: &Value,
        outcome: &str,
        result: Option<&Value>,
        error: Option<&str>,
    ) {
        let mut entry = json!({
            "id": record["id"].clone(),
            "kind": record["kind"].clone(),
            "summary": record["summary"].clone(),
            "outcome": outcome,
            "at": self.now(),
            "trigger": "user",
        });
        // Label the row with the reviewed operation so denials (which carry
        // no result payload) stay attributable in the audit trail.
        let operation = match Self::operation_request(record, "action") {
            Ok((operation, _)) => operation,
            Err(_) => record
                .get("operation")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
        };
        entry["operation"] = json!(operation);
        if let Some(result) = result.filter(|v| !v.is_null()) {
            entry["result"] = result.clone();
        }
        if let Some(error) = error {
            entry["error"] = json!(error);
        }
        let audit = self.state["auditLog"].as_array_mut().unwrap();
        audit.insert(0, entry);
        if audit.len() > AUDIT_LIMIT {
            audit.truncate(AUDIT_LIMIT);
        }
    }

    fn result_state(result: &Value) -> &'static str {
        if result.get("state").and_then(Value::as_str) == Some("failed") {
            return "failed";
        }
        if ["accepted", "dispatching", "unknown"].contains(
            &result
                .get("state")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        ) {
            return "uncertain";
        }
        "completed"
    }

    fn run_directive(
        &self,
        record: &Value,
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> Result<Value, DirectiveFailure> {
        if let Some(error) = record["validationError"].as_str() {
            return Err(DirectiveFailure::new(error));
        }
        self.assert_binding(record).map_err(DirectiveFailure::new)?;
        let executor = self
            .executor
            .as_ref()
            .ok_or_else(|| DirectiveFailure::new("No directive executor is wired"))?;
        let (operation, input) =
            Self::operation_request(record, "action").map_err(DirectiveFailure::new)?;
        executor.execute_reviewed(
            &operation,
            &input,
            &record["preconditions"],
            &record["binding"]["evidence"],
            authorize,
        )
    }

    /// Normalize a directive/query request into `{ operation, input }`
    /// (deployed `operationRequest`).
    pub fn operation_request(
        record: &Value,
        classification: &str,
    ) -> Result<(String, Value), String> {
        let kind = record
            .get("kind")
            .or_else(|| record.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if kind == "agentc2.query" || kind == "agentc2.action" {
            if kind != format!("agentc2.{classification}") {
                return Err(format!(
                    "Use agentc2.{classification} in this envelope collection"
                ));
            }
            let params = record.get("params").ok_or_else(|| {
                "Malformed operation request; expected { operation, input }".to_string()
            })?;
            if !is_object(params)
                || params
                    .as_object()
                    .unwrap()
                    .keys()
                    .any(|key| !["operation", "input"].contains(&key.as_str()))
                || params.get("operation").and_then(Value::as_str).is_none()
            {
                return Err("Malformed operation request; expected { operation, input }".into());
            }
            return Ok((
                params["operation"].as_str().unwrap().to_string(),
                params.get("input").cloned().unwrap_or(Value::Null),
            ));
        }
        Ok((
            kind.to_string(),
            record.get("params").cloned().unwrap_or(json!({})),
        ))
    }

    // -----------------------------------------------------------------------
    // Directive staging (deployed directive handling inside the turn loop).
    // -----------------------------------------------------------------------

    /// Validate one directive against the operations registry and persist a
    /// binding summary; sets `validationError`/`validationCode` on failure.
    pub fn bind_directive(&mut self, record: &mut Value) {
        let classification = "action";
        if let Err(error) = validate_preconditions(&record["preconditions"]) {
            record["validationError"] = json!(error);
            record["validationCode"] = json!("invalid_directive");
            return;
        }
        let request = match Self::operation_request(record, classification) {
            Ok(request) => request,
            Err(error) => {
                record["validationError"] = json!(error);
                record["validationCode"] = json!("invalid_directive");
                return;
            }
        };
        let (operation, input) = request;
        let entry = match self
            .operations
            .iter()
            .find(|spec| spec.operation == operation)
        {
            Some(entry) => entry,
            None => {
                record["validationError"] = json!("Unknown operation");
                record["validationCode"] = json!("unknown_operation");
                return;
            }
        };
        if entry.classification != classification {
            record["validationError"] =
                json!(format!("Operation {operation} is not an {classification}"));
            record["validationCode"] = json!("invalid_directive");
            return;
        }
        if !entry.available {
            record["validationError"] = json!(
                entry
                    .unavailable_reason
                    .unwrap_or("Operation is unavailable")
            );
            record["validationCode"] = json!("unsupported_operation");
            return;
        }
        record["canonicalOperation"] = json!(operation);
        record["reviewRequired"] =
            json!(entry.review_required || PERMANENT_OPERATIONS.contains(&operation.as_str()));
        let request_hash = fingerprint(&json!({
            "operation": operation.clone(),
            "input": input.clone(),
            "preconditions": record["preconditions"].clone(),
        }));
        // A read-only engine can retain a directive for restart testing, but
        // its null evidence can never authorize dispatch. Live executors must
        // capture current target and authorization evidence at bind time.
        let evidence = if self.executor.is_some() {
            match self.capture_evidence(record) {
                Ok(evidence) => evidence,
                Err(error) => {
                    record["validationError"] = json!(error);
                    record["validationCode"] = json!("invalid_directive");
                    return;
                }
            }
        } else {
            Value::Null
        };
        record["binding"] = json!({
            "version": 1,
            "requestHash": request_hash,
            "evidence": evidence.clone(),
            "evidenceHash": fingerprint(&evidence),
            "operation": operation,
            "scope": record["preconditions"].clone(),
        });
        // Bounded, redacted view of what was reviewed, written at bind time
        // so the approval card can show the reviewed scope without exposing
        // credentials or an unbounded payload.
        record["reviewedScope"] = json!(reviewed_scope_summary(&record["preconditions"]));
    }

    /// Stage or execute one envelope directive (deployed directive handling).
    /// Returns the per-directive action result for the turn's outcome page.
    pub fn submit_directive(&mut self, directive: &Value, turn_id: &str, source: &str) -> Value {
        if let Some(duplicate) = self.duplicate_request("directive", directive) {
            let mut entry = duplicate;
            entry["turnId"] = json!(turn_id);
            return self.diagnostic_value(entry);
        }
        let mut record = json!({
            "id": uuid_hex(),
            "turnId": turn_id,
            "clientRequestId": string_value(directive["id"].clone()),
            "kind": non_null(directive["kind"].clone()).or_else(|| non_null(directive["type"].clone())),
            "summary": js_slice(directive["summary"].as_str().or_else(|| directive["kind"].as_str()).unwrap_or_default(), 150),
            "rationale": js_slice(directive["rationale"].as_str().unwrap_or("Commander directive"), 2000),
            "preconditions": object_or(&directive["preconditions"], json!({})),
            "params": object_or(&directive["params"], json!({})),
            "state": "pending",
            "trigger": source,
            "createdAt": self.now(),
            "resolvedAt": null,
        });
        self.bind_directive(&mut record);
        self.remember_request("directive", directive, record["id"].as_str().unwrap());
        if record["validationError"].is_string() {
            let code = record["validationCode"]
                .as_str()
                .unwrap_or("invalid_directive")
                .to_string();
            let message = record["validationError"].as_str().unwrap().to_string();
            let server_id = record["id"].as_str().unwrap().to_string();
            let client = string_value(record["clientRequestId"].clone());
            return self.diagnostic_value(json!({"code": code, "serverId": server_id, "clientRequestId": client, "message": message, "turnId": turn_id}));
        }
        let permanent = PERMANENT_OPERATIONS
            .contains(&record["canonicalOperation"].as_str().unwrap_or_default());
        let autonomous = self.state["config"]["authority"].as_str() == Some("autonomous");
        if autonomous && !record["reviewRequired"].as_bool().unwrap_or(true) && !permanent {
            let active = self.state["directives"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|d| d["turnId"].as_str() == Some(turn_id))
                .count();
            let limit = self.state["config"]["maxDirectivesPerTurn"]
                .as_i64()
                .unwrap_or(5);
            if (active as i64) >= limit {
                record["state"] = json!("pending");
                record["error"] = json!(format!(
                    "Directive limit ({limit}) reached for this turn; requires manual approval"
                ));
                self.state["directives"]
                    .as_array_mut()
                    .unwrap()
                    .insert(0, record.clone());
                return json!({"id": record["id"].clone(), "status": "pending"});
            }
            record["state"] = json!("executing");
            self.state["directives"]
                .as_array_mut()
                .unwrap()
                .insert(0, record.clone());
            // Durable intent is a precondition for a side effect: without it a
            // crash could replay or lose this autonomous dispatch, so do not run
            // it and fall back to staging for review.
            if let Err(error) = self.save() {
                let directive = self.state["directives"][0].as_object_mut().unwrap();
                directive.insert("state".into(), json!("pending"));
                directive.insert(
                    "error".into(),
                    json!(format!(
                        "Autonomous dispatch could not be persisted: {error}"
                    )),
                );
                return json!({
                    "id": record["id"].clone(),
                    "status": "pending",
                    "error": format!("Autonomous dispatch could not be persisted: {error}"),
                });
            }
            let result = match self.run_directive(&record, &|| Ok(())) {
                Ok(result) => {
                    let state = Self::result_state(&result);
                    record["state"] = json!(state);
                    record["result"] = redact(&result);
                    record["resolvedAt"] = json!(self.now());
                    self.audit_log_push(&record, state, Some(&record["result"].clone()), None);
                    json!({"id": record["id"].clone(), "status": state, "result": record["result"].clone()})
                }
                Err(failure) => {
                    let state = if failure.uncertain {
                        "uncertain"
                    } else {
                        "failed"
                    };
                    record["state"] = json!(state);
                    record["error"] = json!(failure.message);
                    record["resolvedAt"] = json!(self.now());
                    self.audit_log_push(&record, state, None, Some(&failure.message));
                    json!({"id": record["id"].clone(), "status": state, "error": failure.message})
                }
            };
            self.state["directives"][0] = record;
            let _ = self.save();
            return result;
        }
        // Gated C2 (or review-required): stage for Watch Officer review.
        self.state["directives"]
            .as_array_mut()
            .unwrap()
            .insert(0, record.clone());
        json!({"id": record["id"].clone(), "status": "pending"})
    }

    // -----------------------------------------------------------------------
    // Queries (bounded multi-hop continuation).
    // -----------------------------------------------------------------------

    /// Record a query's `running` row before dispatch, then complete it with
    /// a result or a correlated diagnostic (deployed query loop).
    pub fn run_query(&mut self, query: &Value, turn_id: &str) -> Value {
        let correlation = json!({
            "serverId": uuid_hex(),
            "clientRequestId": string_value(query["id"].clone()),
            "kind": non_null(query["kind"].clone()).or_else(|| non_null(query["type"].clone())),
            "turnId": turn_id,
        });
        let mut running = correlation.clone();
        running["collection"] = json!("query");
        running["status"] = json!("running");
        self.record_outcome_value(running);
        let _ = self.save();
        let result = match Self::operation_request(query, "query") {
            Ok((operation, input)) => match self
                .operations
                .iter()
                .find(|spec| spec.operation == operation)
            {
                Some(spec) if spec.classification == "query" && spec.available => {
                    self.executor.as_ref().ok_or_else(||format!("Query {operation} has no wired executor in this build; no live fleet evidence"))
                        .and_then(|executor|executor.query(&operation,&input))
                }
                Some(spec) => Err(spec
                    .unavailable_reason
                    .unwrap_or("Operation is unavailable")
                    .to_string()),
                None => Err("Unknown operation".into()),
            },
            Err(error) => Err(error),
        };
        match result {
            Ok(result) => {
                let mut outcome = correlation;
                outcome["collection"] = json!("query");
                outcome["status"] = json!("ok");
                outcome["result"] = bounded(&result, 12_000);
                self.record_outcome_value(outcome)
            }
            Err(error) => {
                let mut diagnostic = correlation;
                diagnostic["collection"] = json!("queries");
                diagnostic["code"] = json!("query_error");
                diagnostic["status"] = json!("failed");
                diagnostic["error"] = json!(error);
                self.diagnostic_value(diagnostic)
            }
        }
    }

    // -----------------------------------------------------------------------
    // Automations.
    // -----------------------------------------------------------------------

    /// Propose an automation draft: validate + preview through the persistence
    /// adapter, then persist the draft (deployed automation proposal loop).
    pub fn propose_automation(&mut self, automation: &Value, turn_id: &str) -> Value {
        if let Some(duplicate) = self.duplicate_request("automation", automation) {
            let mut entry = duplicate;
            entry["turnId"] = json!(turn_id);
            return self.diagnostic_value(entry);
        }
        let kind = automation["kind"].as_str().unwrap_or_default().to_string();
        let payload = automation.get("payload").cloned().unwrap_or(Value::Null);
        let client = string_value(automation["id"].clone());
        let invalid = |message: String| -> Value {
            json!({"code": "invalid_automation", "clientRequestId": client, "message": message, "turnId": turn_id})
        };
        if !AUTOMATION_KINDS.contains(&kind.as_str()) {
            return self.diagnostic_value(invalid(format!("Unsupported automation kind: {kind}")));
        }
        let adapter = match &self.automations {
            Some(adapter) => adapter.clone(),
            None => return self.diagnostic_value(invalid("No automation adapter is wired".into())),
        };
        let validated = match adapter.validate(&kind, &payload) {
            Ok(validated) => validated,
            Err(error) => return self.diagnostic_value(invalid(error)),
        };
        // Re-validate the normalized payload; a changed configuration during
        // preview invalidates the draft (deployed preview guard).
        if let Ok(again) = adapter.validate(&kind, &validated["payload"])
            && again["baseRevision"] != validated["baseRevision"]
        {
            return self.diagnostic_value(invalid(
                "Automation configuration changed during preview".into(),
            ));
        }
        let preview_revision = fingerprint(&json!({
            "kind": kind,
            "payload": validated["payload"],
            "before": validated["before"],
            "after": validated["artifact"],
            "baseRevision": validated["baseRevision"],
            "enrollment": null,
        }));
        let preview = json!({
            "kind": kind,
            "payload": validated["payload"].clone(),
            "before": validated["before"].clone(),
            "after": validated["artifact"].clone(),
            "baseRevision": validated["baseRevision"].clone(),
            "enrollment": null,
            "revision": preview_revision,
            "reviewRequired": true,
        });
        let title = automation["title"].as_str().and_then(|t| {
            if !t.trim().is_empty() && js_len(t) <= 150 {
                Some(t.trim().to_string())
            } else {
                None
            }
        });
        let rationale = automation["rationale"].as_str().and_then(|t| {
            if !t.trim().is_empty() && js_len(t) <= 2000 {
                Some(t.trim().to_string())
            } else {
                None
            }
        });
        let title = match title {
            Some(title) => title,
            None => return self.diagnostic_value(invalid("Invalid title".into())),
        };
        let rationale = match rationale {
            Some(rationale) => rationale,
            None => return self.diagnostic_value(invalid("Invalid rationale".into())),
        };
        let record = json!({
            "id": uuid_hex(),
            "clientRequestId": client,
            "turnId": turn_id,
            "kind": kind,
            "title": title,
            "rationale": rationale,
            "evidence": automation["evidence"].as_array().map(|items| items.iter().filter_map(|item| item.as_str()).take(10).map(str::to_string).collect::<Vec<String>>()).unwrap_or_default(),
            "payload": validated["payload"].clone(),
            "preview": preview,
            "state": "proposed",
            "createdAt": self.now(),
            "appliedAt": null,
        });
        self.state["automations"]
            .as_array_mut()
            .unwrap()
            .insert(0, record.clone());
        self.remember_request("automation", automation, record["id"].as_str().unwrap());
        let _ = self.save();
        json!({"id": record["id"].clone(), "clientRequestId": record["clientRequestId"].clone(), "status": "proposed"})
    }

    /// Apply a reviewed draft: repeat validation, reject changed configuration
    /// or stale previews, persist, then read back (deployed `apply`).
    pub fn apply_automation(&mut self, id: &str) -> Result<(), String> {
        let index = self.state["automations"]
            .as_array()
            .unwrap()
            .iter()
            .position(|auto| auto["id"].as_str() == Some(id))
            .ok_or_else(|| "Automation proposal not found or already resolved".to_string())?;
        if self.state["automations"][index]["state"].as_str() != Some("proposed") {
            return Err("Automation proposal not found or already resolved".into());
        }
        let record = self.state["automations"][index].clone();
        let kind = record["kind"].as_str().unwrap_or_default().to_string();
        let payload = record["payload"].clone();
        let adapter = self
            .automations
            .as_ref()
            .ok_or_else(|| "No automation adapter is wired".to_string())?
            .clone();
        if record["preview"].is_null() {
            return Err(
                "This draft predates revision-bound previews; propose it again before applying"
                    .into(),
            );
        }
        let current = adapter
            .validate(&kind, &payload)
            .map_err(|e| e.to_string())?;
        let reviewed_revision = record["preview"]["revision"].as_str().unwrap_or_default();
        let current_revision = fingerprint(&json!({
            "kind": kind,
            "payload": current["payload"],
            "before": current["before"],
            "after": current["artifact"],
            "baseRevision": current["baseRevision"],
            "enrollment": null,
        }));
        if reviewed_revision != current_revision
            || current["baseRevision"] != record["preview"]["baseRevision"]
        {
            return Err(
                "Automation configuration changed since preview; propose and review a fresh draft"
                    .into(),
            );
        }
        self.state["automations"][index]["state"] = json!("applying");
        // Durable intent is a precondition for a side effect: without it a crash
        // could replay or lose this automation change, so do not apply.
        if let Err(error) = self.save() {
            let automation = self.state["automations"][index].as_object_mut().unwrap();
            automation.insert("state".into(), json!("proposed"));
            automation.insert(
                "error".into(),
                json!(format!(
                    "Automation could not be persisted before apply: {error}"
                )),
            );
            return Err(format!(
                "Automation could not be persisted before apply: {error}"
            ));
        }
        let apply = if kind == "centcom_trigger" && adapter.applies_commander_triggers() {
            let previous = self.state["config"]["triggers"].clone();
            self.state["config"]["triggers"] = current["artifact"].clone();
            self.save().map(|_| Value::Null).inspect_err(|_| {
                self.state["config"]["triggers"] = previous;
            })
        } else {
            adapter.apply(&kind, &payload)
        };
        let outcome = apply.and_then(|_| {
            adapter.readback(&kind, &payload).map(|readback| {
                let reviewed = fingerprint(&record["preview"]["after"]);
                let matches = readback
                    .as_ref()
                    .map(|artifact| fingerprint(artifact) == reviewed)
                    .unwrap_or(false);
                if !matches {
                    return Err(
                        "Saved automation readback does not match the reviewed artifact"
                            .to_string(),
                    );
                }
                Ok(readback)
            })
        });
        match outcome {
            Ok(readback) => {
                self.state["automations"][index]["state"] = json!("applied");
                self.state["automations"][index]["appliedAt"] = json!(self.now());
                self.state["automations"][index]["result"] = json!({"artifact": readback});
                if let Some(object) = self.state["automations"][index].as_object_mut() {
                    object.remove("error");
                }
                self.save()?;
                Ok(())
            }
            Err(error) => {
                self.state["automations"][index]["state"] = json!("uncertain");
                self.state["automations"][index]["error"] = json!(error);
                let _ = self.save();
                Err(error)
            }
        }
    }

    /// Decide an automation draft (deployed `applyAutomation`).
    pub fn decide_automation(&mut self, id: &str, decision: &str) -> Result<(), String> {
        if !["apply", "dismiss"].contains(&decision) {
            return Err("Invalid automation decision".into());
        }
        let index = self.state["automations"]
            .as_array()
            .unwrap()
            .iter()
            .position(|auto| auto["id"].as_str() == Some(id))
            .ok_or_else(|| "Automation proposal not found or already resolved".to_string())?;
        if self.state["automations"][index]["state"].as_str() != Some("proposed") {
            return Err("Automation proposal not found or already resolved".into());
        }
        let record = self.state["automations"][index].clone();
        self.record_approval(&record, decision, "automation");
        if decision == "dismiss" {
            self.state["automations"][index]["state"] = json!("dismissed");
            return self.save();
        }
        match self.apply_automation(id) {
            Ok(()) => self.save(),
            Err(error) => {
                if let Some(auto) = self.state["automations"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|auto| auto["id"].as_str() == Some(id))
                {
                    auto["error"] = json!(error);
                }
                self.save()?;
                Err(error)
            }
        }
    }

    /// Read-only investigation of a draft's saved artifact (deployed `read`).
    pub fn read_automation(&self, id: &str) -> Result<Value, String> {
        let record = self.state["automations"]
            .as_array()
            .unwrap()
            .iter()
            .find(|auto| auto["id"].as_str() == Some(id))
            .cloned()
            .ok_or_else(|| "Unknown automation draft".to_string())?;
        let kind = record["kind"].as_str().unwrap_or_default();
        if !AUTOMATION_KINDS.contains(&kind) {
            return Err("Unknown automation draft".into());
        }
        let adapter = self
            .automations
            .as_ref()
            .ok_or_else(|| "No automation adapter is wired".to_string())?;
        let artifact = adapter
            .readback(kind, &record["payload"])
            .map_err(|e| e.to_string())?;
        let matches = artifact
            .as_ref()
            .map(|saved| fingerprint(saved) == fingerprint(&record["preview"]["after"]))
            .unwrap_or(false);
        Ok(json!({
            "id": record["id"].clone(),
            "state": record["state"].clone(),
            "artifact": artifact.clone().unwrap_or(Value::Null),
            "revision": artifact.as_ref().map(fingerprint),
            "matchesDraft": matches,
        }))
    }

    // -----------------------------------------------------------------------
    // Coordination (mission) records (deployed `createMissions`).
    // -----------------------------------------------------------------------

    /// Validate and persist a coordination plan (deployed `mission.update`).
    pub fn update_coordination(&mut self, input: &Value) -> Result<Value, String> {
        let id = text_field(input.get("id").unwrap_or(&Value::Null), 200, "mission id")?;
        let expected_revision = input
            .get("expectedRevision")
            .cloned()
            .unwrap_or(Value::Null);
        let plan = input
            .get("plan")
            .cloned()
            .ok_or_else(|| "Mission plan is required".to_string())?;
        if json_bytes(&plan) > limits().coordination_plan_bytes {
            return Err("Mission plan exceeds 24,000 bytes; split independent missions".into());
        }
        let previous = self.state["coordination"]
            .as_array()
            .unwrap()
            .iter()
            .find(|record| record["id"].as_str() == Some(id.as_str()))
            .cloned();
        let previous_revision = previous.as_ref().and_then(|r| optional_str(&r["revision"]));
        let expected = match &expected_revision {
            Value::Null => None,
            other => other.as_str().map(str::to_string),
        };
        if previous_revision != expected {
            return Err("Mission revision changed; inspect and propose again".into());
        }
        if previous.is_none()
            && self.state["coordination"].as_array().unwrap().len() >= limits().coordination_records
        {
            return Err("At most 100 coordination records can be retained".into());
        }
        validate_mission_plan(&plan)?;
        let plan_obj = plan.as_object().unwrap();
        let unique_by = |section: &str, key: &str| -> Result<(), String> {
            let mut seen = BTreeSet::new();
            for item in plan_obj[section].as_array().unwrap() {
                let value = item[key].as_str().unwrap_or_default().to_string();
                if !seen.insert(value) {
                    return Err(format!("Duplicate mission {key}"));
                }
            }
            Ok(())
        };
        unique_by("links", "key")?;
        unique_by("owners", "sessionKey")?;
        unique_by("dependencies", "linkKey")?;
        for section in ["acceptanceCriteria", "blockers", "nextActions"] {
            unique_by(section, "id")?;
        }
        let links: BTreeSet<String> = plan_obj["links"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|link| optional_str(&link["key"]))
            .collect();
        let check_links = |keys: Vec<String>| -> Result<(), String> {
            for key in keys {
                if !links.contains(&key) {
                    return Err(format!("Unknown mission link: {key}"));
                }
            }
            Ok(())
        };
        for section in ["owners", "acceptanceCriteria", "blockers", "nextActions"] {
            for item in plan_obj[section].as_array().unwrap() {
                let keys: Vec<String> = item["linkKeys"]
                    .as_array()
                    .unwrap_or(empty_array())
                    .iter()
                    .filter_map(optional_str)
                    .collect();
                check_links(keys)?;
            }
        }
        for dependency in plan_obj["dependencies"].as_array().unwrap() {
            let mut keys = vec![optional_str(&dependency["linkKey"]).unwrap_or_default()];
            keys.extend(
                dependency["requires"]
                    .as_array()
                    .unwrap_or(empty_array())
                    .iter()
                    .filter_map(optional_str),
            );
            check_links(keys)?;
        }
        // Cyclic dependency detection.
        let edges: BTreeMap<String, Vec<String>> = plan_obj["dependencies"]
            .as_array()
            .unwrap()
            .iter()
            .map(|dependency| {
                (
                    optional_str(&dependency["linkKey"]).unwrap_or_default(),
                    dependency["requires"]
                        .as_array()
                        .unwrap_or(empty_array())
                        .iter()
                        .filter_map(optional_str)
                        .collect(),
                )
            })
            .collect();
        fn visit(
            key: &str,
            edges: &BTreeMap<String, Vec<String>>,
            visited: &mut BTreeSet<String>,
            visiting: &mut BTreeSet<String>,
        ) -> Result<(), String> {
            if visiting.contains(key) {
                return Err("Mission dependencies contain a cycle".into());
            }
            if visited.contains(key) {
                return Ok(());
            }
            visiting.insert(key.to_string());
            for child in edges.get(key).into_iter().flatten() {
                visit(child, edges, visited, visiting)?;
            }
            visiting.remove(key);
            visited.insert(key.to_string());
            Ok(())
        }
        let mut visited: BTreeSet<String> = BTreeSet::new();
        let mut visiting: BTreeSet<String> = BTreeSet::new();
        for key in &links {
            visit(key, &edges, &mut visited, &mut visiting)?;
        }
        // Evidence citations.
        let mut evidence_ids: BTreeSet<String> = BTreeSet::new();
        for section in ["dependencies", "acceptanceCriteria"] {
            for item in plan_obj[section].as_array().unwrap() {
                if item["status"].as_str() == Some("claimed_satisfied") {
                    let citations = item["evidenceOutcomeIds"]
                        .as_array()
                        .unwrap_or(empty_array());
                    if citations.is_empty() {
                        return Err("Claimed satisfaction requires cited outcomes; citations do not independently verify acceptance".into());
                    }
                }
                for outcome_id in item["evidenceOutcomeIds"]
                    .as_array()
                    .unwrap_or(empty_array())
                {
                    if let Some(id) = outcome_id.as_str() {
                        evidence_ids.insert(id.to_string());
                    }
                }
            }
        }
        if evidence_ids.len() > limits().coordination_evidence {
            return Err("At most 50 distinct outcome citations per mission".into());
        }
        let outcomes = self.state["outcomes"].as_array().unwrap();
        let evidence: Vec<Value> = evidence_ids
            .iter()
            .map(|outcome_id| {
                let row = outcomes
                    .iter()
                    .find(|entry| entry["outcomeId"].as_str() == Some(outcome_id.as_str()))
                    .ok_or_else(|| "Cited outcome is unavailable or expired; inspect fresh evidence".to_string())?;
                Ok(redact(&json!({
                    "id": outcome_id,
                    "outcomeId": outcome_id,
                    "serverId": row["serverId"].clone(),
                    "clientRequestId": string_value(row["clientRequestId"].clone()),
                    "collection": row["collection"].clone(),
                    "status": row["status"].clone(),
                    "recordedAt": row["recordedAt"].clone(),
                    "facts": non_null(row["facts"].clone()),
                    "artifact": if row["result"].get("path").is_some() && row["result"].get("revision").is_some() {
                        json!({"path": row["result"]["path"].clone(), "revision": row["result"]["revision"].clone(), "truncated": row["result"]["truncated"].as_bool().unwrap_or(false)})
                    } else { Value::Null },
                    "interpretation": "Observed source receipt only; relevance and project acceptance are unverified.",
                })))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let content = json!({"plan": redact(&plan), "evidence": evidence});
        if json_bytes(&content) > limits().coordination_record_bytes {
            return Err(
                "Mission and cited evidence exceed 64,000 bytes; narrow the citations".into(),
            );
        }
        let created_at = previous
            .as_ref()
            .and_then(|r| r["createdAt"].as_i64())
            .unwrap_or_else(|| self.now());
        let record = json!({
            "id": id,
            "plan": content["plan"].clone(),
            "evidence": content["evidence"].clone(),
            "revision": fingerprint(&content),
            "createdAt": created_at,
            "updatedAt": self.now(),
        });
        let coordination = self.state["coordination"].as_array_mut().unwrap();
        coordination.retain(|item| item["id"].as_str() != Some(id.as_str()));
        coordination.push(record.clone());
        self.save()?;
        Ok(Self::coordination_summary(&record))
    }

    fn coordination_summary(record: &Value) -> Value {
        let mut counts = serde_json::Map::new();
        for key in [
            "links",
            "owners",
            "dependencies",
            "acceptanceCriteria",
            "blockers",
            "nextActions",
        ] {
            counts.insert(
                key.to_string(),
                json!(record["plan"][key].as_array().map(|a| a.len()).unwrap_or(0)),
            );
        }
        for key in ["evidence", "jobs", "artifacts"] {
            counts.insert(key.to_string(), json!(0));
        }
        json!({
            "id": format!("coordination:{}", record["id"].as_str().unwrap_or_default()),
            "kind": "coordination",
            "title": record["plan"]["title"].clone(),
            "state": "planned",
            "revision": record["revision"].clone(),
            "sourceUpdatedAt": record["updatedAt"].clone(),
            "projectAcceptance": "unverified",
            "source": "Reviewed CENTCOM coordination record. Content is commander-supplied; claims and citations do not verify project acceptance.",
            "counts": counts,
        })
    }

    /// `missions.read` page over coordination records (deployed `read`).
    pub fn read_coordination(&self, input: &Value) -> Result<Value, String> {
        let after = input
            .get("after")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let limit = input.get("limit").and_then(Value::as_i64).unwrap_or(20) as usize;
        if !(1..=50).contains(&limit) {
            return Err("Invalid mission page cursor or limit".into());
        }
        let session_key = input.get("sessionKey").and_then(Value::as_str);
        let coordination = self.state["coordination"].as_array().unwrap();
        let mut entries: Vec<Value> = coordination
            .iter()
            .map(Self::coordination_summary)
            .filter(|record| match session_key {
                None => true,
                Some(key) => coordination.iter().any(|stored| {
                    format!("coordination:{}", stored["id"].as_str().unwrap_or_default())
                        == record["id"].as_str().unwrap_or_default()
                        && stored["plan"]["owners"]
                            .as_array()
                            .unwrap_or(empty_array())
                            .iter()
                            .any(|owner| owner["sessionKey"].as_str() == Some(key))
                }),
            })
            .filter(|record| record["id"].as_str().unwrap_or_default() > after.as_str())
            .collect();
        entries.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        let mut page_entries = Vec::new();
        let mut bytes = 0usize;
        let mut consumed = 0usize;
        for entry in entries.iter().take(limit).cloned() {
            let mut item = entry;
            if json_bytes(&item) > 6000 {
                item = json!({"id": item["id"].clone(), "partial": true, "reason": "Entry exceeds the result budget; inspect its source operation and revision."});
            }
            let size = json_bytes(&item);
            if !page_entries.is_empty() && bytes + size > 10_000 {
                break;
            }
            bytes += size;
            page_entries.push(item);
            consumed += 1;
        }
        Ok(json!({
            "entries": page_entries,
            "cursor": page_entries.last().and_then(|e| e["id"].as_str()).unwrap_or(after.as_str()),
            "hasMore": consumed < entries.len(),
            "capturedAt": self.now(),
            "consistency": "Live source snapshot; inspect a selected revision before making decisions.",
        }))
    }

    // -----------------------------------------------------------------------
    // Scheduling, alerts, and budgets (deployed alert/wake machinery).
    // -----------------------------------------------------------------------

    pub fn queue_alert(&mut self, kind: &str, payload: Value, signature: &str) -> bool {
        let seen = self.state["seenEventSignatures"].as_object().unwrap();
        if seen.contains_key(signature) {
            return false;
        }
        let now = self.now();
        self.state["seenEventSignatures"]
            .as_object_mut()
            .unwrap()
            .insert(signature.to_string(), json!(now));
        self.state["pendingAlerts"]
            .as_array_mut()
            .unwrap()
            .push(json!({
                "type": kind,
                "signature": signature,
                "observedAt": now,
                "ref": payload,
            }));
        true
    }

    /// Milliseconds until the next automatic wake; `None` when no wake is
    /// possible (deployed `nextWakeDelay` returning a non-finite delay).
    pub fn next_wake_delay_ms(&self) -> Option<i64> {
        let now = self.now();
        let config = &self.state["config"];
        let mut auto_turns: Vec<i64> = self.state["autoTurnsLastHour"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t.as_i64())
            .filter(|t| now - *t < 3_600_000)
            .collect();
        auto_turns.sort();
        let max_per_hour = config["triggers"]["maxAutoTurnsPerHour"]
            .as_i64()
            .unwrap_or(12);
        let rate_due = if (auto_turns.len() as i64) >= max_per_hour {
            auto_turns.first().copied().unwrap_or(now) + 3_600_000
        } else {
            0
        };
        let cooldown_seconds = config["triggers"]["cooldownSeconds"].as_i64().unwrap_or(60);
        let last_wake = self.state["lastAutoWakeAt"].as_i64().unwrap_or(0);
        let cooldown_due = if last_wake > 0 {
            last_wake + cooldown_seconds * 1000
        } else {
            0
        };
        let fallback_seconds = config["triggers"]["fallbackSeconds"]
            .as_i64()
            .unwrap_or(600);
        let has_session = !self.state["session"].is_null();
        let last_assessment = self.state["lastAssessmentAt"].as_i64().unwrap_or(0);
        let fallback_due = if fallback_seconds > 0 && has_session {
            if last_assessment > 0 {
                last_assessment + fallback_seconds * 1000
            } else {
                now + fallback_seconds * 1000
            }
        } else {
            i64::MAX
        };
        let pending = self.state["pendingAlerts"].as_array().unwrap().len();
        let base = if pending > 0 { 0 } else { fallback_due };
        if base == i64::MAX && rate_due == 0 && cooldown_due == 0 {
            return None;
        }
        let due = rate_due.max(cooldown_due).max(base);
        Some((due - now).max(0))
    }

    /// Whether an automatic wake may run at all (pause, provider turn, or the
    /// budget ceiling stops automatic wakeups).
    pub fn wake_allowed(&self) -> bool {
        if self.disposed || self.state["paused"].as_bool().unwrap_or(false) {
            return false;
        }
        if !self.state["providerTurn"].is_null() {
            return false;
        }
        if let Some(budget) = self.state["config"]["maxBudgetUsd"].as_f64()
            && self.state["costUsd"].as_f64().unwrap_or(0.0) >= budget
        {
            return false;
        }
        true
    }

    /// Record that an automatic wake consumed a turn slot.
    pub fn mark_auto_wake(&mut self) {
        let now = self.now();
        self.state["lastAutoWakeAt"] = json!(now);
        self.state["autoTurnsLastHour"]
            .as_array_mut()
            .unwrap()
            .push(json!(now));
    }

    /// Budget gate for a new turn (deployed spending ceiling).
    pub fn budget_error(&self) -> Option<String> {
        let budget = self.state["config"]["maxBudgetUsd"].as_f64()?;
        if self.state["costUsd"].as_f64().unwrap_or(0.0) >= budget {
            Some(format!(
                "CENTCOM budget limit (${}) reached. Further turns paused.",
                budget
            ))
        } else {
            None
        }
    }

    /// Account for a completed turn's reported cost. Missing cost evidence
    /// keeps `costKnown` false even if later turns report cost.
    pub fn account_cost(&mut self, cost_usd: Option<f64>) {
        match cost_usd {
            Some(cost) => {
                self.state["costUsd"] = json!(self.state["costUsd"].as_f64().unwrap_or(0.0) + cost);
            }
            None => {
                self.state["costKnown"] = json!(false);
            }
        }
    }

    /// Observe a fleet snapshot and queue transition alerts (deployed
    /// `observeFleet`, unit/fault/mission halves). `snapshot` carries
    /// `sessions` rows plus optional `faults` and `specops` lists.
    pub fn observe_fleet(&mut self, snapshot: &Value) {
        let config = self.state["config"].clone();
        let sessions = snapshot["sessions"].as_array().cloned().unwrap_or_default();
        for unit in sessions {
            let key = unit["key"].as_str().unwrap_or_default();
            if key.is_empty() || !unit["managed"].as_bool().unwrap_or(false) {
                continue;
            }
            let identity = unit["chatSessionId"]
                .as_str()
                .or_else(|| unit["name"].as_str())
                .or_else(|| unit["id"].as_str())
                .unwrap_or_default();
            if self.is_commander(unit["hostId"].as_str().unwrap_or_default(), identity) {
                continue;
            }
            let current = json!({
                "state": unit["state"].clone(),
                "chatState": unit["chatState"].clone(),
                "turnId": non_null(unit["turnId"].clone()),
                "updatedAt": non_null(unit["updatedAt"].clone()),
            });
            let previous = self.state["observedUnits"].get(key).cloned();
            if let Some(previous) = &previous
                && fingerprint(previous) != fingerprint(&current)
            {
                let failed = ["failed", "blocked"]
                    .contains(&unit["state"].as_str().unwrap_or_default())
                    || unit["chatState"].as_str() == Some("failed");
                let completed = unit["state"].as_str() == Some("exited")
                    || (previous["chatState"].as_str() == Some("running")
                        && unit["chatState"].as_str() == Some("idle"));
                if (failed
                    && config["triggers"]["onUnitFailed"]
                        .as_bool()
                        .unwrap_or(false))
                    || (completed
                        && config["triggers"]["onUnitCompleted"]
                            .as_bool()
                            .unwrap_or(false))
                {
                    let signature = format!(
                        "transition:{key}:{}",
                        fingerprint(&json!({"previous": previous, "current": current}))
                    );
                    self.queue_alert(
                            "unit_transition",
                            json!({"sessionKey": key, "hostId": unit["hostId"].clone(), "previous": previous.clone(), "current": current.clone(), "taskAcceptance": "unverified"}),
                            &signature,
                        );
                }
            }
            self.state["observedUnits"]
                .as_object_mut()
                .unwrap()
                .insert(key.to_string(), current);
        }
        if config["triggers"]["onLoopFault"].as_bool().unwrap_or(false) {
            for fault in snapshot["faults"].as_array().cloned().unwrap_or_default() {
                if ["pending", "review"].contains(&fault["status"].as_str().unwrap_or_default()) {
                    let session_key = fault["sessionKey"].as_str().unwrap_or_default();
                    let status = fault["status"].as_str().unwrap_or_default();
                    let signature = format!("fault:{session_key}:{status}");
                    self.queue_alert(
                        "fault",
                        json!({"sessionKey": session_key, "status": status}),
                        &signature,
                    );
                }
            }
        }
        if config["triggers"]["onSpecopsHalt"]
            .as_bool()
            .unwrap_or(false)
        {
            for mission in snapshot["specops"].as_array().cloned().unwrap_or_default() {
                let id = mission["id"].as_str().unwrap_or_default();
                if id.is_empty() {
                    continue;
                }
                if mission["state"].as_str() == Some("halted") {
                    let stage = mission["stage"].as_str().unwrap_or_default();
                    let signature = format!("halt:{id}:{stage}");
                    self.queue_alert("mission", json!({"id": id, "stage": stage}), &signature);
                }
                let current = json!({
                    "stage": mission["stage"].clone(),
                    "state": mission["state"].clone(),
                    "dependencies": array_value(mission["dependencies"].clone()).unwrap_or(json!([])),
                    "blockers": array_value(mission["blockers"].clone()).unwrap_or(json!([])),
                });
                let previous = self.state["observedMissions"].get(id).cloned();
                if let Some(previous) = previous
                    && fingerprint(&previous) != fingerprint(&current)
                    && config["triggers"]["onDependencyChange"]
                        .as_bool()
                        .unwrap_or(false)
                {
                    let signature = format!("dependency:{id}:{}", fingerprint(&current));
                    self.queue_alert(
                        "dependency",
                        json!({"id": id, "previous": previous, "current": current}),
                        &signature,
                    );
                }
                self.state["observedMissions"]
                    .as_object_mut()
                    .unwrap()
                    .insert(id.to_string(), current);
            }
        }
    }

    pub fn is_commander(&self, host_id: &str, identity: &str) -> bool {
        self.state["commanderIdentities"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| {
                entry["hostId"].as_str() == Some(host_id)
                    && [
                        entry["name"].as_str(),
                        entry["key"].as_str(),
                        entry["chatSessionId"].as_str(),
                    ]
                    .contains(&Some(identity))
            })
    }

    // -----------------------------------------------------------------------
    // Public controls.
    // -----------------------------------------------------------------------

    /// Deployed `configure`: validate, interrupt when the standing assignment
    /// changes, retire the session when the route changes.
    pub fn configure(&mut self, input: &Value) -> Result<(), String> {
        let config = validate_config(input)?;
        let previous = self.state["config"].clone();
        let objective_changed =
            config.objective != previous["objective"].as_str().unwrap_or_default();
        if objective_changed {
            self.interrupt(false);
        }
        let route_changed = config.host_id != previous["hostId"].as_str().unwrap_or_default()
            || config.provider != previous["provider"].as_str().unwrap_or_default()
            || config.model != previous["model"].as_str().unwrap_or_default();
        if !self.state["session"].is_null() && route_changed {
            self.interrupt(false);
            self.retire_session();
        }
        self.state["config"] = serde_json::to_value(&config).map_err(|e| e.to_string())?;
        self.save()
    }

    /// Deployed `interrupt`: stop the active turn; the provider cancellation
    /// receipt path lives in the desktop service layer.
    pub fn interrupt(&mut self, _stop_provider: bool) -> Value {
        if self.state["status"].as_str() == Some("running") {
            self.state["status"] = json!("halted");
            self.state["error"] = json!("Turn interrupted by Watch Officer");
        }
        let _ = self.save();
        self.public_state()
    }

    pub fn pause(&mut self, paused: bool) -> Result<(), String> {
        self.state["paused"] = json!(paused);
        self.save()
    }

    /// Deployed `resetSession` state half: retire the current identity, mark
    /// it stopped, and clear the session. The live provider stop receipt is
    /// reconciled by the desktop layer before this is called.
    pub fn reset_session(&mut self) -> Result<(), String> {
        self.interrupt(false);
        let host_id = optional_str(&self.state["session"]["hostId"]);
        let chat_session_id = optional_str(&self.state["session"]["chatSessionId"]);
        let checked_at = self.now();
        if let (Some(host_id), Some(chat_session_id)) = (host_id, chat_session_id)
            && let Some(identity) = self.state["commanderIdentities"]
                .as_array_mut()
                .unwrap()
                .iter_mut()
                .find(|entry| {
                    entry["hostId"].as_str() == Some(host_id.as_str())
                        && entry["chatSessionId"].as_str() == Some(chat_session_id.as_str())
                })
        {
            identity["retirement"] = json!({"status": "stopped", "checkedAt": checked_at});
        }
        self.retire_session();
        self.state["status"] = json!("idle");
        self.state["error"] = Value::Null;
        self.save()
    }

    /// Deployed `publicState`.
    pub fn public_state(&self) -> Value {
        let now = self.now();
        let auto_turns = self.state["autoTurnsLastHour"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|t| now - t.as_i64().unwrap_or(0) < 3_600_000)
            .count();
        json!({
            "config": self.state["config"].clone(),
            "session": non_null(self.state["session"].clone()),
            "status": self.state["status"].clone(),
            "providerTurn": non_null(self.state["providerTurn"].clone()).map(|turn| json!({
                "commandId": turn["commandId"].clone(),
                "turnId": turn["turnId"].clone(),
                "status": turn["status"].clone(),
                "hostId": turn["hostId"].clone(),
                "sessionId": turn["sessionId"].clone(),
                "cursor": turn["cursor"].clone(),
            })).unwrap_or(Value::Null),
            "error": self.state["error"].as_str().unwrap_or("").to_string(),
            "costUsd": self.state["costUsd"].as_f64().unwrap_or(0.0),
            "costKnown": self.state["costKnown"].as_bool().unwrap_or(true),
            "paused": self.state["paused"].as_bool().unwrap_or(false),
            "autoTurnsLastHour": auto_turns,
            "directives": self
                .state["directives"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|mut directive| {
                    if let Some(binding) = directive.get("binding").cloned() {
                        directive["binding"] = binding_summary(&binding);
                    }
                    directive
                })
                .collect::<Vec<_>>(),
            "automations": self.state["automations"].as_array().cloned().unwrap_or_default(),
            "auditLog": self.state["auditLog"].as_array().cloned().unwrap_or_default().into_iter().take(AUDIT_LIMIT).collect::<Vec<_>>(),
        })
    }

    pub fn config(&self) -> &Value {
        &self.state["config"]
    }

    pub fn config_revision(&self) -> String {
        fingerprint(self.config())
    }

    pub fn status(&self) -> &str {
        self.state["status"].as_str().unwrap_or("idle")
    }

    pub fn set_status(&mut self, status: &str) {
        self.state["status"] = json!(status);
    }

    pub fn set_session(&mut self, session: Value) {
        self.state["session"] = session;
        self.record_commander_identity_current();
    }

    pub fn set_provider_turn(&mut self, turn: Option<Value>) {
        self.state["providerTurn"] = turn.unwrap_or(Value::Null);
    }

    pub fn set_error(&mut self, error: Option<&str>) {
        self.state["error"] = if let Some(error) = error {
            json!(error)
        } else {
            Value::Null
        };
    }

    pub fn coordination_records(&self) -> &[Value] {
        self.state["coordination"]
            .as_array()
            .map(|a| a.as_slice())
            .unwrap_or_default()
    }

    pub fn outcomes_len(&self) -> usize {
        self.state["outcomes"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0)
    }

    pub fn pending_directives(&self) -> Vec<String> {
        self.state["directives"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["state"].as_str() == Some("pending"))
            .filter_map(|d| optional_str(&d["id"]))
            .collect()
    }

    pub fn pending_alerts(&self) -> usize {
        self.state["pendingAlerts"]
            .as_array()
            .map(|a| a.len())
            .unwrap_or(0)
    }

    pub fn pending_automations(&self) -> Vec<String> {
        self.state["automations"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["state"].as_str() == Some("proposed"))
            .filter_map(|d| optional_str(&d["id"]))
            .collect()
    }

    pub fn operations(&self) -> &[OperationSpec] {
        &self.operations
    }

    pub fn capabilities_catalog(&self) -> Value {
        Value::Array(
            self.operations
                .iter()
                .map(|spec| {
                    json!({
                        "operation": spec.operation,
                        "classification": spec.classification,
                        "reviewRequired": spec.review_required,
                        "available": spec.available,
                        "unavailableReason": spec.unavailable_reason,
                    })
                })
                .collect(),
        )
    }

    pub fn dispose(&mut self) {
        self.disposed = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_are_stable_and_order_insensitive() {
        let a = json!({"b": 1, "a": [1, {"z": true, "y": null}]});
        let b = json!({"a": [1, {"y": null, "z": true}], "b": 1});
        assert_eq!(fingerprint(&a), fingerprint(&b));
        assert_ne!(
            fingerprint(&a),
            fingerprint(&json!({"b": 2, "a": [1, {"z": true, "y": null}]}))
        );
    }

    #[test]
    fn redaction_covers_keys_tokens_and_assignments() {
        let value = json!({
            "password": "hunter2",
            "tokenCount": 5,
            "text": "use ghp_0123456789abcdefghij and Bearer abc123 plus password=xyz",
            "key": "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----",
        });
        let redacted = redact(&value);
        assert_eq!(redacted["password"], json!("[REDACTED]"));
        assert_eq!(redacted["tokenCount"], json!(5));
        let text = redacted["text"].as_str().unwrap();
        assert!(text.contains("[REDACTED TOKEN]"), "{text}");
        assert!(text.contains("Bearer [REDACTED]"), "{text}");
        assert!(text.contains("password=[REDACTED]"), "{text}");
        assert!(
            redacted["key"]
                .as_str()
                .unwrap()
                .contains("[REDACTED PRIVATE KEY]")
        );
    }

    #[test]
    fn bounding_marks_oversized_results() {
        let big = json!({"blob": "x".repeat(2000)});
        let bounded_value = bounded(&big, 100);
        assert_eq!(bounded_value["truncated"], json!(true));
        assert!(bounded_value["preview"].as_str().unwrap().len() <= 50);
    }

    #[test]
    fn envelope_requires_version_and_one_block() {
        assert!(matches!(
            parse_envelope("no block here"),
            EnvelopeParse::None
        ));
        assert!(matches!(
            parse_envelope("```agentc2-c2\n{}"),
            EnvelopeParse::Error(_)
        ));
        let two = "```agentc2-c2\n{\"version\":1}\n```\ntext\n```agentc2-c2\n{\"version\":1}\n```";
        assert!(matches!(parse_envelope(two), EnvelopeParse::Error(_)));
        let bad = "```agentc2-c2\nnot json\n```";
        assert!(matches!(parse_envelope(bad), EnvelopeParse::Error(_)));
        let no_version = "```agentc2-c2\n{\"rationale\":\"x\"}\n```";
        assert!(matches!(
            parse_envelope(no_version),
            EnvelopeParse::Error(_)
        ));
    }

    #[test]
    fn envelope_parses_collections_with_diagnostics() {
        let text = "```agentc2-c2\n{\"version\":1,\"rationale\":\"r\",\"queries\":[{\"kind\":\"units.list\"}],\"directives\":[{\"kind\":\"agentc2.action\",\"id\":\"d1\",\"params\":{\"operation\":\"units.list\",\"input\":{}}}],\"extra\":1}\n```";
        match parse_envelope(text) {
            EnvelopeParse::Ok(envelope) => {
                assert_eq!(envelope.queries.len(), 1);
                assert_eq!(envelope.directives.len(), 1);
                assert_eq!(envelope.diagnostics.len(), 1);
                assert_eq!(envelope.diagnostics[0]["code"], json!("invalid_field"));
            }
            other => panic!("expected envelope, got {other:?}"),
        }
    }

    #[test]
    fn envelope_rejects_non_string_evidence() {
        let text = "```agentc2-c2\n{\"version\":1,\"automations\":[{\"kind\":\"centcom_trigger\",\"id\":\"a1\",\"evidence\":[1],\"payload\":{}}]}\n```";
        match parse_envelope(text) {
            EnvelopeParse::Ok(envelope) => {
                assert!(envelope.automations.is_empty());
                assert_eq!(envelope.diagnostics[0]["code"], json!("invalid_request"));
            }
            other => panic!("expected envelope, got {other:?}"),
        }
    }

    #[test]
    fn js_length_counts_utf16_units() {
        assert_eq!(js_len("a😀b"), 4);
        assert_eq!(js_slice("a😀b", 2), "a");
        assert_eq!(js_slice("ab", 5), "ab");
    }

    #[test]
    fn config_validation_matches_deployed_rules() {
        let base = json!(defaults("default"));
        assert!(validate_config(&base).is_ok());
        let mut bad = base.clone();
        bad["provider"] = json!("gemini");
        assert_eq!(
            validate_config(&bad).unwrap_err(),
            "Unsupported provider for CENTCOM"
        );
        let mut bad = base.clone();
        bad["authority"] = json!("yolo");
        assert_eq!(validate_config(&bad).unwrap_err(), "Invalid authority mode");
        let mut bad = base.clone();
        bad["maxDirectivesPerTurn"] = json!(0);
        assert!(validate_config(&bad).is_err());
        let mut bad = base.clone();
        bad["triggers"]["fallbackSeconds"] = json!(60);
        assert_eq!(
            validate_config(&bad).unwrap_err(),
            "Fallback must be disabled or at least ten minutes"
        );
        let mut ok = base.clone();
        ok["triggers"]["fallbackSeconds"] = json!(0);
        assert!(validate_config(&ok).is_ok());
    }
}
