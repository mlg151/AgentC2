//! Side-effect-free preflight for deployed chat v1 commands.
//!
//! Shared by the host worker client, the desktop chat surface, and the
//! companion gateway, so every layer validates the same wire contract the
//! deployed worker enforces.

use serde_json::{Map, Value, json};

pub const VERSION: u64 = 1;
pub const WIRE_BYTES: usize = 1_048_576;
pub const PAGE_LIMIT: u16 = 500;
const TEXT_LIMIT: usize = 200_000;
const ID_LIMIT: usize = 200;
pub const PROVIDERS: &[&str] = &["codex", "claude", "antigravity", "opencode"];
const CAPABILITIES: [&str; 9] = [
    "streaming",
    "history",
    "resume",
    "interrupt",
    "approvals",
    "questions",
    "steering",
    "forks",
    "attachments",
];

/// Deployed worker actions other than command submission, shared by the
/// Linux socket client and the remote helper. Prune and retire may mutate.
pub enum Read<'a> {
    Health,
    /// SDK preparation is live work, so the worker may defer retirement.
    Capabilities {
        prepare_provider: Option<&'a str>,
    },
    List,
    History {
        session_id: &'a str,
        after: i64,
        limit: u16,
    },
    Receipt {
        command_id: &'a str,
    },
    /// Remove a stopped session's transcript, never its receipts. Do not
    /// retry an uncertain response.
    Prune {
        session_id: &'a str,
    },
    /// Ask the worker to stop; only the worker can confirm it owns no live
    /// sessions, pending commands, or SDK preparation.
    Retire,
}

impl Read<'_> {
    pub fn message(self) -> Result<Value, &'static str> {
        Ok(match self {
            Self::Health => json!({"protocolVersion": VERSION, "action": "health"}),
            Self::Capabilities { prepare_provider } => {
                let mut message = json!({"protocolVersion": VERSION, "action": "capabilities"});
                if let Some(provider) = prepare_provider {
                    if !PROVIDERS.contains(&provider) {
                        return Err("Invalid provider runtime");
                    }
                    message["prepareProvider"] = json!(provider);
                }
                message
            }
            Self::List => json!({"protocolVersion": VERSION, "action": "list"}),
            Self::History {
                session_id,
                after,
                limit,
            } => {
                json!({"protocolVersion": VERSION, "action": "history", "sessionId": session_id, "after": after, "limit": limit})
            }
            Self::Receipt { command_id } => {
                json!({"protocolVersion": VERSION, "action": "receipt", "commandId": command_id})
            }
            Self::Prune { session_id: id } => {
                if !session_id(id) {
                    return Err("Invalid chat session ID");
                }
                json!({"protocolVersion": VERSION, "action": "prune", "sessionId": id})
            }
            Self::Retire => json!({"protocolVersion": VERSION, "action": "retire"}),
        })
    }
}

type Object = Map<String, Value>;

#[derive(Debug, PartialEq, Eq)]
pub enum InvalidCommand {
    Version,
    Fields,
    Size,
}

impl std::fmt::Display for InvalidCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Version => "Unsupported chat protocol version",
            Self::Fields => "Invalid chat command fields or values",
            Self::Size => "Chat message is too large",
        })
    }
}

impl std::error::Error for InvalidCommand {}

fn fields<'a>(value: &'a Value, required: &[&str], optional: &[&str]) -> Option<&'a Object> {
    let object = value.as_object()?;
    (required.iter().all(|key| object.contains_key(*key))
        && object
            .keys()
            .all(|key| required.contains(&key.as_str()) || optional.contains(&key.as_str())))
    .then_some(object)
}

fn text(value: &Value, max: usize, empty: bool) -> bool {
    value.as_str().is_some_and(|s| {
        (empty
            || !s
                .trim_matches(|ch: char| ch.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&ch))
                .is_empty())
            && !s.contains('\0')
            && s.encode_utf16().count() <= max
    })
}

fn model(value: &Value) -> bool {
    text(value, ID_LIMIT, false)
        && value
            .as_str()
            .is_some_and(|s| !s.bytes().any(|b| b <= 32 || b == 127))
}

fn hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

pub fn prefixed_hex(value: &str, prefix: &str, width: usize) -> bool {
    value
        .strip_prefix(prefix)
        .is_some_and(|id| id.len() == width && id.bytes().all(hex))
}

pub fn session_id(value: &str) -> bool {
    prefixed_hex(value, "chat-", 32)
}

pub fn command_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, byte)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                hex(byte)
            }
        })
}

fn command_id_value(value: &Value) -> bool {
    value.as_str().is_some_and(command_id)
}

/// One deployed v1 provider capability report, as the worker returns it.
/// Validation is platform-neutral so a desktop on any OS can gate the report a
/// Linux worker returned over SSH.
pub fn capabilities(value: &Value) -> bool {
    fields(
        value,
        &["provider", "version", "status", "reason"],
        &CAPABILITIES,
    )
    .is_some_and(|report| {
        PROVIDERS.contains(&report["provider"].as_str().unwrap_or_default())
            && (report["version"].is_null() || text(&report["version"], ID_LIMIT, false))
            && matches!(
                report["status"].as_str(),
                Some("supported" | "unsupported" | "unverified")
            )
            && (report["reason"].is_null() || text(&report["reason"], 2000, true))
            // Capability flags are optional to `fields`, so a report can omit
            // them; read them with `get` and reject the report cleanly rather
            // than indexing a missing key (which panics).
            && CAPABILITIES
                .iter()
                .all(|name| report.get(*name).is_some_and(Value::is_boolean))
            // An unavailable provider must not advertise any action.
            && (report["status"] == "supported"
                || CAPABILITIES
                    .iter()
                    .all(|name| report.get(*name) == Some(&Value::Bool(false))))
    })
}

/// The whole `capabilities` reply: exactly one well-formed report per deployed
/// provider, with no duplicates. A worker that reports a subset — or repeats a
/// provider — has not met the contract even when every element it did return is
/// individually valid, so the client must reject it rather than treat the
/// partial list as the provider set.
pub fn capabilities_response(reports: &Value) -> bool {
    let Some(reports) = reports.as_array() else {
        return false;
    };
    if reports.len() != PROVIDERS.len() {
        return false;
    }
    let mut seen = std::collections::BTreeSet::new();
    reports.iter().all(|report| {
        capabilities(report) && seen.insert(report["provider"].as_str().unwrap_or_default())
    })
}

fn create(value: &Value) -> bool {
    fields(
        value,
        &["provider", "cwd", "title", "roeProfile"],
        &["providerSessionId", "managedName", "instructions", "model"],
    )
    .is_some_and(|p| {
        p["provider"]
            .as_str()
            .is_some_and(|provider| PROVIDERS.contains(&provider))
            && text(&p["cwd"], 4096, false)
            && p["cwd"].as_str().is_some_and(|cwd| cwd.starts_with('/'))
            && text(&p["title"], 100, true)
            && matches!(
                p["roeProfile"].as_str(),
                Some("full" | "gated" | "provider-default")
            )
            && p.get("providerSessionId")
                .is_none_or(|id| text(id, ID_LIMIT, false))
            && p.get("managedName").is_none_or(|name| {
                name.as_str()
                    .is_some_and(|name| prefixed_hex(name, "hq-", 12))
            })
            && p.get("instructions")
                .is_none_or(|value| text(value, 20_000, true))
            && p.get("model").is_none_or(model)
    })
}

fn respond(value: &Value) -> bool {
    fields(
        value,
        &["requestId", "turnId", "itemId"],
        &["decision", "answers"],
    )
    .is_some_and(|p| {
        text(&p["requestId"], ID_LIMIT, false)
            && ["turnId", "itemId"]
                .into_iter()
                .all(|key| p[key].is_null() || text(&p[key], ID_LIMIT, false))
            && match (p.get("decision"), p.get("answers")) {
                (Some(decision), None) => matches!(decision.as_str(), Some("allow" | "deny")),
                (None, Some(answers)) => answers.as_array().is_some_and(|answers| {
                    (1..=20).contains(&answers.len())
                        && answers.iter().all(|answer| {
                            fields(answer, &["questionId", "answers"], &[]).is_some_and(|entry| {
                                text(&entry["questionId"], ID_LIMIT, false)
                                    && entry["answers"].as_array().is_some_and(|items| {
                                        items.len() <= 20
                                            && items.iter().all(|item| text(item, 10_000, true))
                                    })
                            })
                        })
                }),
                _ => false,
            }
    })
}

/// Validate data only. No request is serialized onto a worker connection.
pub fn validate_command(value: &Value) -> Result<(), InvalidCommand> {
    checked_command_bytes(value).map(|_| ())
}

pub fn checked_command_bytes(value: &Value) -> Result<Vec<u8>, InvalidCommand> {
    use InvalidCommand::{Fields, Size, Version};
    let command = fields(
        value,
        &["protocolVersion", "commandId", "operation", "payload"],
        &["sessionId"],
    )
    .ok_or(Fields)?;
    if command["protocolVersion"].as_u64() != Some(VERSION) {
        return Err(Version);
    }
    if !command_id_value(&command["commandId"]) {
        return Err(Fields);
    }
    let action = command["operation"].as_str();
    let payload = &command["payload"];
    let valid = if action == Some("create") {
        !command.contains_key("sessionId") && create(payload)
    } else {
        command
            .get("sessionId")
            .and_then(Value::as_str)
            .is_some_and(session_id)
            && match action {
                Some("send") => fields(payload, &["text"], &[])
                    .is_some_and(|p| text(&p["text"], TEXT_LIMIT, false)),
                Some("steer") => {
                    fields(payload, &["text", "expectedTurnId"], &[]).is_some_and(|p| {
                        text(&p["text"], TEXT_LIMIT, false)
                            && text(&p["expectedTurnId"], ID_LIMIT, false)
                    })
                }
                Some("model") => {
                    fields(payload, &["model"], &[]).is_some_and(|p| model(&p["model"]))
                }
                Some("respond") => respond(payload),
                Some("interrupt" | "stop") => fields(payload, &[], &[]).is_some(),
                _ => false,
            }
    };
    if !valid {
        return Err(Fields);
    }
    // The v1 journal hashes compact, recursively key-sorted UTF-8 JSON.
    let mut canonical = value.clone();
    canonical.sort_all_objects();
    let bytes = serde_json::to_vec(&canonical).map_err(|_| Fields)?;
    if bytes.len() > WIRE_BYTES {
        return Err(Size);
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn worker_read_keeps_v1_fields_and_validation() {
        assert_eq!(
            Read::History {
                session_id: "chat-test",
                after: 42,
                limit: 10
            }
            .message()
            .unwrap(),
            json!({"protocolVersion": 1, "action": "history", "sessionId": "chat-test", "after": 42, "limit": 10})
        );
        assert_eq!(
            Read::Capabilities {
                prepare_provider: Some("codex")
            }
            .message()
            .unwrap(),
            json!({"protocolVersion": 1, "action": "capabilities", "prepareProvider": "codex"})
        );
        assert!(
            Read::Capabilities {
                prepare_provider: Some("unknown")
            }
            .message()
            .is_err()
        );
        assert!(
            Read::Prune {
                session_id: "not-managed-chat"
            }
            .message()
            .is_err()
        );
    }

    fn report(provider: &str) -> Value {
        json!({
            "provider": provider,
            "version": "1.0",
            "status": "supported",
            "reason": null,
            "streaming": true,
            "history": true,
            "resume": true,
            "interrupt": true,
            "approvals": true,
            "questions": true,
            "steering": true,
            "forks": true,
            "attachments": true
        })
    }

    #[test]
    fn complete_unique_provider_set_is_accepted() {
        let reports = json!([
            report("codex"),
            report("claude"),
            report("antigravity"),
            report("opencode")
        ]);
        assert!(capabilities_response(&reports));
    }

    #[test]
    fn missing_or_invalid_capability_keys_are_rejected_without_panicking() {
        // provider/version/status/reason present but every capability boolean
        // missing: this must be rejected cleanly, never panic.
        let minimal = json!({
            "provider": "codex",
            "version": "1.0",
            "status": "supported",
            "reason": null
        });
        assert!(!capabilities(&minimal));
        // A non-boolean capability value is rejected.
        let mut bad = report("codex");
        bad["streaming"] = json!("yes");
        assert!(!capabilities(&bad));
        // An unsupported provider advertising a true capability is rejected.
        let mut unsupported = report("codex");
        unsupported["status"] = json!("unverified");
        assert!(!capabilities(&unsupported));
        // An unknown extra key is rejected by the field whitelist.
        let mut extra = report("codex");
        extra["bogus"] = json!(true);
        assert!(!capabilities(&extra));
    }

    #[test]
    fn partial_duplicate_or_malformed_sets_are_rejected() {
        // A worker reporting only codex must not satisfy the contract.
        assert!(!capabilities_response(&json!([report("codex")])));
        // A repeated provider does not make a complete set.
        assert!(!capabilities_response(&json!([
            report("codex"),
            report("codex"),
            report("claude"),
            report("antigravity")
        ])));
        // Not an array, and empty.
        assert!(!capabilities_response(&json!({"provider": "codex"})));
        assert!(!capabilities_response(&json!([])));
        // An unknown provider is not a valid report.
        assert!(!capabilities_response(&json!([
            report("codex"),
            report("claude"),
            report("antigravity"),
            report("gemini")
        ])));
    }
}
