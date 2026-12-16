//! Fleet readiness and the elapsed mission clock, ported from the deployed
//! `electron/readiness.cjs` (and its renderer twin `src/readiness.ts`).
//!
//! Readiness describes operational *evidence*, not test success: the highest
//! supported fleet condition derived from the current SSH inventory, pending
//! permission requests, and confirmed attention alerts. An idle-looking
//! terminal or live process can never manufacture level 4 or 5 on its own,
//! disconnected hosts keep the evidence partial, and provider spend totals
//! count only fresh, reported, deduplicated managed-session estimates.
//!
//! Inputs are the deployed JSON shapes (`Inventory` and `FlashRequest`), so
//! the Situation Room can call this with whatever it already holds. Absent
//! hosts, absent telemetry, and malformed values degrade to `unknown` or
//! `partial` rather than failing or guessing.

use serde::Serialize;

use crate::attention_log::{millis_to_iso, parse_time_ms};

/// One contributing reason: a source class, a human detail, and the event
/// time when the source carries one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Reason {
    pub source: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Readiness {
    /// 1 transport, 2 confirmed fault, 3 decision pending, 4 active
    /// execution, 5 observed idle; `None` when evidence is incomplete.
    pub level: Option<i32>,
    pub label: String,
    pub reasons: Vec<Reason>,
    pub uncertain: bool,
    pub active: u32,
    pub observed: usize,
    pub cost_usd: Option<f64>,
    pub total_tokens: Option<f64>,
    pub cost_partial: bool,
    pub tokens_partial: bool,
    pub sampled_at: Option<String>,
}

/// The deployed freshness window: a sample counts when it is no more than two
/// minutes old and at most one minute in the future.
fn recent(value: Option<&str>, now_ms: i64, span_ms: i64) -> bool {
    let Some(at) = value.and_then(parse_time_ms) else {
        return false;
    };
    at <= now_ms + 60_000 && now_ms - at <= span_ms
}

fn text<'a>(value: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(serde_json::Value::as_str)
}

fn array<'a>(value: &'a serde_json::Value, key: &str) -> Vec<&'a serde_json::Value> {
    value
        .get(key)
        .and_then(serde_json::Value::as_array)
        .map(|rows| rows.iter().collect())
        .unwrap_or_default()
}

fn bool_at(value: &serde_json::Value, key: &str) -> Option<bool> {
    value.get(key).and_then(serde_json::Value::as_bool)
}

/// Append one contributing reason under its source class.
fn add_reason(
    sources: &mut Vec<(String, Vec<Reason>)>,
    key: &str,
    source: &str,
    detail: String,
    at: Option<String>,
) {
    let reason = Reason {
        source: source.to_owned(),
        detail,
        at,
    };
    match sources.iter().position(|(existing, _)| existing == key) {
        Some(index) => sources[index].1.push(reason),
        None => sources.push((key.to_owned(), vec![reason])),
    }
}

/// Fleet readiness for one inventory snapshot, with the pending permission
/// requests and the evaluation instant (epoch milliseconds, as
/// `Date.now()`), mirroring `fleetReadiness(inventory, requests, now)`.
pub fn fleet_readiness(
    inventory: Option<&serde_json::Value>,
    requests: &[serde_json::Value],
    now_ms: i64,
) -> Readiness {
    let Some(inventory) = inventory else {
        return Readiness {
            level: None,
            label: "Evidence unavailable".into(),
            reasons: vec![Reason {
                source: "Fleet".into(),
                detail: "Waiting for the first SSH inventory".into(),
                at: None,
            }],
            uncertain: true,
            active: 0,
            observed: 0,
            cost_usd: None,
            total_tokens: None,
            cost_partial: true,
            tokens_partial: true,
            sampled_at: None,
        };
    };
    // Managed units only: terminal rows and unmanaged kinds carry no
    // provider evidence.
    let units: Vec<&serde_json::Value> = array(inventory, "sessions")
        .into_iter()
        .filter(|unit| {
            text(unit, "kind") == Some("managed") && text(unit, "provider") != Some("terminal")
        })
        .collect();
    let mut sources: Vec<(String, Vec<Reason>)> = Vec::new();
    let mut unknown = false;
    let mut active = 0_u32;
    let mut idle = 0_u32;
    for host in array(inventory, "hosts") {
        if bool_at(host, "connected") == Some(false) {
            let name = text(host, "name").unwrap_or_default().to_owned();
            let live_unit = units.iter().any(|unit| {
                text(unit, "hostId") == text(host, "id") && text(unit, "state") == Some("live")
            });
            if live_unit {
                add_reason(
                    &mut sources,
                    "transport",
                    &name,
                    "SSH inventory is disconnected while a managed unit was last seen live".into(),
                    None,
                );
            } else {
                unknown = true;
                add_reason(
                    &mut sources,
                    "unknown",
                    &name,
                    "SSH inventory is disconnected".into(),
                    None,
                );
            }
        }
    }
    for fault in array(inventory, "faults") {
        add_reason(
            &mut sources,
            "fault",
            text(fault, "sessionKey").unwrap_or_default(),
            format!(
                "{}; {}",
                text(fault, "detail").unwrap_or_default(),
                text(fault, "status").unwrap_or_default()
            ),
            text(fault, "at").map(str::to_owned),
        );
    }
    for conflict in array(inventory, "conflicts") {
        let connected = array(inventory, "hosts").iter().any(|host| {
            text(host, "id") == text(conflict, "hostId") && bool_at(host, "connected") == Some(true)
        });
        let conflict_id = text(conflict, "id").unwrap_or_default();
        if connected {
            add_reason(
                &mut sources,
                "fault",
                text(conflict, "hostId").unwrap_or_default(),
                format!(
                    "OpOrder {conflict_id}: {}",
                    text(conflict, "detail").unwrap_or_default()
                ),
                text(conflict, "at").map(str::to_owned),
            );
        } else {
            unknown = true;
            add_reason(
                &mut sources,
                "unknown",
                text(conflict, "hostId").unwrap_or_default(),
                format!(
                    "Last known OpOrder {conflict_id} conflict cannot be rechecked while disconnected"
                ),
                text(conflict, "at").map(str::to_owned),
            );
        }
    }
    for request in requests {
        if text(request, "state") != Some("pending") {
            continue;
        }
        let who = format!(
            "{}/{}",
            text(request, "hostName")
                .filter(|name| !name.is_empty())
                .or_else(|| text(request, "hostId"))
                .unwrap_or_default(),
            text(request, "name").unwrap_or_default()
        );
        if bool_at(request, "connected") == Some(true) {
            // The deployed reader accepts seconds or milliseconds.
            let at = request
                .get("createdAt")
                .and_then(serde_json::Value::as_f64)
                .filter(|created| created.is_finite())
                .map(|created| {
                    millis_to_iso(if created < 1e11 {
                        (created * 1000.0) as i64
                    } else {
                        created as i64
                    })
                });
            add_reason(
                &mut sources,
                "approval",
                &who,
                format!(
                    "{} permission decision pending",
                    text(request, "tool")
                        .filter(|tool| !tool.is_empty())
                        .unwrap_or("Tool")
                ),
                at,
            );
        } else {
            unknown = true;
            add_reason(
                &mut sources,
                "unknown",
                &who,
                "Last known permission request is disconnected".into(),
                None,
            );
        }
    }
    for item in array(inventory, "attention") {
        if bool_at(item, "acknowledged") == Some(true) {
            continue;
        }
        let created = text(item, "createdAt").map(str::to_owned);
        let title = text(item, "title").unwrap_or_default().to_owned();
        if text(item, "kind") == Some("input")
            && text(item, "confidence") == Some("confirmed")
            && item.get("requestId").is_none()
        {
            let target = array(inventory, "sessions")
                .into_iter()
                .find(|unit| text(unit, "key") == text(item, "sessionKey"));
            let live = target.is_some_and(|unit| {
                text(unit, "state") == Some("live") && bool_at(unit, "stale") != Some(true)
            });
            if live {
                add_reason(
                    &mut sources,
                    "approval",
                    &title,
                    text(item, "detail").unwrap_or_default().to_owned(),
                    created.clone(),
                );
            } else {
                unknown = true;
                add_reason(
                    &mut sources,
                    "unknown",
                    &title,
                    "Unreviewed input alert has no connected live target".into(),
                    created.clone(),
                );
            }
        }
        let signature = text(item, "signature").unwrap_or_default();
        if text(item, "kind") == Some("failed") && !signature.starts_with("loop:") {
            unknown = true;
            add_reason(
                &mut sources,
                "unknown",
                &title,
                "Unreviewed confirmed failure alert".into(),
                created,
            );
        }
    }
    for unit in &units {
        if bool_at(unit, "stale") == Some(true) || bool_at(unit, "missing") == Some(true) {
            unknown = true;
            continue;
        }
        let title = text(unit, "title").unwrap_or_default().to_owned();
        if text(unit, "transport") == Some("chat")
            && let Some(chat_state) = text(unit, "chatState")
        {
            let updated = text(unit, "updatedAt").map(str::to_owned);
            match chat_state {
                "unknown" | "starting" => {
                    unknown = true;
                    add_reason(
                        &mut sources,
                        "unknown",
                        &title,
                        if chat_state == "starting" {
                            "Provider is starting or importing history".into()
                        } else {
                            "Provider state is uncertain; inspect before resuming".into()
                        },
                        None,
                    );
                }
                "failed" => add_reason(
                    &mut sources,
                    "fault",
                    &title,
                    "Structured provider session failed".into(),
                    None,
                ),
                "waiting" => add_reason(
                    &mut sources,
                    "approval",
                    &title,
                    "Provider has a pending decision or question".into(),
                    updated,
                ),
                "running" => {
                    active += 1;
                    add_reason(
                        &mut sources,
                        "active",
                        &title,
                        "Provider reports an active turn".into(),
                        updated,
                    );
                }
                _ => idle += 1,
            }
            continue;
        }
        if text(unit, "state") != Some("live") {
            idle += 1;
            continue;
        }
        let latest = array(unit, "events").last().copied();
        match latest.and_then(|event| text(event, "kind")) {
            // An execution event counts only inside the freshness window; an
            // authoritative idle event never depends on process age.
            Some(kind)
                if matches!(kind, "working" | "tool_ok" | "tool_failed")
                    && recent(latest.and_then(|event| text(event, "at")), now_ms, 120_000) =>
            {
                active += 1;
                add_reason(
                    &mut sources,
                    "active",
                    &title,
                    format!("Provider {} event", kind.replace('_', " ")),
                    latest
                        .and_then(|event| text(event, "at"))
                        .map(str::to_owned),
                );
            }
            Some("completed" | "failed") => idle += 1,
            _ => {
                unknown = true;
                add_reason(
                    &mut sources,
                    "unknown",
                    &title,
                    "Live process has no recent confirmed execution or idle event".into(),
                    None,
                );
            }
        }
    }
    let has = |key: &str| sources.iter().any(|(existing, _)| existing == key);
    let level = if has("transport") {
        Some(1)
    } else if has("fault") {
        Some(2)
    } else if has("approval") {
        Some(3)
    } else if active > 0 {
        Some(4)
    } else if !unknown && !units.is_empty() && idle as usize == units.len() {
        Some(5)
    } else {
        None
    };
    let label = match level {
        None => "Evidence incomplete".to_owned(),
        Some(1) => "Transport alert".to_owned(),
        Some(2) => "Confirmed fault".to_owned(),
        Some(3) => "Decision pending".to_owned(),
        Some(4) => "Active execution".to_owned(),
        _ => "Observed idle".to_owned(),
    };
    // The deployed selection treats level 5's empty source key as falsy and
    // serves the all-clear message instead.
    let reasons = match level {
        Some(5) => vec![Reason {
            source: "Fleet".into(),
            detail: "All observed managed units have completed or exited; no open confirmed alerts"
                .into(),
            at: None,
        }],
        _ => {
            let key = match level {
                Some(1) => "transport",
                Some(2) => "fault",
                Some(3) => "approval",
                Some(4) => "active",
                _ => "unknown",
            };
            sources
                .iter()
                .find(|(existing, _)| existing == key)
                .map(|(_, reasons)| reasons.clone())
                .unwrap_or_default()
                .into_iter()
                .take(20)
                .collect()
        }
    };
    // Spend and tokens sum only fresh, reported, deduplicated estimates.
    let mut unique: Vec<String> = Vec::new();
    let mut cost = 0.0_f64;
    let mut tokens = 0.0_f64;
    let mut cost_count = 0;
    let mut token_count = 0;
    let mut total = 0;
    let mut newest: Option<String> = None;
    for unit in units.iter().take(1000) {
        let identity = format!(
            "{}/{}/{}",
            text(unit, "hostId").unwrap_or_default(),
            text(unit, "provider").unwrap_or_default(),
            text(unit, "providerSessionId")
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| text(unit, "key").unwrap_or_default())
        );
        if unique.contains(&identity) {
            continue;
        }
        unique.push(identity);
        total += 1;
        let metric = unit.get("telemetry");
        let reported = metric.and_then(|metric| text(metric, "status")) == Some("reported")
            && recent(
                metric.and_then(|metric| text(metric, "sampledAt")),
                now_ms,
                120_000,
            );
        if !reported {
            continue;
        }
        if let Some(sampled) = metric.and_then(|metric| text(metric, "sampledAt"))
            && newest.as_deref().is_none_or(|newest| sampled > newest)
        {
            newest = Some(sampled.to_owned());
        }
        let valid = |key: &str| {
            metric
                .and_then(|metric| metric.get(key))
                .and_then(serde_json::Value::as_f64)
                .filter(|value| value.is_finite() && *value >= 0.0)
        };
        if let Some(value) = valid("costUsd") {
            cost += value;
            cost_count += 1;
        }
        if let Some(value) = valid("totalTokens") {
            tokens += value;
            token_count += 1;
        }
    }
    Readiness {
        level,
        label,
        reasons,
        uncertain: unknown
            || array(inventory, "hosts")
                .iter()
                .any(|host| bool_at(host, "connected") == Some(false)),
        active,
        observed: units.len(),
        cost_usd: if cost_count > 0 { Some(cost) } else { None },
        total_tokens: if token_count > 0 { Some(tokens) } else { None },
        cost_partial: cost_count != total || units.len() > 1000,
        tokens_partial: token_count != total || units.len() > 1000,
        sampled_at: newest,
    }
}

/// The deployed mission clock: `HH:MM:SS` since a start instant, or an em
/// dash when the start is missing, unparsable, zero, or in the future.
pub fn elapsed_clock(started_at: Option<&serde_json::Value>, now_ms: i64) -> String {
    let start = match started_at {
        Some(serde_json::Value::String(value)) => match parse_time_ms(value) {
            Some(start) => start,
            None => return "—".to_owned(),
        },
        Some(serde_json::Value::Number(number)) => {
            let Some(seconds) = number.as_f64() else {
                return "—".to_owned();
            };
            if !seconds.is_finite() || seconds == 0.0 || seconds > now_ms as f64 {
                return "—".to_owned();
            }
            seconds as i64
        }
        _ => return "—".to_owned(),
    };
    if start == 0 || start > now_ms {
        return "—".to_owned();
    }
    let seconds = (now_ms - start) / 1000;
    format!(
        "{:02}:{:02}:{:02}",
        seconds / 3600,
        (seconds % 3600) / 60,
        seconds % 60
    )
}
#[cfg(test)]
mod tests {
    use super::fleet_readiness;
    use serde_json::{Value, json};

    fn now_ms() -> i64 {
        crate::attention_log::parse_time_ms("2026-10-21T18:00:00Z").unwrap()
    }

    fn unit() -> Value {
        json!({
            "key": "default/tmux:hq-aaaaaaaaaaaa",
            "hostId": "default",
            "provider": "claude",
            "kind": "managed",
            "title": "Active QA",
            "state": "live",
            "events": [{"id": "1", "kind": "working", "at": "2026-10-21T17:59:30Z"}],
            "telemetry": {"status": "reported", "sampledAt": "2026-10-21T17:59:30Z", "costUsd": 1.2, "totalTokens": 500},
        })
    }

    fn base() -> Value {
        json!({
            "hosts": [{"id": "default", "name": "Primary", "connected": true}],
            "sessions": [unit()],
            "attention": [],
            "faults": [],
            "conflicts": [],
        })
    }

    /// Merge top-level keys of `patch` into the base inventory, the way the
    /// deployed tests spread `{ ...base, ...patch }`.
    fn evaluate(patch: Value, requests: Value) -> super::Readiness {
        let mut inventory = base();
        for (key, value) in patch.as_object().into_iter().flatten() {
            inventory[key] = value.clone();
        }
        let requests = requests.as_array().cloned().unwrap_or_default();
        fleet_readiness(Some(&inventory), &requests, now_ms())
    }

    fn fault() -> Value {
        json!({"sessionKey": "default/tmux:hq-aaaaaaaaaaaa", "at": "2026-10-21T17:59:59Z", "detail": "four failures", "status": "review"})
    }

    fn request(connected: bool) -> Value {
        json!({"id": "request", "hostName": "Primary", "name": "hq-aaaaaaaaaaaa", "tool": "Bash", "createdAt": now_ms() as f64 / 1000.0, "state": "pending", "connected": connected})
    }

    #[test]
    fn precedence_levels_uncertainty_and_chat_states() {
        assert_eq!(fleet_readiness(None, &[], now_ms()).level, None);
        assert_eq!(
            evaluate(
                json!({"hosts": [{"id": "default", "name": "Primary", "connected": false}], "faults": [fault()]}),
                json!([]),
            )
            .level,
            Some(1)
        );
        assert_eq!(
            evaluate(json!({"faults": [fault()]}), json!([])).level,
            Some(2)
        );
        assert_eq!(
            evaluate(
                json!({"conflicts": [{"id": "order", "hostId": "default", "detail": "managed file changed", "at": "2026-10-21T17:59:59Z"}]}),
                json!([]),
            )
            .level,
            Some(2)
        );
        assert_eq!(
            evaluate(
                json!({
                    "hosts": [{"id": "default", "name": "Primary", "connected": false}],
                    "sessions": [{"key": "default/tmux:hq-aaaaaaaaaaaa", "hostId": "default", "provider": "claude", "kind": "managed", "title": "Active QA", "state": "exited", "events": []}],
                    "conflicts": [{"id": "order", "hostId": "default", "detail": "old conflict", "at": "2026-10-21T17:59:59Z"}],
                }),
                json!([]),
            )
            .level,
            None
        );
        assert_eq!(evaluate(json!({}), json!([request(true)])).level, Some(3));
        let mut completed = unit();
        completed["events"] =
            json!([{"id": "2", "kind": "completed", "at": "2026-10-21T17:59:30Z"}]);
        assert_eq!(
            evaluate(json!({"sessions": [completed]}), json!([request(false)])).level,
            None
        );
        // Structured chat lifecycles consume the same precedence as hooks.
        for (chat_state, level) in [
            ("starting", None),
            ("unknown", None),
            ("idle", Some(5)),
            ("running", Some(4)),
            ("waiting", Some(3)),
            ("stopped", Some(5)),
            ("failed", Some(2)),
        ] {
            let mut chat_unit = unit();
            chat_unit["transport"] = json!("chat");
            chat_unit["chatState"] = json!(chat_state);
            chat_unit["events"] = json!([]);
            assert_eq!(
                evaluate(json!({"sessions": [chat_unit]}), json!([])).level,
                level,
                "Fleet readiness must consume structured {chat_state}"
            );
        }
        assert_eq!(evaluate(json!({}), json!([])).level, Some(4));
        let mut idle_unit = unit();
        idle_unit["events"] =
            json!([{"id": "2", "kind": "completed", "at": "2026-10-21T17:59:30Z"}]);
        assert_eq!(
            evaluate(json!({"sessions": [idle_unit]}), json!([])).level,
            Some(5)
        );
        let mut quiet = unit();
        quiet["events"] = json!([]);
        assert_eq!(
            evaluate(json!({"sessions": [quiet]}), json!([])).level,
            None,
            "A live process is not confirmed execution"
        );
        let mut extra_host = base();
        extra_host["hosts"] = json!([
            {"id": "default", "name": "Primary", "connected": true},
            {"id": "secondary", "name": "Secondary", "connected": false},
        ]);
        extra_host["sessions"] = json!([idle_unit]);
        assert_eq!(
            fleet_readiness(Some(&extra_host), &[], now_ms()).level,
            None,
            "Unknown host blocks all-clear"
        );
    }

    #[test]
    fn spend_totals_deduplicate_and_stay_partial_honestly() {
        let mut unsupported = unit();
        unsupported["key"] = json!("default/tmux:hq-bbbbbbbbbbbb");
        unsupported["providerSessionId"] = json!("other");
        unsupported["telemetry"] = json!({"status": "unsupported"});
        let partial = evaluate(json!({"sessions": [unit(), unsupported]}), json!([]));
        assert_eq!(partial.cost_usd, Some(1.2));
        assert_eq!(partial.total_tokens, Some(500.0));
        assert!(partial.cost_partial);
        // Repeated provider conversation on one host counts once.
        let mut same_a = unit();
        same_a["key"] = json!("default/tmux:hq-bbbbbbbbbbbb");
        same_a["providerSessionId"] = json!("same");
        let mut same_b = unit();
        same_b["key"] = json!("default/tmux:hq-cccccccccccc");
        same_b["providerSessionId"] = json!("same");
        assert_eq!(
            evaluate(json!({"sessions": [unit(), same_a, same_b]}), json!([]),).cost_usd,
            Some(2.4),
            "Repeated provider session is counted once"
        );
        for invalid in [
            Value::Null,
            json!("2"),
            json!(f64::NAN),
            json!(f64::INFINITY),
            json!(-1),
        ] {
            let mut broken = unit();
            broken["telemetry"]["costUsd"] = invalid.clone();
            broken["telemetry"]["totalTokens"] = invalid;
            let result = evaluate(json!({"sessions": [broken]}), json!([]));
            assert_eq!(result.cost_usd, None);
            assert_eq!(result.total_tokens, None);
            assert!(result.cost_partial);
            assert!(result.tokens_partial);
        }
        let mut zero = unit();
        zero["telemetry"]["costUsd"] = json!(0);
        zero["telemetry"]["totalTokens"] = json!(0);
        let zero = evaluate(json!({"sessions": [zero]}), json!([]));
        assert_eq!(zero.cost_usd, Some(0.0));
        assert_eq!(zero.total_tokens, Some(0.0));
        assert!(!zero.cost_partial);
        for telemetry in [
            Value::Null,
            json!({"status": "stale"}),
            json!({"status": "reported", "sampledAt": null, "costUsd": 1.2, "totalTokens": 500}),
            json!({"status": "reported", "sampledAt": "2026-10-21T17:00:00Z", "costUsd": 1.2, "totalTokens": 500}),
        ] {
            let mut aged = unit();
            aged["telemetry"] = telemetry;
            assert_eq!(
                evaluate(json!({"sessions": [aged]}), json!([])).sampled_at,
                None
            );
        }
        let mut older = unit();
        older["key"] = json!("second");
        older["telemetry"]["sampledAt"] = json!("2026-10-21T17:59:00Z");
        let mut newest_unit = unit();
        newest_unit["key"] = json!("third");
        newest_unit["telemetry"]["sampledAt"] = json!("2026-10-21T17:59:50Z");
        assert_eq!(
            evaluate(json!({"sessions": [unit(), older, newest_unit]}), json!([]),)
                .sampled_at
                .as_deref(),
            Some("2026-10-21T17:59:50Z")
        );
        // The deployed reader bounds its spend pass at 1000 units.
        let bounded: Vec<Value> = (0..1001)
            .map(|index| {
                let mut row = unit();
                row["key"] = json!(format!("unit-{index}"));
                row
            })
            .collect();
        let bounded = evaluate(json!({"sessions": bounded}), json!([]));
        assert_eq!(bounded.observed, 1001);
        assert_eq!(bounded.reasons.len(), 20);
        assert_eq!(bounded.total_tokens, Some(500_000.0));
        assert!(bounded.cost_partial);
        assert!(bounded.tokens_partial);
    }

    #[test]
    fn freshness_windows_and_authoritative_idle_events() {
        for (offset, expected) in [
            (-120_000, Some(4)),
            (-120_001, None),
            (60_000, Some(4)),
            (60_001, None),
        ] {
            let mut window = unit();
            window["events"] = json!([{"kind": "tool_ok", "at": crate::attention_log::millis_to_iso(now_ms() + offset)}]);
            assert_eq!(
                evaluate(json!({"sessions": [window]}), json!([])).level,
                expected
            );
        }
        for at in [json!(""), json!("invalid"), Value::Null] {
            let mut stale = unit();
            stale["events"] = json!([{"kind": "tool_failed", "at": at}]);
            assert!(evaluate(json!({"sessions": [stale]}), json!([])).uncertain);
        }
        for kind in ["failed", "completed"] {
            let mut authoritative = unit();
            authoritative["events"] = json!([{"kind": kind, "at": "invalid"}]);
            assert_eq!(
                evaluate(json!({"sessions": [authoritative]}), json!([])).level,
                Some(5),
                "An authoritative idle event is not guessed from process age"
            );
        }
        // Structured chat reasons carry their own update time.
        for chat_state in ["waiting", "running"] {
            let mut chat_unit = unit();
            chat_unit["transport"] = json!("chat");
            chat_unit["chatState"] = json!(chat_state);
            chat_unit["updatedAt"] = json!("2026-10-21T17:59:30Z");
            chat_unit["events"] = json!([]);
            assert_eq!(
                evaluate(json!({"sessions": [chat_unit]}), json!([])).reasons[0]
                    .at
                    .as_deref(),
                Some("2026-10-21T17:59:30Z")
            );
        }
    }

    #[test]
    fn attention_alerts_and_disconnected_requests_shape_readiness() {
        let input_alert = || {
            json!({
                "id": "input",
                "sessionKey": "default/tmux:hq-aaaaaaaaaaaa",
                "title": "Decision",
                "detail": "Review question",
                "createdAt": "2026-10-21T17:59:30Z",
                "acknowledged": false,
                "kind": "input",
                "confidence": "confirmed",
            })
        };
        assert_eq!(
            evaluate(json!({"attention": [input_alert()]}), json!([])).level,
            Some(3)
        );
        for sessions in [
            json!([]),
            json!([{"key": "default/tmux:hq-aaaaaaaaaaaa", "hostId": "default", "provider": "claude", "kind": "managed", "title": "Active QA", "state": "live", "stale": true, "events": []}]),
            json!([{"key": "default/tmux:hq-aaaaaaaaaaaa", "hostId": "default", "provider": "claude", "kind": "managed", "title": "Active QA", "state": "exited", "events": []}]),
        ] {
            assert!(
                evaluate(
                    json!({"attention": [input_alert()], "sessions": sessions}),
                    json!([])
                )
                .uncertain
            );
        }
        for change in [
            json!({"acknowledged": true}),
            json!({"confidence": "inferred"}),
            json!({"requestId": "r"}),
        ] {
            let mut alert = input_alert();
            alert
                .as_object_mut()
                .unwrap()
                .extend(change.as_object().unwrap().clone());
            assert_eq!(
                evaluate(json!({"attention": [alert]}), json!([])).level,
                Some(4)
            );
        }
        for signature in [Value::Null, json!("manual:failure")] {
            let mut failed = input_alert();
            failed["kind"] = json!("failed");
            failed["signature"] = signature;
            assert!(evaluate(json!({"attention": [failed]}), json!([])).uncertain);
        }
        let mut looped = input_alert();
        looped["kind"] = json!("failed");
        looped["signature"] = json!("loop:fault");
        assert!(!evaluate(json!({"attention": [looped]}), json!([])).uncertain);
        let mut resolved = request(true);
        resolved["state"] = json!("resolved");
        assert_eq!(evaluate(json!({}), json!([resolved])).level, Some(4));
        assert!(
            evaluate(
                json!({"conflicts": [{"id": "order", "hostId": "absent", "detail": "Unknown host"}]}),
                json!([]),
            )
            .uncertain
        );
        // A request whose host is gone keeps the evidence partial.
        assert!(
            fleet_readiness(
                Some(&json!({"sessions": [], "hosts": [], "attention": []})),
                &[{
                    let mut disconnected = request(false);
                    disconnected["hostName"] = Value::Null;
                    disconnected["hostId"] = json!("host");
                    disconnected
                }],
                now_ms(),
            )
            .uncertain
        );
        // A confirmed input alert with no retained target stays uncertain.
        assert!(
            fleet_readiness(
                Some(&json!({"attention": [{"kind": "input", "confidence": "confirmed", "acknowledged": false, "sessionKey": "gone", "title": "Gone"}]})),
                &[],
                now_ms(),
            )
            .uncertain
        );
    }

    #[test]
    fn request_identity_and_created_at_shapes() {
        for created in [
            json!(f64::NAN),
            json!(1_792_605_600_000_i64),
            json!(1_792_605_600_i64),
        ] {
            let result = fleet_readiness(
                Some(&json!({"sessions": [], "hosts": [], "attention": []})),
                &[
                    json!({"state": "pending", "connected": true, "createdAt": created, "hostId": "host", "name": "unit"}),
                ],
                now_ms(),
            );
            assert_eq!(result.level, Some(3));
            assert_eq!(result.reasons[0].source, "host/unit");
            assert!(result.reasons[0].detail.starts_with("Tool permission"));
        }
        assert!(
            fleet_readiness(
                Some(&json!({"sessions": [], "hosts": [], "attention": []})),
                &[json!({"state": "pending", "connected": false, "hostId": "host", "name": "unit"})],
                now_ms(),
            )
            .uncertain,
            "A disconnected request keeps the evidence partial"
        );
        assert_eq!(fleet_readiness(Some(&json!({})), &[], now_ms()).level, None);
        assert!(
            fleet_readiness(
                Some(&json!({"conflicts": [{"id": "missing", "hostId": "missing"}]})),
                &[],
                now_ms(),
            )
            .uncertain
        );
    }

    #[test]
    fn elapsed_clock_matches_the_deployed_format() {
        let now = now_ms();
        assert_eq!(
            super::elapsed_clock(Some(&json!(now - 3_661_000)), now),
            "01:01:01"
        );
        assert_eq!(super::elapsed_clock(Some(&json!("bad")), now), "—");
        for start in [
            Value::Null,
            json!(0),
            json!(f64::NAN),
            json!(f64::INFINITY),
            json!(now + 1),
        ] {
            assert_eq!(super::elapsed_clock(Some(&start), now), "—");
        }
        assert_eq!(
            super::elapsed_clock(Some(&json!("2026-10-21T17:59:00Z")), now),
            "00:01:00"
        );
        assert_eq!(super::elapsed_clock(None, now), "—");
    }
}
