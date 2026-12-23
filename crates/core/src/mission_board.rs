//! Pure Mission Board reduction shared by the Rust desktop and Leptos UI.
//! The board is a projection of OpOrders, SPECOPS runs, live sessions, owned
//! worktrees, and attention; it never invents a launch or a session state.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MissionColumn {
    Backlog,
    InProgress,
    NeedsReview,
    Done,
}

pub const MISSION_COLUMNS: [MissionColumn; 4] = [
    MissionColumn::Backlog,
    MissionColumn::InProgress,
    MissionColumn::NeedsReview,
    MissionColumn::Done,
];

impl MissionColumn {
    pub fn label(self) -> &'static str {
        match self {
            Self::Backlog => "Backlog",
            Self::InProgress => "In Progress",
            Self::NeedsReview => "Needs Review",
            Self::Done => "Done",
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Backlog => "backlog",
            Self::InProgress => "in-progress",
            Self::NeedsReview => "needs-review",
            Self::Done => "done",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        MISSION_COLUMNS
            .into_iter()
            .find(|column| column.as_str() == value)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct MissionCard {
    pub id: String,
    pub kind: String,
    pub title: String,
    pub host_id: String,
    pub repository: String,
    pub operation_id: String,
    pub column: MissionColumn,
    pub order: Option<Value>,
    pub mission: Option<Value>,
    pub session: Option<Value>,
    pub worktree: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissionStatus {
    pub code: String,
    pub tone: String,
    pub label: String,
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn boolean(value: &Value, key: &str) -> bool {
    value.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn key(value: &Value) -> &str {
    let key = text(value, "key");
    if key.is_empty() {
        text(value, "id")
    } else {
        key
    }
}

fn host_id(value: &Value) -> String {
    let host = text(value, "hostId");
    if !host.is_empty() {
        return host.to_owned();
    }
    key(value)
        .split_once('/')
        .map_or_else(|| "local".to_owned(), |(host, _)| host.to_owned())
}

fn managed(value: &Value) -> bool {
    text(value, "kind") == "managed" || boolean(value, "managed")
}

fn operation(value: &Value) -> &str {
    let operation = text(value, "worktreeOperation");
    if !operation.is_empty() {
        return operation;
    }
    value
        .get("specops")
        .and_then(|specops| specops.get("id"))
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn repository(value: &Value) -> String {
    for field in ["repository", "repo", "cwd", "path"] {
        let value = text(value, field);
        if !value.is_empty() {
            return value.to_owned();
        }
    }
    String::new()
}

fn title(value: &Value, fallback: &str) -> String {
    let title = text(value, "title");
    if title.is_empty() {
        fallback.to_owned()
    } else {
        title.to_owned()
    }
}

fn attention_needed(session: &Value, attention: &[Value]) -> bool {
    let name = text(session, "id");
    attention.iter().any(|item| {
        (text(item, "session") == name || text(item, "sessionKey") == name)
            && !boolean(item, "acknowledged")
            && (text(item, "confidence") == "confirmed" || text(item, "kind") == "failed")
    })
}

/// OpOrder IDs are UUIDs in settings; the worktree protocol uses 32 hex
/// characters. Preserve those existing IDs, but derive every other identity
/// from the complete, unmodified ID rather than from a lossy hex filtering.
pub fn op_order_operation_id(id: &str) -> String {
    if id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return id.to_lowercase();
    }
    if let Ok(uuid) = uuid::Uuid::parse_str(id) {
        return uuid.simple().to_string();
    }
    let digest = Sha256::digest(id.as_bytes());
    digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<Vec<_>>()
        .join("")
}

fn find_worktree<'a>(worktrees: &'a [Value], host: &str, operation: &str) -> Option<&'a Value> {
    worktrees.iter().find(|worktree| {
        text(worktree, "operationId") == operation
            && (text(worktree, "hostId").is_empty() || text(worktree, "hostId") == host)
    })
}

fn find_sessions<'a>(
    sessions: &'a [Value],
    host: &str,
    operation: &str,
    mission: Option<&Value>,
) -> Vec<&'a Value> {
    sessions
        .iter()
        .filter(|session| {
            if !managed(session) || host_id(session) != host {
                return false;
            }
            if text(session, "worktreeOperation") == operation
                || (mission.is_some()
                    && session
                        .get("specops")
                        .and_then(|specops| specops.get("id"))
                        .and_then(Value::as_str)
                        == Some(operation))
            {
                return true;
            }
            let Some(mission) = mission else {
                return false;
            };
            mission
                .get("visits")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .any(|visit| {
                    let name = text(visit, "name");
                    !name.is_empty()
                        && (text(session, "id") == name
                            || key(session).ends_with(&format!(":{name}")))
                })
        })
        .collect()
}

fn signal(session: &Value, attention: &[Value]) -> MissionStatus {
    if attention_needed(session, attention) {
        return MissionStatus {
            code: "ATTENTION".into(),
            tone: "halt".into(),
            label: "Attention needed".into(),
        };
    }
    if boolean(session, "stale") || boolean(session, "missing") {
        return MissionStatus {
            code: "ATTENTION".into(),
            tone: "halt".into(),
            label: "Session needs attention".into(),
        };
    }
    let state = text(session, "state");
    if state == "exited" {
        if session.get("exitCode").and_then(Value::as_u64) == Some(0) {
            return MissionStatus {
                code: "STBY".into(),
                tone: "standby".into(),
                label: "Session exited cleanly".into(),
            };
        }
        return MissionStatus {
            code: "FAULT".into(),
            tone: "halt".into(),
            label: "Session exited with an error".into(),
        };
    }
    if state == "live" {
        let active = session
            .get("activity")
            .or_else(|| session.get("outputActivity"))
            .and_then(Value::as_array)
            .is_some_and(|samples| {
                samples
                    .iter()
                    .any(|sample| sample.as_u64().unwrap_or(0) > 0)
            });
        return MissionStatus {
            code: if active { "ENG" } else { "LIVE" }.into(),
            tone: "nominal".into(),
            label: if active {
                "Session has output activity".to_owned()
            } else {
                title(session, "Live session")
            },
        };
    }
    MissionStatus {
        code: "UNKNOWN".into(),
        tone: "unknown".into(),
        label: title(session, "Session unavailable"),
    }
}

fn session_column(session: &Value, worktree: Option<&Value>, attention: &[Value]) -> MissionColumn {
    let state = signal(session, attention);
    if state.code == "ATTENTION" || state.code == "FAULT" || state.code == "UNKNOWN" {
        return MissionColumn::NeedsReview;
    }
    let active = text(session, "state") != "exited" || state.code != "STBY";
    if active {
        return MissionColumn::InProgress;
    }
    if worktree
        .and_then(|worktree| worktree.get("status"))
        .and_then(|status| status.get("merged"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || (text(session, "state") == "exited"
            && session.get("exitCode").and_then(Value::as_u64) == Some(0))
    {
        return MissionColumn::Done;
    }
    MissionColumn::InProgress
}

fn mission_attention(mission: &Value) -> bool {
    text(mission, "state") == "halted" || !text(mission, "error").is_empty()
}

fn mission_terminal(mission: &Value) -> bool {
    matches!(text(mission, "state"), "completed" | "cancelled")
}

fn mission_in_flight(mission: &Value) -> bool {
    matches!(
        text(mission, "state"),
        "running" | "launching" | "advancing" | "publishing"
    )
}

fn mission_column(
    mission: &Value,
    session: Option<&Value>,
    worktree: Option<&Value>,
    attention: &[Value],
) -> MissionColumn {
    // A completed or cancelled run is finished. The engine records an
    // informational error on cancelled runs, and a lingering session must
    // not hold a finished run in progress; neither is a call for review.
    if mission_terminal(mission) {
        return MissionColumn::Done;
    }
    let review = !mission_in_flight(mission)
        && (text(mission, "stage").contains("review")
            || boolean(mission, "canResume")
            || boolean(mission, "canRetry"));
    if mission_attention(mission) || review {
        return MissionColumn::NeedsReview;
    }
    if let Some(session) = session {
        return session_column(session, worktree, attention);
    }
    if worktree
        .and_then(|worktree| worktree.get("status"))
        .and_then(|status| status.get("merged"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return MissionColumn::Done;
    }
    MissionColumn::InProgress
}

fn worktree_column(worktree: &Value) -> MissionColumn {
    let status = worktree.get("status").cloned().unwrap_or(Value::Null);
    if status
        .get("merged")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        MissionColumn::Done
    } else if status
        .get("active")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        MissionColumn::InProgress
    } else {
        MissionColumn::Backlog
    }
}

fn order_title(order: &Value) -> String {
    let repository = repository(order);
    let name = repository
        .split('/')
        .filter(|part| !part.is_empty())
        .next_back()
        .unwrap_or_else(|| text(order, "id"));
    format!("OpOrder · {name}")
}

fn mission_title(mission: &Value) -> String {
    let workflow = mission
        .get("workflow")
        .map(|workflow| text(workflow, "name"))
        .unwrap_or_default();
    let repo = if text(mission, "repo").is_empty() {
        text(mission, "repository")
    } else {
        text(mission, "repo")
    };
    format!("{workflow} · {repo}")
}

/// Build cards without claiming a session twice. Manual column overrides are
/// applied by the UI after this live projection.
pub fn mission_cards(
    settings: &Value,
    sessions: &[Value],
    missions: &[Value],
    worktrees: &[Value],
    attention: &[Value],
) -> Vec<MissionCard> {
    let mut cards = Vec::new();
    let mut claimed_sessions = BTreeSet::new();
    let mut claimed_operations = BTreeSet::new();
    for order in settings
        .get("opOrders")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let id = text(order, "id");
        let host = text(order, "hostId");
        let operation = op_order_operation_id(id);
        let order_worktree = find_worktree(worktrees, host, &operation).cloned();
        let found = find_sessions(sessions, host, &operation, None);
        let session_cards: Vec<Option<&Value>> = if found.is_empty() {
            vec![None]
        } else {
            found.into_iter().map(Some).collect()
        };
        for session in session_cards {
            let worktree = session
                .and_then(|session| find_worktree(worktrees, &host_id(session), &operation))
                .cloned()
                .or_else(|| order_worktree.clone());
            let column = session.map_or_else(
                || {
                    worktree
                        .as_ref()
                        .map_or(MissionColumn::Backlog, worktree_column)
                },
                |session| session_column(session, worktree.as_ref(), attention),
            );
            let card_id = format!(
                "oporder:{id}{}",
                session
                    .map(|session| format!(":{}", key(session)))
                    .unwrap_or_default()
            );
            cards.push(MissionCard {
                id: card_id,
                kind: "oporder".into(),
                title: session
                    .map(|session| title(session, &order_title(order)))
                    .unwrap_or_else(|| order_title(order)),
                host_id: host.to_owned(),
                repository: repository(order),
                operation_id: operation.clone(),
                column,
                order: Some(order.clone()),
                mission: None,
                session: session.cloned(),
                worktree,
            });
            if let Some(session) = session {
                claimed_sessions.insert(key(session).to_owned());
                claimed_operations.insert((host_id(session), operation.clone()));
            }
        }
        claimed_operations.insert((host.to_owned(), operation));
    }
    for mission in missions {
        let id = text(mission, "id");
        let host = text(mission, "hostId");
        let mission_worktree = find_worktree(worktrees, host, id).cloned();
        let found = find_sessions(sessions, host, id, Some(mission));
        let session_cards: Vec<Option<&Value>> = if found.is_empty() {
            vec![None]
        } else {
            found.into_iter().map(Some).collect()
        };
        for session in session_cards {
            let worktree = session
                .and_then(|session| {
                    let operation = operation(session);
                    find_worktree(
                        worktrees,
                        &host_id(session),
                        if operation.is_empty() { id } else { operation },
                    )
                })
                .cloned()
                .or_else(|| mission_worktree.clone());
            let column = mission_column(mission, session, worktree.as_ref(), attention);
            let card_id = format!(
                "specops:{id}{}",
                session
                    .map(|session| format!(":{}", key(session)))
                    .unwrap_or_default()
            );
            cards.push(MissionCard {
                id: card_id,
                kind: "specops".into(),
                title: session
                    .map(|session| title(session, &mission_title(mission)))
                    .unwrap_or_else(|| mission_title(mission)),
                host_id: host.to_owned(),
                repository: repository(mission),
                operation_id: id.to_owned(),
                column,
                order: None,
                mission: Some(mission.clone()),
                session: session.cloned(),
                worktree,
            });
            if let Some(session) = session {
                claimed_sessions.insert(key(session).to_owned());
                claimed_operations.insert((host_id(session), operation(session).to_owned()));
            }
        }
        claimed_operations.insert((host.to_owned(), id.to_owned()));
    }
    for session in sessions.iter().filter(|session| managed(session)) {
        if claimed_sessions.contains(key(session)) {
            continue;
        }
        let operation = operation(session);
        if operation.is_empty() {
            continue;
        }
        let host = host_id(session);
        let worktree = find_worktree(worktrees, &host, operation).cloned();
        let column = session_column(session, worktree.as_ref(), attention);
        cards.push(MissionCard {
            id: format!("worktree:{host}:{operation}:{}", key(session)),
            kind: "worktree".into(),
            title: title(session, key(session)),
            repository: repository(session),
            host_id: host.clone(),
            operation_id: operation.to_owned(),
            column,
            order: None,
            mission: None,
            session: Some(session.clone()),
            worktree,
        });
        claimed_sessions.insert(key(session).to_owned());
        claimed_operations.insert((host, operation.to_owned()));
    }
    for worktree in worktrees {
        let operation = text(worktree, "operationId");
        let host = host_id(worktree);
        if operation.is_empty()
            || text(worktree, "state") == "archived"
            || claimed_operations.contains(&(host.clone(), operation.to_owned()))
        {
            continue;
        }
        cards.push(MissionCard {
            id: format!("worktree:{host}:{operation}"),
            kind: "worktree".into(),
            title: title(
                worktree,
                if text(worktree, "branch").is_empty() {
                    operation
                } else {
                    text(worktree, "branch")
                },
            ),
            repository: repository(worktree),
            host_id: host.clone(),
            operation_id: operation.to_owned(),
            column: worktree_column(worktree),
            order: None,
            mission: None,
            session: None,
            worktree: Some(worktree.clone()),
        });
        claimed_operations.insert((host, operation.to_owned()));
    }
    cards
}

pub fn mission_status(card: &MissionCard, attention: &[Value]) -> MissionStatus {
    let terminal = card.mission.as_ref().is_some_and(mission_terminal);
    let mission_attention = card.mission.as_ref().is_some_and(mission_attention);
    if let Some(session) = &card.session {
        let state = signal(session, attention);
        if state.code == "ATTENTION" || mission_attention {
            return MissionStatus {
                code: "ATTENTION".into(),
                tone: "halt".into(),
                label: card
                    .mission
                    .as_ref()
                    .map(|mission| text(mission, "error"))
                    .filter(|error| !error.is_empty())
                    .unwrap_or("Mission needs attention")
                    .to_owned(),
            };
        }
        if text(session, "state") != "exited" || state.code != "STBY" {
            return state;
        }
    }
    if mission_attention {
        return MissionStatus {
            code: "ATTENTION".into(),
            tone: "halt".into(),
            label: card
                .mission
                .as_ref()
                .map(|mission| text(mission, "error"))
                .filter(|error| !error.is_empty())
                .unwrap_or("Mission needs attention")
                .to_owned(),
        };
    }
    if terminal {
        return MissionStatus {
            code: "DONE".into(),
            tone: "standby".into(),
            label: format!("Mission {}", text(card.mission.as_ref().unwrap(), "state")),
        };
    }
    if let Some(session) = &card.session {
        return signal(session, attention);
    }
    if let Some(mission) = &card.mission {
        let running = mission_in_flight(mission);
        return MissionStatus {
            code: if running { "ENG" } else { "LIVE" }.into(),
            tone: "nominal".into(),
            label: format!("SPECOPS stage {}", text(mission, "stage")),
        };
    }
    if card
        .worktree
        .as_ref()
        .and_then(|worktree| worktree.get("status"))
        .and_then(|status| status.get("active"))
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        return MissionStatus {
            code: "LIVE".into(),
            tone: "nominal".into(),
            label: "Owned worktree is active".into(),
        };
    }
    MissionStatus {
        code: "BACKLOG".into(),
        tone: "standby".into(),
        label: "Worktree has not been assigned a session".into(),
    }
}

pub fn op_order_create_input(order: &Value, worktree: Option<&Value>) -> Value {
    let operation = op_order_operation_id(text(order, "id"));
    let worktree_repository = worktree
        .map(repository)
        .filter(|repository| !repository.is_empty())
        .unwrap_or_else(|| repository(order));
    let provider = worktree
        .map(|worktree| text(worktree, "provider"))
        .filter(|provider| !provider.is_empty() && *provider != "terminal")
        .unwrap_or("codex");
    let transport = worktree
        .map(|worktree| text(worktree, "transport"))
        .filter(|transport| !transport.is_empty())
        .unwrap_or("chat");
    let title = worktree
        .map(|worktree| text(worktree, "title"))
        .filter(|title| !title.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| order_title(order));
    json!({
        "provider": provider,
        "transport": transport,
        "hostId": text(order, "hostId"),
        "cwd": worktree_repository,
        "title": title,
        "instructions": text(order, "instructions"),
        "roeProfile": "gated",
        "launchId": operation,
        "worktree": {
            "operationId": operation,
            "repository": worktree_repository,
            "baseRef": worktree.map(|worktree| text(worktree, "baseRef")).filter(|base| !base.is_empty()).unwrap_or("HEAD"),
            "slug": worktree.map(|worktree| text(worktree, "slug")).filter(|slug| !slug.is_empty()).unwrap_or("oporder")
        }
    })
}

pub fn recovery_action(card: &MissionCard) -> Option<(String, &'static str)> {
    let mission = card.mission.as_ref()?;
    if mission_terminal(mission) {
        return None;
    }
    if boolean(mission, "canResume") {
        Some((text(mission, "id").to_owned(), "resume"))
    } else if boolean(mission, "canRetry") {
        Some((text(mission, "id").to_owned(), "retry"))
    } else {
        None
    }
}

/// Acknowledgements suppress duplicate recovery/launch clicks until the
/// guarded work converges. Once the mission reaches a settled state — or the
/// launched session appears — the acknowledgement is spent, so a later
/// failure can be recovered again instead of staying hidden for the life of
/// the board.
pub fn prune_acknowledged(acked: &mut BTreeSet<String>, snapshot: &Value) {
    if acked.is_empty() {
        return;
    }
    let missions = snapshot.get("missions").and_then(Value::as_array);
    let sessions = snapshot.get("sessions").and_then(Value::as_array);
    acked.retain(|acked_operation| {
        let settled = missions.into_iter().flatten().any(|mission| {
            text(mission, "id") == acked_operation
                && matches!(
                    text(mission, "state"),
                    "launching"
                        | "running"
                        | "advancing"
                        | "publishing"
                        | "completed"
                        | "cancelled"
                )
        }) || sessions
            .into_iter()
            .flatten()
            .any(|session| managed(session) && operation(session) == acked_operation);
        !settled
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order() -> Value {
        json!({"id":"123e4567-e89b-12d3-a456-426614174000","hostId":"alpha","repository":"/srv/project","instructions":"Implement the reviewed OpOrder."})
    }

    fn session(operation: &str) -> Value {
        json!({"id":"hq-live","key":"alpha/tmux:hq-live","kind":"managed","hostId":"alpha","state":"live","title":"Live","worktreeOperation":operation,"cwd":"/worktrees/live"})
    }

    #[test]
    fn operation_ids_match_the_worktree_protocol() {
        assert_eq!(
            op_order_operation_id("123e4567-e89b-12d3-a456-426614174000"),
            "123e4567e89b12d3a456426614174000"
        );
        let fallback = op_order_operation_id("not-a-uuid");
        assert_eq!(fallback.len(), 32);
        assert!(fallback.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(
            op_order_operation_id("order-😀"),
            op_order_operation_id("order-😃")
        );
        assert_ne!(
            op_order_operation_id("order-a-b"),
            op_order_operation_id("order!a!b"),
            "distinct IDs must not collapse to the same filtered hex identity"
        );
    }

    #[test]
    fn live_attention_and_terminal_missions_have_distinct_columns_and_status() {
        let operation = op_order_operation_id(text(&order(), "id"));
        let live = session(&operation);
        let attention_session = json!({"id":"hq-attention","key":"alpha/tmux:hq-attention","kind":"managed","hostId":"alpha","state":"live","worktreeOperation":"c".repeat(32)});
        let attention = json!([{"session":"hq-attention","kind":"input","confidence":"confirmed","acknowledged":false}]);
        let mission = json!({"id":"d".repeat(32),"hostId":"alpha","repo":"owner/project","repository":"/srv/specops","state":"running","stage":"implement","error":"","workflow":{"name":"Issue to PR"},"canResume":false,"canRetry":false});
        let worktrees = json!([{"operationId":operation,"hostId":"alpha","repository":"/srv/project","status":{"owned":true,"active":false,"merged":false}}]);
        let cards = mission_cards(
            &json!({"opOrders":[order()]}),
            &[live, attention_session],
            &[mission],
            worktrees.as_array().unwrap(),
            attention.as_array().unwrap(),
        );
        let order_card = cards.iter().find(|card| card.kind == "oporder").unwrap();
        assert_eq!(order_card.column, MissionColumn::InProgress);
        assert_eq!(
            mission_status(order_card, attention.as_array().unwrap()).code,
            "LIVE"
        );
        let attention_card = cards
            .iter()
            .find(|card| {
                card.session
                    .as_ref()
                    .is_some_and(|session| text(session, "id") == "hq-attention")
            })
            .unwrap();
        assert_eq!(attention_card.column, MissionColumn::NeedsReview);
        assert_eq!(
            mission_status(attention_card, attention.as_array().unwrap()).code,
            "ATTENTION"
        );
        let mission_card = cards.iter().find(|card| card.kind == "specops").unwrap();
        assert_eq!(mission_card.column, MissionColumn::InProgress);
        assert_eq!(mission_status(mission_card, &[]).code, "ENG");
        let unknown = json!({"id":"hq-unknown","key":"alpha/tmux:hq-unknown","kind":"managed","hostId":"alpha","state":"starting","worktreeOperation":"e".repeat(32)});
        let unknown_cards = mission_cards(&json!({"opOrders":[]}), &[unknown], &[], &[], &[]);
        assert_eq!(unknown_cards[0].column, MissionColumn::NeedsReview);
        assert_eq!(mission_status(&unknown_cards[0], &[]).code, "UNKNOWN");
    }

    #[test]
    fn real_activity_and_in_flight_shapes_reduce_without_qualified_attention_keys() {
        let operation = "a".repeat(32);
        let mut active = session(&operation);
        active["activity"] = json!([0, 12, 0, 0, 0]);
        let cards = mission_cards(&json!({"opOrders": []}), &[active], &[], &[], &[]);
        assert_eq!(mission_status(&cards[0], &[]).code, "ENG");

        let mut local = session(&operation);
        local["key"] = json!("tmux:hq-live");
        local.as_object_mut().unwrap().remove("hostId");
        let cards = mission_cards(&json!({"opOrders": []}), &[local], &[], &[], &[]);
        assert_eq!(cards[0].host_id, "local");

        for state in ["launching", "advancing", "publishing"] {
            let mission = json!({"id":"d".repeat(32),"hostId":"alpha","state":state,"stage":"implement","canRetry":true});
            let cards = mission_cards(&json!({"opOrders": []}), &[], &[mission], &[], &[]);
            assert_eq!(cards[0].column, MissionColumn::InProgress, "{state}");
            assert_eq!(mission_status(&cards[0], &[]).code, "ENG", "{state}");
        }
    }

    #[test]
    fn only_oporders_can_launch_and_recovery_requires_an_active_mission() {
        let order = order();
        let operation = op_order_operation_id(text(&order, "id"));
        let input = op_order_create_input(&order, None);
        assert_eq!(input["launchId"], operation);
        assert_eq!(input["roeProfile"], "gated");
        assert_eq!(input["worktree"]["operationId"], operation);
        let card = MissionCard {
            id: "oporder".into(),
            kind: "oporder".into(),
            title: "order".into(),
            host_id: "alpha".into(),
            repository: "/srv/project".into(),
            operation_id: operation.clone(),
            column: MissionColumn::Backlog,
            order: Some(order),
            mission: None,
            session: None,
            worktree: Some(
                json!({"operationId":operation,"provider":"codex","state":"ready","repository":"/srv/project"}),
            ),
        };
        let mut specops = card;
        specops.kind = "specops".into();
        specops.mission = Some(json!({"id":"d".repeat(32),"state":"completed","canRetry":true}));
        assert!(recovery_action(&specops).is_none());
        specops.mission = Some(json!({"id":"d".repeat(32),"state":"halted","canRetry":true}));
        assert_eq!(recovery_action(&specops), Some(("d".repeat(32), "retry")));
    }

    #[test]
    fn terminal_missions_ignore_lingering_sessions_and_cancel_notices() {
        let operation = "d".repeat(32);
        let live = session(&operation);
        let completed = json!({"id": operation, "hostId": "alpha", "state": "completed", "stage": "done", "error": "", "canResume": false, "canRetry": true});
        let cancelled = json!({"id": "e".repeat(32), "hostId": "alpha", "state": "cancelled", "stage": "cancel", "error": "Routing cancelled; running units remain available for explicit stop."});
        let cards = mission_cards(
            &json!({"opOrders": []}),
            &[live],
            &[completed, cancelled],
            &[],
            &[],
        );
        let completed = cards
            .iter()
            .find(|card| text(card.mission.as_ref().unwrap(), "state") == "completed")
            .unwrap();
        assert_eq!(
            completed
                .session
                .as_ref()
                .map(|session| text(session, "state")),
            Some("live"),
            "the completed run keeps its lingering session on the card"
        );
        assert_eq!(completed.column, MissionColumn::Done);
        let cancelled = cards
            .iter()
            .find(|card| text(card.mission.as_ref().unwrap(), "state") == "cancelled")
            .unwrap();
        assert_eq!(cancelled.column, MissionColumn::Done);
    }

    #[test]
    fn acknowledgements_expire_once_the_guarded_work_converges() {
        let operation = "d".repeat(32);
        let mut acked = BTreeSet::from([operation.clone()]);
        let halted = json!({"missions": [{"id": operation, "state": "halted"}], "sessions": []});
        prune_acknowledged(&mut acked, &halted);
        assert_eq!(
            acked.len(),
            1,
            "an unsettled mission keeps its acknowledgement"
        );

        let running = json!({"missions": [{"id": operation, "state": "running"}], "sessions": []});
        prune_acknowledged(&mut acked, &running);
        assert!(
            acked.is_empty(),
            "a resumed mission spends its acknowledgement"
        );

        let mut acked = BTreeSet::from(["a".repeat(32)]);
        let launched = json!({
            "missions": [],
            "sessions": [{"kind": "managed", "worktreeOperation": "a".repeat(32)}],
        });
        prune_acknowledged(&mut acked, &launched);
        assert!(
            acked.is_empty(),
            "a launched session spends its acknowledgement"
        );
    }
}
