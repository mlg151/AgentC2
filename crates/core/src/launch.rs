//! Launch preflight for the writable lifecycle, mirroring the validation half of
//! the deployed `createSession`. It decides whether a launch request is legal
//! without contacting a host; the worker still owns acceptance and dispatch.

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const PROVIDERS: [&str; 5] = ["codex", "claude", "antigravity", "opencode", "terminal"];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchRequest {
    pub provider: String,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub preset_id: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    /// A worktree launch must name an owned operation.
    #[serde(default)]
    pub worktree: Option<Value>,
    /// An existing background agent keeps its original permission mode.
    #[serde(default)]
    pub roe_profile: Option<String>,
    /// 32 lowercase hex characters when supplied.
    #[serde(default)]
    pub launch_id: Option<String>,
}

/// A preset as the launch rules need it; `command`/`args` detect a custom CLI.
#[derive(Debug, Deserialize)]
pub struct Preset {
    pub id: String,
    pub provider: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: String,
}

pub fn resolve<'a>(request: &LaunchRequest, presets: &'a [Preset]) -> Result<&'a Preset, String> {
    let preset = match &request.preset_id {
        None => return Err("Launch preset is required for a non-terminal session".into()),
        Some(id) => presets
            .iter()
            .find(|preset| &preset.id == id && preset.provider == request.provider)
            .ok_or("Launch preset is unavailable")?,
    };
    Ok(preset)
}

pub fn validate(request: &LaunchRequest) -> Result<(), String> {
    if !PROVIDERS.contains(&request.provider.as_str()) {
        return Err("Invalid provider".into());
    }
    if let Some(transport) = &request.transport
        && !matches!(transport.as_str(), "chat" | "terminal")
    {
        return Err("Invalid session transport".into());
    }
    let is_terminal = request.provider == "terminal";
    if is_terminal
        && (request.preset_id.is_some()
            || request.conversation_id.is_some()
            || request.agent_id.is_some()
            || request.instructions.is_some())
    {
        return Err("Terminal sessions do not accept agent launch options".into());
    }
    if let Some(agent_id) = &request.agent_id
        && request.roe_profile.is_some()
    {
        let _ = agent_id;
        return Err("An existing background agent keeps its original permission mode".into());
    }
    if let Some(launch_id) = &request.launch_id
        && !(launch_id.len() == 32
            && launch_id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    {
        return Err("Invalid launch ID".into());
    }
    if request.worktree.is_some() {
        return Err("Isolated task launches are not available in the preview".into());
    }
    Ok(())
}

/// The transport a launch must use: a custom command or an existing background
/// agent forces terminal mode, which the deployed selection logic enforces.
pub fn transport(request: &LaunchRequest, preset: Option<&Preset>) -> &'static str {
    let custom = preset.is_some_and(|preset| {
        !preset.args.trim().is_empty()
            || preset.command
                != if request.provider == "antigravity" {
                    "agy"
                } else {
                    request.provider.as_str()
                }
    });
    let forced = request.provider == "terminal" || request.agent_id.is_some() || custom;
    if forced || request.transport.as_deref() == Some("terminal") {
        "terminal"
    } else {
        "chat"
    }
}

#[derive(Debug, Serialize)]
pub struct Plan {
    /// The transport the host will actually use.
    pub transport: &'static str,
    /// A custom command or existing agent requested chat, which is impossible.
    pub conflict: bool,
}

/// What the preview would ask for, plus whether the request contradicts itself.
pub fn plan(request: &LaunchRequest, preset: Option<&Preset>) -> Result<Plan, String> {
    validate(request)?;
    let transport = transport(request, preset);
    Ok(Plan {
        transport,
        conflict: request.transport.as_deref() == Some("chat") && transport != "chat",
    })
}

/// A provider capability report, as the worker's `capabilities` action returns it.
#[derive(Debug, Deserialize)]
pub struct Capability {
    pub provider: String,
    pub status: String,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Refuse a structured-chat launch for a provider the worker has not verified,
/// with the deployed wording so the user is told what to do instead. Terminal
/// launches are never blocked by a capability verdict.
pub fn require_chat_capability(
    provider: &str,
    transport: &str,
    reports: &[Capability],
) -> Result<(), String> {
    if transport != "chat" {
        return Ok(());
    }
    let report = reports.iter().find(|report| report.provider == provider);
    match report {
        Some(report) if report.status == "supported" => Ok(()),
        other => {
            let reason = other
                .and_then(|report| report.reason.as_deref())
                .filter(|reason| !reason.is_empty())
                .unwrap_or("Structured chat is unavailable");
            Err(format!(
                "{reason}. Select Terminal in the launch dialog to use the existing CLI flow."
            ))
        }
    }
}

/// A chat create command built from a validated launch plan. The worker still
/// owns acceptance, deduplication, and dispatch; this only assembles the v1
/// shape so the caller cannot invent fields the worker would reject.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCommand {
    #[serde(rename = "protocolVersion")]
    pub protocol_version: u8,
    pub command_id: String,
    pub operation: &'static str,
    pub payload: CreatePayload,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePayload {
    pub provider: String,
    pub cwd: String,
    pub title: String,
    pub roe_profile: String,
    pub managed_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

/// Everything a chat create needs once the plan is known to be legal.
pub struct CreateInput {
    pub request: LaunchRequest,
    pub cwd: String,
    pub title: String,
    pub roe_profile: String,
    pub model: Option<String>,
    /// 16 random bytes; the managed name is derived from them.
    pub launch_id: [u8; 16],
}

/// The same v4 layout the deployed renderer's `chatCommandId` builds:
/// version 4 in byte 6 and the RFC 4122 variant in byte 8.
fn uuid_from(bytes: [u8; 16]) -> String {
    let mut b = bytes;
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    let hex: String = b.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn managed_name(launch_id: [u8; 16]) -> String {
    let hex: String = launch_id.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("hq-{}", &hex[..12])
}

/// Build the v1 create command, refusing anything the worker would reject:
/// only the chat transport and only a non-terminal provider.
pub fn create_command(input: CreateInput) -> Result<CreateCommand, String> {
    validate(&input.request)?;
    if input.request.provider == "terminal" {
        return Err("Terminal sessions are launched on the host, not through chat".into());
    }
    let plan = plan(&input.request, None)?;
    if plan.transport != "chat" {
        return Err(format!(
            "{} launches are not available through chat",
            plan.transport
        ));
    }
    if !input.cwd.starts_with('/') || input.cwd.is_empty() || input.cwd.len() > 4096 {
        return Err("Invalid working directory".into());
    }
    if input.title.encode_utf16().count() > 100 || input.title.contains('\0') {
        return Err("Invalid session title".into());
    }
    if !matches!(
        input.roe_profile.as_str(),
        "full" | "gated" | "provider-default"
    ) {
        return Err("Invalid permission mode".into());
    }
    let command_id = uuid_from(input.launch_id);
    Ok(CreateCommand {
        protocol_version: 1,
        command_id,
        operation: "create",
        payload: CreatePayload {
            provider: input.request.provider.clone(),
            cwd: input.cwd,
            title: input.title,
            roe_profile: input.roe_profile,
            managed_name: managed_name(input.launch_id),
            model: input.model.filter(|model| !model.is_empty()),
            instructions: input
                .request
                .instructions
                .clone()
                .filter(|text| !text.trim().is_empty()),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(provider: &str) -> LaunchRequest {
        LaunchRequest {
            provider: provider.into(),
            transport: None,
            preset_id: None,
            conversation_id: None,
            agent_id: None,
            instructions: None,
            worktree: None,
            roe_profile: None,
            launch_id: None,
        }
    }

    #[test]
    fn an_existing_agent_keeps_its_permission_mode_and_the_launch_id_is_hex() {
        let mut agent = request("codex");
        agent.agent_id = Some("agent-1".into());
        agent.roe_profile = Some("gated".into());
        assert_eq!(
            validate(&agent),
            Err("An existing background agent keeps its original permission mode".into())
        );
        // Without a permission mode the agent launch is fine.
        agent.roe_profile = None;
        assert!(validate(&agent).is_ok());
        // A launch id must be exactly 32 lowercase hex characters.
        let mut identified = request("codex");
        for (id, ok) in [
            ("0123456789abcdef0123456789abcdef", true),
            ("0123456789ABCDEF0123456789ABCDEF", false),
            ("0123456789abcdef", false),
            ("0123456789abcdef0123456789abcde", false),
            ("0123456789abcdef0123456789abcdeg", false),
        ] {
            identified.launch_id = Some(id.into());
            assert_eq!(validate(&identified).is_ok(), ok, "{id}");
        }
        identified.launch_id = None;
        assert!(validate(&identified).is_ok());
    }

    #[test]
    fn an_unverified_provider_cannot_launch_structured_chat() {
        let reports: Vec<Capability> = serde_json::from_value(serde_json::json!([
            {"provider": "opencode", "status": "unverified",
             "reason": "Structured adapter has not been verified for this provider/version; use terminal mode"},
            {"provider": "codex", "status": "supported", "reason": null},
        ]))
        .unwrap();
        // The deployed refusal, with its instruction to use terminal mode.
        assert_eq!(
            require_chat_capability("opencode", "chat", &reports).unwrap_err(),
            "Structured adapter has not been verified for this provider/version; use terminal mode. Select Terminal in the launch dialog to use the existing CLI flow."
        );
        assert!(require_chat_capability("codex", "chat", &reports).is_ok());
        // An unknown provider and a missing reason both fall back cleanly.
        assert_eq!(
            require_chat_capability("claude", "chat", &reports).unwrap_err(),
            "Structured chat is unavailable. Select Terminal in the launch dialog to use the existing CLI flow."
        );
        // Terminal launches are never blocked by a capability verdict.
        assert!(require_chat_capability("opencode", "terminal", &reports).is_ok());
        // The deployed probe's own wording, captured from a host running
        // opencode v2.3.2, must pass through unchanged.
        let real: Vec<Capability> = serde_json::from_slice(include_bytes!(
            "../../host/tests/fixtures/opencode-unverified.json"
        ))
        .unwrap();
        let refusal = require_chat_capability("opencode", "chat", &real).unwrap_err();
        assert!(
            refusal.starts_with("Structured adapter has not been verified for this provider/version; use terminal mode."),
            "{refusal}"
        );
    }

    #[test]
    fn refuses_unknown_providers_transports_and_terminal_agent_options() {
        assert_eq!(validate(&request("vim")), Err("Invalid provider".into()));
        let mut bad_transport = request("codex");
        bad_transport.transport = Some("carrier-pigeon".into());
        assert_eq!(
            validate(&bad_transport),
            Err("Invalid session transport".into())
        );
        let mut terminal = request("terminal");
        terminal.instructions = Some("do things".into());
        assert_eq!(
            validate(&terminal),
            Err("Terminal sessions do not accept agent launch options".into())
        );
        let mut isolated = request("codex");
        isolated.worktree = Some(serde_json::json!({"slug": "x"}));
        assert!(validate(&isolated).is_err());
        assert!(validate(&request("terminal")).is_ok());
    }

    #[test]
    fn presets_must_exist_and_match_the_provider() {
        let presets = vec![Preset {
            id: "codex".into(),
            provider: "codex".into(),
            command: "codex".into(),
            args: String::new(),
        }];
        let mut missing = request("codex");
        assert!(validate(&missing).is_ok());
        assert!(resolve(&missing, &presets).is_err());
        missing.preset_id = Some("codex".into());
        assert_eq!(resolve(&missing, &presets).unwrap().command, "codex");
        let mut wrong = request("claude");
        wrong.preset_id = Some("codex".into());
        assert_eq!(
            resolve(&wrong, &presets).unwrap_err(),
            "Launch preset is unavailable"
        );
    }

    #[test]
    fn builds_a_v1_create_command_the_worker_accepts() {
        let mut request = request("codex");
        request.preset_id = Some("codex".into());
        request.instructions = Some("Do the thing".into());
        let command = create_command(CreateInput {
            request,
            cwd: "/work".into(),
            title: "Rust client".into(),
            roe_profile: "gated".into(),
            model: Some("candidate".into()),
            launch_id: [0xab; 16],
        })
        .unwrap();
        let value = serde_json::to_value(&command).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "protocolVersion": 1,
                "commandId": "abababab-abab-4bab-abab-abababababab",
                "operation": "create",
                "payload": {
                    "provider": "codex", "cwd": "/work", "title": "Rust client",
                    "roeProfile": "gated", "managedName": "hq-abababababab",
                    "model": "candidate", "instructions": "Do the thing",
                },
            })
        );
    }

    #[test]
    fn derives_command_ids_exactly_like_the_deployed_renderer() {
        // `chatCommandId` in the deployed renderer sets version 4 in byte 6 and
        // the RFC 4122 variant in byte 8. These are the vectors checked against
        // that algorithm; a different derivation would send ids it cannot match.
        for (bytes, expected) in [
            ([0x00; 16], "00000000-0000-4000-8000-000000000000"),
            ([0xff; 16], "ffffffff-ffff-4fff-bfff-ffffffffffff"),
            ([0x7f; 16], "7f7f7f7f-7f7f-4f7f-bf7f-7f7f7f7f7f7f"),
        ] {
            assert_eq!(uuid_from(bytes), expected);
        }
        // The high bits of the version byte are always masked off.
        let mut bytes = [0; 16];
        bytes[6] = 0x3c;
        bytes[8] = 0x11;
        let derived = uuid_from(bytes);
        assert_eq!(&derived[14..16], "4c");
        assert_eq!(&derived[19..21], "91");
    }

    #[test]
    fn refuses_create_requests_the_worker_would_reject() {
        let base = || CreateInput {
            request: request("codex"),
            cwd: "/work".into(),
            title: "T".into(),
            roe_profile: "full".into(),
            model: None,
            launch_id: [1; 16],
        };
        // Terminal sessions never go through chat create.
        let mut terminal = base();
        terminal.request = request("terminal");
        assert!(create_command(terminal).is_err());
        let mut relative = base();
        relative.cwd = "work".into();
        assert_eq!(
            create_command(relative).unwrap_err(),
            "Invalid working directory"
        );
        let mut long_title = base();
        long_title.title = "\u{1F9EA}".repeat(51);
        assert_eq!(
            create_command(long_title).unwrap_err(),
            "Invalid session title"
        );
        let mut nul = base();
        nul.title = "bad\0title".into();
        assert!(create_command(nul).is_err());
        let mut roe = base();
        roe.roe_profile = "root".into();
        assert_eq!(create_command(roe).unwrap_err(), "Invalid permission mode");
        // Empty model and whitespace-only instructions are omitted, not sent.
        let mut blank = base();
        blank.model = Some(String::new());
        blank.request.instructions = Some("   ".into());
        let value = serde_json::to_value(create_command(blank).unwrap()).unwrap();
        assert!(value["payload"].get("model").is_none());
        assert!(value["payload"].get("instructions").is_none());
    }

    #[test]
    fn custom_commands_and_background_agents_force_terminal_transport() {
        let plain = Preset {
            id: "codex".into(),
            provider: "codex".into(),
            command: "codex".into(),
            args: String::new(),
        };
        let mut chat = request("codex");
        chat.transport = Some("chat".into());
        let only = plan(&chat, Some(&plain)).unwrap();
        let (transport, conflict) = (only.transport, only.conflict);
        assert_eq!((transport, conflict), ("chat", false));

        let custom = Preset {
            args: "--model x".into(),
            ..plain
        };
        let custom_plan = plan(&chat, Some(&custom)).unwrap();
        assert_eq!(
            (custom_plan.transport, custom_plan.conflict),
            ("terminal", true)
        );

        let mut agent = request("codex");
        agent.agent_id = Some("agent-1".into());
        agent.transport = Some("chat".into());
        let agent_plan = plan(&agent, None).unwrap();
        assert_eq!(
            (agent_plan.transport, agent_plan.conflict),
            ("terminal", true)
        );

        // Terminal provider is always terminal transport, with no conflict.
        let terminal_plan = plan(&request("terminal"), None).unwrap();
        assert_eq!(
            (terminal_plan.transport, terminal_plan.conflict),
            ("terminal", false)
        );
    }
}
