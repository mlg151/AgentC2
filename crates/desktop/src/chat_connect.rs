//! The desktop's ordinary chat entry point to the persistent worker: a narrow
//! IPC surface that establishes or recovers the worker on a selected local or
//! SSH host, resumes a session from the last applied cursor, and resolves an
//! uncertain submission by its original command ID.
//!
//! The worker implementation stays the deployed v1 bundle, driven by the
//! deployed `chat_remote` helper — locally, or over SSH with the deployed
//! strict, non-interactive, host-key-checking arguments. This surface is
//! read-only with respect to chat state: it never submits a command and never
//! auto-resubmits an uncertain one, so a reconnect resumes by cursor and
//! resolves by command ID instead of replaying. New mutations during a
//! reconnect belong to #98's chat RPCs and must not be issued while this
//! surface reports the worker as unavailable.

use std::{collections::BTreeMap, sync::OnceLock, time::Duration};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The host the persistent worker runs on. `Local` is this machine's deployed
/// worker directory; `Ssh` is a remote host reached with the deployed strict,
/// non-interactive SSH arguments (host-key checking on). Serializable so the
/// renderer can discover the app's selected host and route every chat
/// operation back through it.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
#[derive(Clone)]
pub enum ChatHost {
    Local,
    Ssh { target: String, port: u16 },
}

/// The deployed preparation-adjacent deadline for one helper exchange. A
/// bootstrap or a large history page must finish well inside this; a stall is
/// reported as uncertain delivery, never retried here.
const HELPER_TIMEOUT: Duration = Duration::from_secs(120);

/// SDK preparation is the one exchange allowed to run for minutes: the deployed
/// helper gives a `prepareProvider` capabilities call 300 s and service.cjs
/// budgets 330 s, so preparation gets its own longer deadline. A stall there is
/// still uncertain delivery, never retried here.
const PREPARE_TIMEOUT: Duration = Duration::from_secs(330);

/// The deployed helper source: `chat_remote.py` plus `remote.py`, concatenated
/// in the deployed order. Cached once per process. Available on every desktop
/// OS: the helper runs on the execution host, so an SSH desktop reaches a Linux
/// worker with the same source it would use locally.
fn helper() -> &'static str {
    static HELPER: OnceLock<String> = OnceLock::new();
    HELPER.get_or_init(|| {
        agentc2_host::chat_remote::helper_source(
            include_str!("../../../electron/chat_remote.py"),
            include_str!("../../../electron/remote.py"),
        )
    })
}

/// The deployed v1 worker bundle, embedded at build time from `electron/` so
/// the app offers exactly the worker it would run. Cached once per process.
fn worker_bundle() -> &'static BTreeMap<String, String> {
    static BUNDLE: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    BUNDLE.get_or_init(|| {
        let mut files = BTreeMap::new();
        files.insert(
            "chat_worker.py".to_string(),
            include_str!("../../../electron/chat_worker.py").to_string(),
        );
        files.insert(
            "chat_runtime.py".to_string(),
            include_str!("../../../electron/chat_runtime.py").to_string(),
        );
        files.insert(
            "chat_protocol.py".to_string(),
            include_str!("../../../electron/chat_protocol.py").to_string(),
        );
        files.insert(
            "chat_journal.py".to_string(),
            include_str!("../../../electron/chat_journal.py").to_string(),
        );
        files.insert(
            "chat_adapters.py".to_string(),
            include_str!("../../../electron/chat_adapters.py").to_string(),
        );
        files.insert(
            "chat-protocol.json".to_string(),
            include_str!("../../../electron/chat-protocol.json").to_string(),
        );
        files.insert(
            "chat_format.py".to_string(),
            include_str!("../../../electron/chat_format.py").to_string(),
        );
        files.insert(
            "chat_codex.py".to_string(),
            include_str!("../../../electron/chat_codex.py").to_string(),
        );
        files.insert(
            "chat_codex_schema.py".to_string(),
            include_str!("../../../electron/chat_codex_schema.py").to_string(),
        );
        files.insert(
            "chat-codex-schema.json".to_string(),
            include_str!("../../../electron/chat-codex-schema.json").to_string(),
        );
        files.insert(
            "chat_antigravity.py".to_string(),
            include_str!("../../../electron/chat_antigravity.py").to_string(),
        );
        files.insert(
            "chat_antigravity_cli.py".to_string(),
            include_str!("../../../electron/chat_antigravity_cli.py").to_string(),
        );
        files.insert(
            "chat_claude.py".to_string(),
            include_str!("../../../electron/chat_claude.py").to_string(),
        );
        files.insert(
            "chat_claude_history.py".to_string(),
            include_str!("../../../electron/chat_claude_history.py").to_string(),
        );
        files.insert(
            "chat_launcher.py".to_string(),
            include_str!("../../../electron/chat_launcher.py").to_string(),
        );
        files.insert(
            "chat_opencode.py".to_string(),
            include_str!("../../../electron/chat_opencode.py").to_string(),
        );
        files
    })
}

/// The deployed `sourceDigest` of the embedded bundle.
fn worker_digest() -> &'static str {
    static DIGEST: OnceLock<String> = OnceLock::new();
    DIGEST.get_or_init(|| {
        agentc2_host::worker_bundle::digest(
            worker_bundle()
                .iter()
                .map(|(name, text)| (name.as_str(), text.as_str())),
        )
    })
}

/// Build one deployed `chat` payload and run it through the helper on the
/// selected host. `offer_bundle` supplies the worker bundle so the helper can
/// bootstrap or upgrade; a read-only resume/receipt omits it and relies on the
/// worker `chat_worker_connect` already established. `timeout` bounds the whole
/// exchange. This compiles on every desktop OS: SSH reaches a Linux worker from
/// any desktop, while the local worker's directory, socket, and lifecycle are
/// the deployed Linux ones, so a local request is refused off Linux.
fn chat_request(
    host: &ChatHost,
    request: Value,
    offer_bundle: bool,
    timeout: Duration,
) -> Result<Value, String> {
    let files = worker_bundle();
    let payload = agentc2_host::chat_remote::chat_payload(
        &request,
        worker_digest(),
        if offer_bundle { Some(files) } else { None },
        true,
    )
    .map_err(|error| error.to_string())?;
    let invocation = match host {
        ChatHost::Ssh { target, port } => {
            agentc2_host::chat_remote::ssh_invocation(target, *port, &payload, helper())
                .map_err(|error| error.to_string())?
        }
        ChatHost::Local => {
            let local = cfg!(target_os = "linux")
                .then(|| agentc2_host::chat_remote::local_invocation(&payload, helper()));
            local.ok_or_else(|| "The local persistent chat worker requires Linux".to_string())?
        }
    };
    agentc2_host::chat_remote::run(&invocation, timeout, "Chat worker request failed", |_| {})
        .map_err(|error| error.to_string())
}

/// Run one chat request off the async executor: the helper exchange blocks on
/// a subprocess, exactly like the other preview IPC that uses `spawn_blocking`.
async fn run_chat(
    host: ChatHost,
    request: Value,
    offer_bundle: bool,
    timeout: Duration,
) -> Result<Value, String> {
    tauri::async_runtime::spawn_blocking(move || {
        chat_request(&host, request, offer_bundle, timeout)
    })
    .await
    .map_err(|_| "Chat worker request failed")?
}

/// Submit one v1 command to the worker on this host. The launch dialog's
/// structured-chat create uses this for its single create command; a lost
/// acknowledgement is resolved by receipt lookup, never resubmission.
pub(super) async fn submit_chat_command(host: ChatHost, request: Value) -> Result<Value, String> {
    run_chat(host, request, false, HELPER_TIMEOUT).await
}

/// Establish or recover the persistent worker on the selected host and report
/// its current health. This is the reconnect entry point: after it succeeds,
/// [`chat_worker_resume`] and [`chat_worker_receipt`] read from the worker.
#[tauri::command]
pub(super) async fn chat_worker_connect(host: ChatHost) -> Result<Value, String> {
    run_chat(
        host,
        json!({"protocolVersion": 1, "action": "health"}),
        true,
        HELPER_TIMEOUT,
    )
    .await
}

/// Resume a session's history from the last applied cursor (`after`). Read-only:
/// it never resubmits anything, so an interrupted turn is recovered from the
/// journal instead of being replayed.
#[tauri::command]
pub(super) async fn chat_worker_resume(
    host: ChatHost,
    session_id: String,
    after: i64,
    limit: u16,
) -> Result<Value, String> {
    if !agentc2_host::chat_protocol::session_id(&session_id) {
        return Err("Invalid chat session ID".into());
    }
    if after < 0 {
        return Err("Invalid chat resume cursor".into());
    }
    run_chat(
        host,
        json!({
            "protocolVersion": 1,
            "action": "history",
            "sessionId": session_id,
            "after": after,
            "limit": limit,
        }),
        false,
        HELPER_TIMEOUT,
    )
    .await
}

/// Resolve an uncertain submission by its original command ID. This is the only
/// way this surface touches a command whose delivery is unknown, and it is a
/// read: the command is never resent, so an `unknown` receipt stays `unknown`
/// until the worker's journal resolves it.
#[tauri::command]
pub(super) async fn chat_worker_receipt(
    host: ChatHost,
    command_id: String,
) -> Result<Value, String> {
    if !agentc2_host::chat_protocol::command_id(&command_id) {
        return Err("Invalid chat command ID".into());
    }
    run_chat(
        host,
        json!({"protocolVersion": 1, "action": "receipt", "commandId": command_id}),
        false,
        HELPER_TIMEOUT,
    )
    .await
}

/// Discover the worker's provider capability set and, optionally, prepare one
/// provider's SDK. Preparation is the bundle-bearing launch path: it offers the
/// worker bundle again — service.cjs `prepareLaunch` — so the helper can
/// bootstrap or upgrade under its shared bootstrap lock before `ensure_sdk`
/// runs, and it gets the deployed preparation deadline rather than the short
/// read deadline. The reply must be the full four-provider report set; a subset
/// or a repeated provider is rejected rather than treated as the provider set.
#[tauri::command]
pub(super) async fn chat_worker_capabilities(
    host: ChatHost,
    prepare_provider: Option<String>,
) -> Result<Value, String> {
    let (request, offer_bundle, timeout) = match prepare_provider.as_deref() {
        Some(provider) => {
            if !agentc2_host::chat_protocol::PROVIDERS.contains(&provider) {
                return Err("Unknown chat provider".into());
            }
            (
                json!({
                    "protocolVersion": 1,
                    "action": "capabilities",
                    "prepareProvider": provider,
                }),
                true,
                PREPARE_TIMEOUT,
            )
        }
        None => (
            json!({"protocolVersion": 1, "action": "capabilities"}),
            false,
            HELPER_TIMEOUT,
        ),
    };
    let result = run_chat(host, request, offer_bundle, timeout).await?;
    if !agentc2_host::chat_protocol::capabilities_response(&result) {
        return Err("Worker did not report the full provider capability set".into());
    }
    Ok(result)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn embedded_bundle_is_the_deployed_manifest() {
        let files = worker_bundle();
        assert_eq!(files.len(), agentc2_host::worker_bundle::FILES.len());
        for name in agentc2_host::worker_bundle::FILES {
            assert!(
                files.contains_key(name),
                "{name} missing from the embedded bundle"
            );
        }
    }

    #[test]
    fn embedded_digest_matches_the_canonical_bundle() {
        // The digest the app offers is the deployed sourceDigest of the exact
        // bytes embedded above, so a helper verifies it rather than guessing.
        let digest = worker_digest();
        assert_eq!(digest.len(), 64);
        assert!(
            digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
        assert_eq!(
            digest,
            agentc2_host::worker_bundle::digest(
                worker_bundle()
                    .iter()
                    .map(|(name, text)| (name.as_str(), text.as_str()))
            )
        );
    }

    #[test]
    fn ssh_host_is_selected_strictly_and_locals_never_ssh() {
        // A local request builds a python3 invocation with no SSH arguments;
        // the small payload rides argv after the `-` script argument.
        let payload = json!({"action": "chat"});
        let local = agentc2_host::chat_remote::local_invocation(&payload, helper());
        assert_eq!(local.binary, "python3");
        assert_eq!(local.args[0], "-");
        assert!(!local.args.iter().any(|arg| arg.starts_with("-o")));
        // An SSH request carries the deployed strict arguments, and an empty or
        // option-looking target is rejected rather than passed to ssh.
        let ssh =
            agentc2_host::chat_remote::ssh_invocation("user@example.com", 2222, &payload, helper())
                .unwrap();
        assert_eq!(ssh.binary, "ssh");
        assert!(ssh.args.contains(&"-o".to_string()));
        assert!(ssh.args.contains(&"StrictHostKeyChecking=yes".to_string()));
        assert!(agentc2_host::chat_remote::ssh_invocation("", 22, &payload, helper()).is_err());
        assert!(
            agentc2_host::chat_remote::ssh_invocation("-oProxy", 22, &payload, helper()).is_err()
        );
    }

    #[test]
    fn session_and_command_ids_are_validated_at_the_boundary() {
        assert!(agentc2_host::chat_protocol::session_id(
            "chat-00000000000000000000000000000001"
        ));
        assert!(!agentc2_host::chat_protocol::session_id("chat-nope"));
        assert!(agentc2_host::chat_protocol::command_id(
            "00000000-0000-0000-0000-000000000001"
        ));
        assert!(!agentc2_host::chat_protocol::command_id("nope"));
    }
}
