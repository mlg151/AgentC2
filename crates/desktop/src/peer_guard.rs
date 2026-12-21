//! The desktop's peer-sync apply guard (issue #105 review finding 3). A peer
//! projection may not remove, disable, or retarget a host that an active
//! terminal or chat depends on, and no projection may commit while cleanup or
//! a launch is mutating the workspace. Ownership is traced from the live
//! preview attachment slot, the live chat registry, and the cleanup runtime
//! on every check — not from a snapshot taken at install time, and not from
//! registry parity assumptions. When active ownership cannot be verified, the
//! affected route change is deferred instead of assumed idle; the peer
//! reconciler retries on a later tick, so deferring is safe whenever the
//! condition clears.
//!
//! The check samples live state at decision time: it does not serialize an
//! attachment that begins after the check — the same window the deployed
//! `saveSettings` has. The authoritative validation runs inside the store's
//! commit transaction against the projection that will actually install, and
//! route-changing projections that cannot be made stable fail closed rather
//! than racing.

use std::{collections::HashSet, io, sync::Arc};

use serde_json::Value;

use agentc2_core::{
    cleanup::CleanupService,
    companion_gateway::{ChatActivity, ChatHosts, Chats},
    peer_sync::{PeerApplyGuard, PeerSync},
    workspace_store::{SettingsSaveGuard, WorkspaceStore, host_port},
};

use crate::terminal::GuardView;

/// Who is actively using what, gathered synchronously at the moment the
/// guard is consulted.
pub(super) struct Ownership {
    /// A history cleanup or a session launch is in flight; `None` means the
    /// cleanup runtime lock was contended and the state cannot be verified.
    pub cleanup_settling: Option<bool>,
    /// The live chat registry's activity.
    pub chat: Vec<ChatActivity>,
    /// The preview attachment state: `None` when it cannot be verified.
    pub preview_attached: Option<bool>,
    /// Whether a terminal selection change is in flight or cannot be sampled.
    pub preview_opening: bool,
    /// The SSH route of the attached terminal, when remote.
    pub preview_route: Option<(String, u16)>,
    pub secondary_route: Option<(String, u16)>,
}

/// Build the guard over the live state handles and install it on `peer`.
/// Every query below is synchronous and non-blocking where the state is
/// lock-protected, so the guard can run on the reconciler thread without
/// holding workspace, settings, or cleanup locks across the check.
fn live_ownership(
    cleanup: Option<&Arc<CleanupService>>,
    chats: Option<&Arc<Chats>>,
    chat_hosts: Option<&Arc<ChatHosts>>,
    view: &GuardView,
) -> Ownership {
    let (primary, preview_route) = view.ownership();
    let (secondary, secondary_route) = view.secondary_ownership();
    Ownership {
        // Nonblocking: cleanup execution holds this lock while it resolves
        // routes through the workspace. Contention is unknown, never idle.
        cleanup_settling: cleanup.map_or(Some(false), |service| service.try_is_settling()),
        chat: chat_hosts.map_or_else(
            || chats.into_iter().map(|chats| chats.activity()).collect(),
            |hosts| hosts.activities(),
        ),
        preview_attached: primary.zip(secondary).map(|(a, b)| a || b),
        preview_opening: view.opening(),
        preview_route: preview_route.filter(|_| primary == Some(true)),
        secondary_route: secondary_route.filter(|_| secondary == Some(true)),
    }
}

pub(super) fn install(
    peer: &PeerSync,
    cleanup: Option<&Arc<CleanupService>>,
    chats: Option<&Arc<Chats>>,
    chat_hosts: Option<&Arc<ChatHosts>>,
    view: GuardView,
) {
    let cleanup = cleanup.cloned();
    let chats = chats.cloned();
    let chat_hosts = chat_hosts.cloned();
    let guard: Arc<PeerApplyGuard> = Arc::new(move |current: &Value, projected: &Value| {
        decide(
            current,
            projected,
            &live_ownership(cleanup.as_ref(), chats.as_ref(), chat_hosts.as_ref(), &view),
        )
    });
    peer.set_apply_guard(Some(guard));
}

/// Install the settings-save half of the same live ownership check on the
/// shared workspace store. Desktop IPC and the companion gateway already call
/// this store's shared save helper, so neither needs a parallel callback path.
pub(super) fn install_settings_save(
    store: &WorkspaceStore,
    cleanup: Option<&Arc<CleanupService>>,
    chats: Option<&Arc<Chats>>,
    chat_hosts: Option<&Arc<ChatHosts>>,
    view: GuardView,
) -> io::Result<()> {
    let cleanup = cleanup.cloned();
    let chats = chats.cloned();
    let chat_hosts = chat_hosts.cloned();
    let guard: SettingsSaveGuard = Arc::new(move |current: &Value, projected: &Value| {
        settings_decide(
            current,
            projected,
            &live_ownership(cleanup.as_ref(), chats.as_ref(), chat_hosts.as_ref(), &view),
        )
    });
    store.set_settings_save_guard(guard)
}

/// The commit-admission closure installed over the cleanup runtime (issue
/// #105 review r2 F4): defer while cleanup or a launch is in flight, and
/// fail closed when the runtime lock is contended. The check runs inside the
/// store's commit transaction, which already holds the workspace lock that
/// cleanup execution wants while it holds this one, so it must never block
/// on the cleanup lock — a real lease would replace this fence later.
pub(super) fn settling_admission(cleanup: Option<&Arc<CleanupService>>) -> Result<(), String> {
    let Some(service) = cleanup else {
        // No cleanup runtime is installed: there is nothing to fence over.
        return Ok(());
    };
    match service.try_is_settling() {
        Some(true) => Err("wait for history cleanup or a session launch to finish".to_owned()),
        Some(false) => Ok(()),
        None => {
            Err("cannot verify cleanup or launch state; deferring the peer projection".to_owned())
        }
    }
}

/// Decide whether `projected` may be installed over `current`. `Err(reason)`
/// defers the write; the reconciler retries once the condition clears.
pub(super) fn decide(
    current: &Value,
    projected: &Value,
    ownership: &Ownership,
) -> Result<(), String> {
    // Cleanup and launches mutate the same workspace sections a projection
    // commits; installing one inside that window could roll their writes
    // back, exactly as the deployed saveSettings refuses. A contended runtime
    // lock is unverifiable, not idle: fail closed rather than block (issue
    // #105 review r2 F4).
    match ownership.cleanup_settling {
        Some(true) => {
            return Err("wait for history cleanup or a session launch to finish".to_owned());
        }
        None => {
            return Err(
                "cannot verify cleanup or launch state; deferring the peer projection".to_owned(),
            );
        }
        Some(false) => {}
    }
    let affected = affected_hosts(current, projected);
    if affected.is_empty() {
        // No host route moved: session, tab, and attention projections do
        // not touch host ownership.
        return Ok(());
    }
    // Fail closed: an unverifiable owner is not an idle owner.
    if ownership.chat.contains(&ChatActivity::Busy)
        || ownership.preview_attached.is_none()
        || ownership.preview_opening
    {
        return Err(
            "cannot verify active session ownership; deferring the peer settings projection"
                .to_owned(),
        );
    }
    let protected = protected_hosts(current, ownership);
    for (id, verb) in &affected {
        if protected.contains(id) {
            return Err(format!(
                "host '{id}' is used by an active session; the projection would {verb} it"
            ));
        }
    }
    Ok(())
}

/// Deployed `saveSettings` ownership rule: cleanup and terminal opening block
/// every save; removing, disabling, or retargeting a host additionally requires
/// closing that host's terminal tabs or chat views. Name-only edits remain
/// allowed, and unknown ownership is never treated as idle.
fn settings_decide(
    current: &Value,
    projected: &Value,
    ownership: &Ownership,
) -> Result<(), String> {
    match ownership.cleanup_settling {
        Some(true) => {
            return Err("Wait for history cleanup before changing settings".to_owned());
        }
        None => {
            return Err("cannot verify cleanup or launch state; reload before saving".to_owned());
        }
        Some(false) => {}
    }
    if ownership.preview_opening {
        return Err("Wait for terminal connections before changing settings".to_owned());
    }
    let affected = affected_hosts(current, projected);
    if affected.is_empty() {
        return Ok(());
    }
    if ownership.chat.contains(&ChatActivity::Busy) || ownership.preview_attached.is_none() {
        return Err("cannot verify active session ownership; reload before saving".to_owned());
    }
    let terminal = terminal_protected_hosts(current, ownership);
    for (id, _) in affected {
        if terminal.contains(&id) {
            return Err(
                "Close this host’s terminal tabs on every device before changing its connection settings"
                    .to_owned(),
            );
        }
        if ownership
            .chat
            .iter()
            .any(|activity| matches!(activity, ChatActivity::Active(host) if host == &id))
        {
            return Err(
                "Close this host’s chat views on every device before changing its connection settings"
                    .to_owned(),
            );
        }
    }
    Ok(())
}

/// The hosts in `current` whose route the projection would remove, disable,
/// retarget, or make ambiguous by aliasing its endpoint.
fn affected_hosts(current: &Value, projected: &Value) -> Vec<(String, &'static str)> {
    let current_hosts = host_rows(current);
    let next_hosts = host_rows(projected);
    let mut affected = Vec::new();
    for host in current_hosts {
        let Some(id) = host_id(host) else { continue };
        let next = next_hosts
            .iter()
            .find(|other| host_id(other).as_deref() == Some(id.as_str()));
        match next {
            None => affected.push((id, "remove")),
            Some(next) => {
                if enabled(host) && !enabled(next) {
                    affected.push((id, "disable"));
                } else if route(host) != route(next) {
                    affected.push((id, "retarget"));
                } else if enabled(host)
                    && endpoint_count(current_hosts, host) == 1
                    && endpoint_count(next_hosts, next) > 1
                {
                    affected.push((id, "alias"));
                }
            }
        }
    }
    affected
}

/// Workspace hosts matching the preview's attached SSH route. Local hosts are
/// never shared, and an unverifiable route is not allowed to authorize a change.
fn terminal_protected_hosts(current: &Value, ownership: &Ownership) -> HashSet<String> {
    let mut protected = HashSet::new();
    if ownership.preview_attached != Some(true) {
        return protected;
    }
    for (target, port) in ownership
        .preview_route
        .iter()
        .chain(ownership.secondary_route.iter())
    {
        for host in host_rows(current) {
            if host.get("kind").and_then(Value::as_str) != Some("local")
                && host.get("target").and_then(Value::as_str) == Some(target.as_str())
                && host_port(host.get("port")) == Some(*port)
                && let Some(id) = host_id(host)
            {
                protected.insert(id);
            }
        }
    }
    protected
}

/// The hosts active sessions depend on: the chat registry's canonical host,
/// and any workspace host matching the preview's attached SSH route.
fn protected_hosts(current: &Value, ownership: &Ownership) -> HashSet<String> {
    let mut protected = terminal_protected_hosts(current, ownership);
    for activity in &ownership.chat {
        if let ChatActivity::Active(host) = activity {
            protected.insert(host.clone());
        }
    }
    protected
}

fn host_rows(settings: &Value) -> &[Value] {
    settings
        .get("hosts")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn host_id(host: &Value) -> Option<String> {
    host.get("id").and_then(Value::as_str).map(str::to_owned)
}

fn enabled(host: &Value) -> bool {
    // The deployed normalizer always writes a boolean; a missing field
    // reads as enabled rather than silently disabling a host.
    host.get("enabled").and_then(Value::as_bool).unwrap_or(true)
}

/// The route-defining fields of a host record. A change in any of them is a
/// retarget; name edits are not.
fn route(host: &Value) -> (Option<&str>, Option<&str>, Option<u16>) {
    (
        host.get("kind").and_then(Value::as_str),
        host.get("target").and_then(Value::as_str),
        host_port(host.get("port")),
    )
}

fn endpoint_count(hosts: &[Value], wanted: &Value) -> usize {
    let local = |host: &Value| host["kind"] == "local";
    let (_, target, port) = route(wanted);
    hosts
        .iter()
        .filter(|host| {
            let (_, their_target, their_port) = route(host);
            if local(wanted) {
                local(host)
            } else {
                !local(host) && (their_target, their_port) == (target, port)
            }
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn settings(hosts: Value) -> Value {
        json!({ "hosts": hosts })
    }

    fn ownership() -> Ownership {
        Ownership {
            cleanup_settling: Some(false),
            chat: vec![],
            preview_attached: Some(false),
            preview_opening: false,
            preview_route: None,
            secondary_route: None,
        }
    }

    fn one_host(id: &str, target: &str) -> Value {
        json!({ "id": id, "name": id, "target": target, "port": 22, "enabled": true })
    }

    #[test]
    fn cleanup_or_launch_in_flight_defers_any_projection() {
        let current = settings(json!([one_host("a", "a.invalid")]));
        let projected = settings(json!([one_host("a", "a.invalid")]));
        let mut owner = ownership();
        owner.cleanup_settling = Some(true);
        assert!(decide(&current, &projected, &owner).is_err());
    }

    #[test]
    fn an_unverifiable_cleanup_state_defers_any_projection() {
        // A contended cleanup runtime lock is not an idle lock: the guard
        // runs under the workspace commit lock and must fail closed instead
        // of blocking (issue #105 review r2 F4).
        let current = settings(json!([one_host("a", "a.invalid")]));
        let projected = settings(json!([one_host("a", "a.invalid")]));
        let mut owner = ownership();
        owner.cleanup_settling = None;
        assert!(decide(&current, &projected, &owner).is_err());
    }

    #[test]
    fn settling_admission_allows_an_absent_cleanup_service() {
        assert!(settling_admission(None).is_ok());
    }

    #[test]
    fn a_chat_host_cannot_be_removed_disabled_or_retargeted() {
        let current = settings(json!([one_host("chat-host", "chat.invalid")]));
        let removed = settings(Value::Array(Vec::new()));
        let disabled = settings(json!([{
            "id": "chat-host", "name": "chat-host", "target": "chat.invalid",
            "port": 22, "enabled": false,
        }]));
        let retargeted = settings(json!([one_host("chat-host", "elsewhere.invalid")]));
        let mut owner = ownership();
        owner.chat = vec![ChatActivity::Active("chat-host".to_owned())];
        for projected in [removed, disabled, retargeted] {
            let error = decide(&current, &projected, &owner).expect_err("must defer");
            assert!(error.contains("active session"), "{error}");
        }
    }

    #[test]
    fn an_alias_cannot_disconnect_any_active_chat_route() {
        let local = json!({ "id": "local", "kind": "local", "enabled": true });
        let remote = one_host("ssh", "ssh.invalid");
        let current = settings(json!([local, remote]));
        let mut owner = ownership();
        owner.chat = vec![
            ChatActivity::Active("local".to_owned()),
            ChatActivity::Active("ssh".to_owned()),
        ];
        let mut disabled_alias = one_host("alias", "ssh.invalid");
        disabled_alias["enabled"] = json!(false);
        let aliased = settings(json!([local, remote, disabled_alias]));
        assert!(
            decide(&current, &aliased, &owner)
                .unwrap_err()
                .contains("alias")
        );
        assert!(settings_decide(&current, &aliased, &owner).is_err());
        let added = settings(json!([local, remote, one_host("new", "elsewhere.invalid")]));
        assert!(settings_decide(&current, &added, &owner).is_ok());
    }

    #[test]
    fn an_attached_preview_route_protects_its_matching_host() {
        let current = settings(json!([
            one_host("ssh-host", "remote.invalid"),
            one_host("other", "other.invalid"),
        ]));
        let retargeted = settings(json!([
            one_host("ssh-host", "moved.invalid"),
            one_host("other", "other.invalid"),
        ]));
        let removed = settings(json!([one_host("other", "other.invalid")]));
        let mut owner = ownership();
        owner.preview_attached = Some(true);
        owner.preview_route = Some(("remote.invalid".to_owned(), 22));
        assert!(decide(&current, &retargeted, &owner).is_err());
        assert!(decide(&current, &removed, &owner).is_err());
        // The unmatched host is still free to change.
        let other_moved = settings(json!([
            one_host("ssh-host", "remote.invalid"),
            one_host("other", "moved.invalid"),
        ]));
        assert!(decide(&current, &other_moved, &owner).is_ok());
    }

    #[test]
    fn an_attached_local_preview_route_does_not_block_remote_routes() {
        let current = settings(json!([one_host("a", "a.invalid")]));
        let projected = settings(json!([one_host("a", "b.invalid")]));
        let mut owner = ownership();
        owner.preview_attached = Some(true);
        owner.preview_route = None;
        assert!(decide(&current, &projected, &owner).is_ok());
    }

    #[test]
    fn unverifiable_ownership_defers_route_changes_but_not_the_rest() {
        let current = settings(json!([one_host("a", "a.invalid")]));
        let moved = settings(json!([one_host("a", "b.invalid")]));
        let added = settings(json!([
            one_host("a", "a.invalid"),
            one_host("b", "b.invalid")
        ]));

        let mut busy = ownership();
        busy.chat = vec![ChatActivity::Busy];
        assert!(decide(&current, &moved, &busy).is_err());
        // No host route moved, so the busy registry cannot block it.
        assert!(decide(&current, &added, &busy).is_ok());

        let mut contended = ownership();
        contended.preview_attached = None;
        assert!(decide(&current, &moved, &contended).is_err());
        assert!(decide(&current, &added, &contended).is_ok());
    }

    #[test]
    fn unprotected_hosts_and_name_edits_still_apply() {
        let current = settings(json!([one_host("a", "a.invalid")]));
        let renamed = settings(json!([{
            "id": "a", "name": "renamed", "target": "a.invalid",
            "port": 22, "enabled": true,
        }]));
        let removed = settings(Value::Array(Vec::new()));
        let owner = ownership();
        assert!(decide(&current, &renamed, &owner).is_ok());
        assert!(decide(&current, &removed, &owner).is_ok());
    }

    #[test]
    fn settings_save_protects_active_terminal_and_chat_hosts() {
        let mut current = settings(json!([one_host("a", "a.invalid")]));
        current["hosts"][0]["port"] = json!("22");
        let projections = [
            settings(Value::Array(Vec::new())),
            settings(json!([{
                "id": "a", "name": "a", "target": "a.invalid",
                "port": 22, "enabled": false,
            }])),
            settings(json!([one_host("a", "moved.invalid")])),
        ];
        let chat_message =
            "Close this host’s chat views on every device before changing its connection settings";
        let terminal_message = "Close this host’s terminal tabs on every device before changing its connection settings";
        let mut owner = ownership();
        owner.chat = vec![ChatActivity::Active("a".to_owned())];
        for projected in &projections {
            assert_eq!(
                settings_decide(&current, projected, &owner).unwrap_err(),
                chat_message
            );
        }
        owner.chat.clear();
        owner.preview_attached = Some(true);
        owner.preview_route = Some(("a.invalid".to_owned(), 22));
        for projected in &projections {
            assert_eq!(
                settings_decide(&current, projected, &owner).unwrap_err(),
                terminal_message
            );
        }
        let renamed = settings(json!([{
            "id": "a", "name": "renamed", "target": "a.invalid",
            "port": 22, "enabled": true,
        }]));
        assert!(settings_decide(&current, &renamed, &owner).is_ok());
    }

    #[test]
    fn settings_save_fails_closed_for_opening_and_unknown_owners() {
        let current = settings(json!([one_host("a", "a.invalid")]));
        let moved = settings(json!([one_host("a", "moved.invalid")]));
        let mut owner = ownership();
        owner.preview_opening = true;
        assert_eq!(
            settings_decide(&current, &moved, &owner).unwrap_err(),
            "Wait for terminal connections before changing settings"
        );
        owner.preview_opening = false;
        owner.preview_attached = None;
        assert!(settings_decide(&current, &moved, &owner).is_err());
        owner.preview_attached = Some(false);
        owner.chat = vec![ChatActivity::Busy];
        assert!(settings_decide(&current, &moved, &owner).is_err());
        owner.chat.clear();
        owner.cleanup_settling = None;
        assert!(settings_decide(&current, &moved, &owner).is_err());
    }
}
