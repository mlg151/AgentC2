//! Desktop attention from the deployed session-hook event log.
//!
//! The hook writes at most 128 events per managed session under
//! `~/.cache/agent-hq/<session>/events.jsonl`. Events carry identifiers and
//! classifications only: no message text, tool input, or credentials. This
//! module reads that log and applies the deployed reducer's rules.

use std::{
    collections::HashSet,
    io::Read,
    path::{Path, PathBuf},
};

use serde::Deserialize;

pub const MAX_EVENTS: usize = 128;
pub const HOOK_ROOT: &str = ".cache/agent-hq";

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct HookEvent {
    pub id: String,
    pub kind: String,
    pub at: String,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub pane: Option<String>,
    #[serde(rename = "paneProcess", default)]
    pub pane_process: Option<String>,
    #[serde(default)]
    pub session: Option<String>,
    #[serde(default)]
    pub turn: Option<String>,
    #[serde(rename = "requestId", default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub tool: Option<String>,
    #[serde(rename = "failureSignature", default)]
    pub failure_signature: Option<String>,
    #[serde(rename = "failureLabel", default)]
    pub failure_label: Option<String>,
}

/// Events for one managed session, newest last. A missing or malformed log is
/// an empty list, exactly as the deployed reader treats it.
pub fn read_events(home: &Path, session: &str) -> Vec<HookEvent> {
    if !valid_session(session) {
        return Vec::new();
    }
    let path: PathBuf = home.join(HOOK_ROOT).join(session).join("events.jsonl");
    const MAX_LOG: u64 = 256 * 1024;
    if !path
        .symlink_metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_LOG)
    {
        return Vec::new();
    }
    let mut text = String::new();
    if !std::fs::File::open(&path)
        .and_then(|file| file.take(MAX_LOG + 1).read_to_string(&mut text))
        .is_ok_and(|size| size as u64 <= MAX_LOG)
    {
        return Vec::new();
    }
    decode_events(&text)
}

pub(crate) fn decode_events(text: &str) -> Vec<HookEvent> {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(MAX_EVENTS)..]
        .iter()
        .filter_map(|line| serde_json::from_str::<HookEvent>(line).ok())
        .collect()
}

/// Managed session names only; the log path is built from an untrusted name.
fn valid_session(session: &str) -> bool {
    !session.is_empty()
        && session.len() <= 80
        && session
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.:-".contains(&b))
        && !session.contains(':')
}

/// An attention candidate taken from one hook event. The deployed reducer
/// only raises `completed`, `failed`, and `input`; tool outcomes are recorded
/// but never wake the user.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub signature: String,
    pub kind: &'static str,
    pub detail: String,
    pub request_id: Option<String>,
    pub at: String,
    /// The provider the hook log names (`source`), carried onto inbox items.
    pub provider: Option<String>,
}

/// Apply the deployed reducer to one session's events after `cursor`, returning
/// the new candidates and the newest event id as the next cursor.
pub fn reduce(events: &[HookEvent], cursor: Option<&str>) -> (Vec<Candidate>, Option<String>) {
    let start = cursor
        .and_then(|cursor| events.iter().position(|event| event.id == cursor))
        .map(|index| index + 1)
        .unwrap_or(0);
    let mut seen = HashSet::new();
    let mut candidates = Vec::new();
    for event in &events[start..] {
        let kind = match event.kind.as_str() {
            "completed" => "completed",
            "failed" => "failed",
            "input" => "input",
            _ => continue,
        };
        if seen.insert(event.id.clone())
            && let Some(candidate) = candidate(event, kind)
        {
            candidates.push(candidate);
        }
    }
    let next = events.last().map(|event| event.id.clone());
    (candidates, next)
}

fn candidate(event: &HookEvent, kind: &'static str) -> Option<Candidate> {
    if event.id.is_empty() {
        return None;
    }
    // `hook:<id>` is the deployed signature for every event, failed ones
    // included: distinct failures may share a `failureSignature`, and using it
    // here would let one acknowledged failure suppress the next.
    let signature = format!("hook:{}", event.id);
    let detail = match kind {
        "completed" => {
            "The provider reported that its turn finished. Review the result in chat.".to_owned()
        }
        "failed" => event.failure_label.as_ref().map_or_else(
            || "The provider reported a failed turn.".to_owned(),
            |label| format!("The provider reported a failed turn ({label})."),
        ),
        _ => match (&event.tool, &event.request_id) {
            (Some(tool), _) => format!("The provider requested permission for {tool}."),
            (None, _) => "The provider reported an input or approval request.".to_owned(),
        },
    };
    Some(Candidate {
        signature,
        kind,
        detail,
        request_id: event.request_id.clone(),
        at: event.at.clone(),
        provider: event.source.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(id: &str, kind: &str) -> HookEvent {
        HookEvent {
            id: id.into(),
            kind: kind.into(),
            at: "2026-01-01T00:00:00Z".into(),
            source: Some("claude".into()),
            pane: None,
            pane_process: None,
            session: Some("s".into()),
            turn: Some("t".into()),
            request_id: None,
            tool: None,
            failure_signature: None,
            failure_label: None,
        }
    }

    #[test]
    fn reads_only_the_last_hundred_events_and_refuses_unsafe_session_names() {
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join(HOOK_ROOT).join("hq-012345abcdef");
        std::fs::create_dir_all(&directory).unwrap();
        let mut log = String::new();
        for index in 0..200 {
            log.push_str(&format!(
                "{{\"id\":\"e{index}\",\"kind\":\"working\",\"at\":\"2026-01-01T00:00:00Z\"}}\n"
            ));
        }
        log.push_str("not json\n");
        std::fs::write(directory.join("events.jsonl"), log).unwrap();
        let events = read_events(home.path(), "hq-012345abcdef");
        assert_eq!(events.len(), 127, "128 lines minus the malformed one");
        assert_eq!(events.first().unwrap().id, "e73");
        for unsafe_name in ["", "../escape", "a:b", "a b", &"a".repeat(81)] {
            assert!(
                read_events(home.path(), unsafe_name).is_empty(),
                "{unsafe_name:?}"
            );
        }
        assert!(read_events(home.path(), "hq-missing").is_empty());
    }

    #[test]
    fn only_completed_failed_and_input_raise_attention_after_the_cursor() {
        let events = vec![
            event("a", "working"),
            event("b", "completed"),
            event("c", "tool_ok"),
            event("d", "input"),
            event("e", "completed"),
        ];
        let (candidates, next) = reduce(&events, None);
        assert_eq!(
            candidates.iter().map(|c| c.kind).collect::<Vec<_>>(),
            ["completed", "input", "completed"]
        );
        assert_eq!(next.as_deref(), Some("e"));
        // The cursor skips everything up to and including it.
        let (after, next) = reduce(&events, Some("b"));
        assert_eq!(
            after.iter().map(|c| c.kind).collect::<Vec<_>>(),
            ["input", "completed"]
        );
        assert_eq!(next.as_deref(), Some("e"));
        // A cursor for an event that is no longer retained replays from the start
        // rather than silently dropping new events.
        let (replayed, _) = reduce(&events, Some("gone"));
        assert_eq!(replayed.len(), 3);
    }

    #[test]
    fn failure_signatures_and_permission_tools_come_through() {
        let mut failed = event("f", "failed");
        failed.failure_signature = Some("api:rate_limit".into());
        failed.failure_label = Some("Provider API rate_limit".into());
        let mut asked = event("g", "input");
        asked.request_id = Some("req-1".into());
        asked.tool = Some("Bash".into());
        let (candidates, _) = reduce(&[failed, asked], None);
        // The deployed signature is the stable event id even for failures, so
        // two events sharing `api:rate_limit` stay distinct.
        assert_eq!(candidates[0].signature, "hook:f");
        assert!(candidates[0].detail.contains("rate_limit"));
        assert_eq!(candidates[1].signature, "hook:g");
        assert_eq!(candidates[1].request_id.as_deref(), Some("req-1"));
        assert_eq!(
            candidates[1].detail,
            "The provider requested permission for Bash."
        );
        // Duplicate ids in the retained window notify once.
        let (unique, _) = reduce(&[event("h", "completed"), event("h", "completed")], None);
        assert_eq!(unique.len(), 1);
    }
}
