//! Pure logic for the isolated-worktree UI surfaces: the launch dialog's
//! worktree input, the diff drawer's live-refresh backoff, and the staleness
//! and confirmation rules the deployed drawer shows. Kept free of Leptos and
//! WASM types so `crates/ui/tests` can run it on the host, the same way
//! `situation.rs` is.

use serde_json::{Value, json};

/// The deployed dialog's slug sanitization: lowercase first (Unicode-wide,
/// exactly like the dialog's `toLowerCase()`), then letters, digits, and
/// hyphens survive and everything else becomes a hyphen, at most 40
/// characters.
pub fn sanitize_slug(value: &str) -> String {
    value
        .to_lowercase()
        .chars()
        .map(|ch| {
            if ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-' {
                ch
            } else {
                '-'
            }
        })
        .take(40)
        .collect()
}

/// The worktree object the launch request carries, mirroring the deployed
/// `worktree: { operationId, repository, baseRef, slug }`.
pub fn worktree_object(
    operation_id: &str,
    repository: &str,
    base_ref: &str,
    slug: &str,
    recover_sitrep: Option<&str>,
) -> Value {
    let mut object = json!({
        "operationId": operation_id,
        "repository": repository,
        "baseRef": base_ref,
        "slug": slug,
    });
    // The deployed dialog sends the flag only when set; an absent key and
    // false must not diverge on the recovery path.
    if let Some(digest) = recover_sitrep {
        object["recoverSitrep"] = json!(true);
        object["expectedSitrepRequestDigest"] = json!(digest);
    }
    object
}

pub fn sitrep_recovery_digest(record: &Value) -> Option<&str> {
    record["sitrepSource"].as_object()?;
    record["requestDigest"].as_str().filter(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// The deployed retry button: offered for a record that can still be
/// recovered, labelled by whether it carries a retained SitRep patch, and
/// disabled while an unowned record still claims a SitRep source.
pub fn retry_action(state: &str, sitrep_source: bool, owned: bool) -> Option<(&'static str, bool)> {
    if state != "ready" && state != "provisioning" {
        return None;
    }
    if sitrep_source && state != "ready" {
        return None;
    }
    Some((
        if sitrep_source {
            "Recover SitRep"
        } else {
            "Use for retry"
        },
        sitrep_source && !owned,
    ))
}

/// The deployed archive gate: only an owned, existing, inactive, clean, and
/// merged worktree can be archived from the dialog.
pub fn archive_enabled(
    owned: bool,
    exists: bool,
    active: bool,
    dirty: &Value,
    merged: &Value,
) -> bool {
    owned && exists && !active && dirty == &Value::Bool(false) && merged == &Value::Bool(true)
}

/// The deployed retry notice: the visible reason a retry re-enters the
/// dialog, including the SitRep recovery instructions.
pub fn retry_notice(sitrep_source: bool, has_instructions: bool) -> &'static str {
    if sitrep_source {
        "The reviewed SitRep patch is retained. Re-enter recipient instructions, review the target and source association, then recover this same worktree."
    } else if has_instructions {
        "Re-enter the original starting instructions before retrying this operation."
    } else {
        "Review the launch settings, then start this operation again."
    }
}

/// The deployed drawer's live-refresh backoff: 3 seconds after a clean load,
/// doubling after every failed attempt and capped at 30 seconds.
pub fn refresh_delay_ms(successful: bool, previous_ms: u64) -> u64 {
    if successful {
        3_000
    } else {
        (previous_ms * 2).min(30_000)
    }
}

/// The deployed drawer marks a review stale when the worktree moved
/// underneath it (a failed load, a disconnected session, or no operation
/// identity at all); the banner reads "Stale · refresh after reconnect".
pub fn stale_banner(stale: bool) -> Option<&'static str> {
    stale.then_some("Stale · refresh after reconnect")
}

/// The deployed hunk action gate: only actionable unstaged hunks of a
/// non-large, non-binary file can be staged or reverted.
pub fn hunk_actionable(hunk: &Value) -> bool {
    hunk.get("actionable").and_then(Value::as_bool) == Some(true)
}

/// The deployed drawer asks before discarding a reviewed hunk, and only
/// that hunk.
pub const REVERT_CONFIRMATION: &str = "Discard only this reviewed hunk?";

/// The deployed drawer's scope for every diff call: the session identity
/// plus the worktree operation it carries. An empty operation is never
/// sent; the drawer refuses to open instead.
pub fn diff_scope(name: &str, operation_id: &str) -> Value {
    json!({"name": name, "operationId": operation_id})
}

/// The deployed hunk-action payload: the scope plus the file, the hunk, the
/// reviewed revision the host re-checks, and the operation.
pub fn hunk_payload(
    scope: &Value,
    file_id: &str,
    revision: &str,
    hunk_id: &str,
    operation: &str,
) -> Value {
    let mut payload = scope.as_object().cloned().unwrap_or_default();
    payload.insert("fileId".into(), json!(file_id));
    payload.insert("revision".into(), json!(revision));
    payload.insert("hunkId".into(), json!(hunk_id));
    payload.insert("operation".into(), json!(operation));
    Value::Object(payload)
}
/// The deployed submit gate for an isolated launch: the repository, the
/// base ref, and a valid slug (lowercase, digits, and hyphens, starting
/// with an alphanumeric, at most 40 characters) are all required before
/// the dialog submits.
pub fn isolated_launch_ready(repository: &str, base_ref: &str, slug: &str) -> bool {
    !repository.is_empty()
        && !base_ref.is_empty()
        && !slug.is_empty()
        && slug.len() <= 40
        && slug
            .as_bytes()
            .first()
            .is_some_and(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
}
