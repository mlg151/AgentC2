//! Pure race/compare rules shared by the Leptos dialog and host regressions.
//! The durable worktree operations remain in the existing exercise backend.

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// Build the shared exercise request. The first two racers are required; the
/// third is optional, and a gap between racers is invalid rather than silently
/// launching a different configuration than the user saw.
#[expect(
    clippy::too_many_arguments,
    reason = "the race form has eight explicit fields at the JS boundary"
)]
pub fn create_request(
    title: &str,
    repository: &str,
    base_ref: &str,
    prompt: &str,
    test_command: &str,
    providers: &[&str],
    preset_ids: &[&str],
    roe_profiles: &[&str],
) -> Result<Value, String> {
    let count = if providers.len() == 3 && providers[2].is_empty() {
        2
    } else {
        providers.len()
    };
    if !(2..=3).contains(&providers.len())
        || providers.len() != preset_ids.len()
        || providers.len() != roe_profiles.len()
        || providers[..count]
            .iter()
            .any(|provider| provider.is_empty())
    {
        return Err("Choose two or three contestants".into());
    }
    Ok(json!({
        "title": title,
        "repository": repository,
        "baseRef": base_ref,
        "prompt": prompt,
        "testCommand": test_command,
        "contestants": providers[..count].iter().zip(&preset_ids[..count]).zip(&roe_profiles[..count]).map(|((provider, preset), roe)| {
            json!({"provider": provider, "presetId": preset, "roeProfile": roe})
        }).collect::<Vec<_>>(),
    }))
}

/// Read-only markers belong to exercise records, not their contestant rows.
pub fn race_editable(record: &Value, read_only: &[String], editable: bool) -> bool {
    editable
        && record["state"] != "cancelled"
        && !read_only
            .iter()
            .any(|id| record["id"].as_str() == Some(id.as_str()))
}

/// Combine each contestant's durable verification evidence with its latest
/// inspected patch. A stale inspection is not allowed to masquerade as a new
/// verification result: the evidence revision and inspection revision are both
/// exposed to the view.
pub fn comparison_rows(record: &Value, inspections: &BTreeMap<String, Value>) -> Vec<Value> {
    record["contestants"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|contestant| {
            let id = contestant["id"].as_str().unwrap_or_default();
            let inspection = inspections.get(id);
            let evidence = &contestant["evidence"];
            let saved = evidence["revision"].as_str().filter(|revision| {
                inspection
                    .and_then(|snapshot| snapshot["revision"].as_str())
                    .is_none_or(|current| current == *revision)
            });
            let test = if saved.is_some() {
                evidence["test"].clone()
            } else {
                inspection.map(|snapshot| snapshot["test"].clone()).unwrap_or(Value::Null)
            };
            json!({
                "id": id,
                "provider": contestant["provider"],
                "state": contestant["state"],
                "name": contestant["name"],
                "error": contestant["error"],
                "markedComplete": contestant["markedComplete"] == true,
                "checking": evidence["checking"].is_string(),
                "patch": inspection.map(|snapshot| snapshot["patch"].clone()).unwrap_or(Value::Null),
                "patchBytes": inspection.map(|snapshot| snapshot["patchBytes"].clone()).unwrap_or(Value::Null),
                "patchTruncated": inspection.map(|snapshot| snapshot["patchTruncated"].clone()).unwrap_or(Value::Null),
                "warnings": inspection.map(|snapshot| snapshot["warnings"].clone()).unwrap_or_else(|| json!([])),
                "untracked": inspection.map(|snapshot| snapshot["untracked"].clone()).unwrap_or_else(|| json!([])),
                "active": inspection.map(|snapshot| snapshot["active"].clone()).unwrap_or(Value::Null),
                "headCommit": inspection.map(|snapshot| snapshot["headCommit"].clone()).unwrap_or(Value::Null),
                "revision": inspection.map(|snapshot| snapshot["revision"].clone()).unwrap_or(Value::Null),
                "evidenceRevision": evidence["revision"].clone(),
                "test": test,
            })
        })
        .collect()
}

/// Archive requests are only planned after an applied promotion. The backend
/// still performs the authoritative owned/inactive/clean/merged checks; this
/// function merely avoids offering archive for active racers or the winner.
pub fn loser_archive_requests(record: &Value, inspections: &BTreeMap<String, Value>) -> Vec<Value> {
    if record["promotion"]["applied"] != true {
        return Vec::new();
    }
    let winner = record["promotion"]["contestantId"].as_str();
    record["contestants"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|contestant| {
            let id = contestant["id"].as_str()?;
            if Some(id) == winner {
                return None;
            }
            let snapshot = inspections.get(id)?;
            if snapshot["active"] != false {
                return None;
            }
            let head = snapshot["headCommit"].as_str()?;
            Some(json!({"id": record["id"], "contestantId": id, "headCommit": head}))
        })
        .collect()
}
