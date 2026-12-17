//! Launch preflight for the writable lifecycle, mirroring the validation half of
//! the deployed `createSession`. It decides whether a launch request is legal
//! without contacting a host; the worker still owns acceptance and dispatch.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::worktree;

pub const PROVIDERS: [&str; 5] = ["codex", "claude", "antigravity", "opencode", "terminal"];

#[derive(Debug, Clone, Deserialize)]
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
/// The shape mirrors the deployed `config.cjs` preset, including the fields
/// the Rules of Engagement resolution reads.
#[derive(Debug, Default, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Preset {
    pub id: String,
    pub provider: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub command: String,
    #[serde(default)]
    pub args: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub instructions: String,
    /// The deployed default: existing presets keep Full unless saved as false.
    #[serde(default = "default_full_permissions")]
    pub full_permissions: bool,
    /// The preset's explicit Rules of Engagement profile; empty is unset.
    #[serde(default)]
    pub roe_profile: String,
    #[serde(default)]
    pub attention_hooks: bool,
    #[serde(default)]
    pub host_id: String,
}

fn default_full_permissions() -> bool {
    true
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
    if let Some(worktree) = &request.worktree {
        validate_worktree(request, worktree)?;
    }
    Ok(())
}

/// The deployed `createSession` isolation pre-check: one structural error
/// before the worktree service sees the request. The host service then runs
/// the deployed `worktree_launch_locked` rules with real git, tmux, and
/// record state, and reports its detailed errors from there.
fn validate_worktree(request: &LaunchRequest, worktree: &Value) -> Result<(), String> {
    let invalid = || "Invalid isolated task".to_owned();
    if request.provider == "terminal"
        || request
            .conversation_id
            .as_deref()
            .is_some_and(|id| !id.is_empty())
        || request.agent_id.as_deref().is_some_and(|id| !id.is_empty())
    {
        return Err(invalid());
    }
    let operation_id = worktree
        .get("operationId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !worktree::valid_operation_id(operation_id) {
        return Err(invalid());
    }
    let slug = worktree
        .get("slug")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !worktree::valid_slug(slug) {
        return Err(invalid());
    }
    let repository = worktree
        .get("repository")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if repository.len() > 4096 {
        return Err(invalid());
    }
    let base_ref = worktree
        .get("baseRef")
        .and_then(Value::as_str)
        .ok_or_else(invalid)?;
    if base_ref.len() > 200 {
        return Err(invalid());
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

// ---------------------------------------------------------------------------
// The deployed provider-command layer (#96): the argv, resume paths, permission
// profiles, and launch strings `electron/remote.py` builds, so a Rust launch
// matches the Electron app's directory, arguments, instructions, and profile.
// ---------------------------------------------------------------------------

/// The deployed `PERMISSION_FLAGS`: the bypass flag each provider receives in
/// Full mode.
pub const PERMISSION_FLAGS: [(&str, &str); 4] = [
    ("codex", "--dangerously-bypass-approvals-and-sandbox"),
    ("claude", "--dangerously-skip-permissions"),
    ("antigravity", "--dangerously-skip-permissions"),
    ("opencode", "--auto"),
];

pub fn permission_flag(provider: &str) -> Option<&'static str> {
    PERMISSION_FLAGS
        .iter()
        .find(|(name, _)| *name == provider)
        .map(|(_, flag)| *flag)
}

/// The deployed provider binaries; Antigravity's CLI is `agy`.
pub fn provider_binary(provider: &str) -> Option<&'static str> {
    match provider {
        "codex" => Some("codex"),
        "claude" => Some("claude"),
        "antigravity" => Some("agy"),
        "opencode" => Some("opencode"),
        _ => None,
    }
}

/// The session-scoped permission rules Gated Claude asks about (the ROE
/// document: Bash, Edit, Write, NotebookEdit).
pub const GATED_ASK_RULES: [&str; 4] = ["Bash", "Edit", "Write", "NotebookEdit"];

/// The deployed `resolveRoeProfile` order: one-launch override, the preset's
/// explicit profile, the SSH host default, then legacy preset behavior —
/// `fullPermissions: false` remains Provider defaults, everything else Full.
pub fn resolve_roe_profile(
    override_profile: Option<&str>,
    preset: Option<&Preset>,
    host_default: Option<&str>,
) -> Result<String, String> {
    if let Some(profile) = override_profile
        && !matches!(profile, "full" | "gated" | "provider-default")
    {
        return Err("Invalid Rules of Engagement override".into());
    }
    Ok(override_profile
        .map(str::to_owned)
        .or_else(|| {
            preset
                .map(|preset| preset.roe_profile.as_str())
                .filter(|profile| !profile.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            host_default
                .filter(|profile| !profile.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| {
            if preset.is_some_and(|preset| !preset.full_permissions) {
                "provider-default"
            } else {
                "full"
            }
            .to_owned()
        }))
}

/// The deployed `validateRoeLaunch`: Gated requires a provider-verified
/// session-scoped mode (Codex and Claude anywhere, Antigravity only through
/// structured chat) and a standard, unmodified provider command.
pub fn validate_roe_launch(
    provider: &str,
    transport: &str,
    preset: Option<&Preset>,
    profile: &str,
) -> Result<(), String> {
    if profile != "gated" {
        return Ok(());
    }
    if !(matches!(provider, "codex" | "claude") || provider == "antigravity" && transport == "chat")
    {
        return Err("Provider has no verified session-scoped gated mode".into());
    }
    if let Some(preset) = preset
        && (preset.command != provider_binary(provider).unwrap_or_default()
            || has_conflicting_permission_args(&preset.args))
    {
        return Err(
            "Gated mode requires the standard provider command without conflicting permission arguments"
                .into(),
        );
    }
    Ok(())
}

/// The deployed conflict check for Gated arguments: any of the permission
/// flags, or a standalone `-c` configuration override.
fn has_conflicting_permission_args(args: &str) -> bool {
    const FLAGS: [&str; 9] = [
        "--dangerously",
        "--sandbox",
        "--ask-for-approval",
        "--permission-mode",
        "--settings",
        "--allowedTools",
        "--allowed-tools",
        "--config",
        "--profile",
    ];
    if FLAGS.iter().any(|flag| args.contains(flag)) {
        return true;
    }
    // `(?:^|\s)-c(?:\s|=)`: a `-c` override only when it stands alone, so a
    // token like `-xc` or `--config`'s tail never trips it by accident.
    let bytes = args.as_bytes();
    bytes.iter().enumerate().any(|(index, byte)| {
        *byte == b'-'
            && bytes.get(index + 1) == Some(&b'c')
            && (index == 0 || bytes[index - 1].is_ascii_whitespace())
            && matches!(
                bytes.get(index + 2),
                Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'=')
            )
    })
}

/// POSIX `shlex.quote` for one argument: reassembled unchanged by a shell.
pub fn shlex_join(argument: &str) -> String {
    let safe = !argument.is_empty()
        && argument.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || byte == b'_' || b"@%+=:,./-".contains(&byte)
        });
    if safe {
        argument.to_owned()
    } else {
        format!("'{}'", argument.replace('\'', "'\\''"))
    }
}

/// Join already-split shell words into one command line.
pub fn shlex_join_all(items: &[String]) -> String {
    items
        .iter()
        .map(String::as_str)
        .map(shlex_join)
        .collect::<Vec<_>>()
        .join(" ")
}

/// The deployed create's deterministic chat identities, derived from the
/// session name: a UUID-shaped command ID, so a same-name retry resolves
/// through the worker's durable receipt instead of replaying a launch, and
/// the `chat-` identity the placeholder session carries.
pub fn chat_command_id(name: &str) -> String {
    // The deployed derivation: RFC 4122 UUIDv5 over the URL namespace and the
    // managed name. The v1 worker derives its session id from this id, so a
    // different hash here would fork every receipt.
    uuid::Uuid::new_v5(
        &uuid::Uuid::NAMESPACE_URL,
        format!("agentc2-managed:{name}").as_bytes(),
    )
    .to_string()
}

/// The placeholder's `@hq_chat_session_id` value: the worker session id the
/// v1 journal records (`chat-` plus the command id without dashes), so the
/// placeholder, the worker session, and the receipt all name one identity.
pub fn chat_session_id(name: &str) -> String {
    format!("chat-{}", chat_command_id(name).replace('-', ""))
}

/// The deployed chat `managedName` for a launch: `hq-` plus the first twelve
/// hex digits of the SHA-256 of the launch ID, so a retry of one operation
/// keeps one identity instead of minting a second session.
pub fn managed_name_from_launch_id(launch_id: &str) -> Result<String, String> {
    if launch_id.len() != 32
        || !launch_id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return Err("Invalid launch ID".into());
    }
    let hex = sha256_hex(launch_id);
    Ok(format!("hq-{}", &hex[..12]))
}

/// A fresh worker command ID for operations the deployed service generates per
/// call (stop, interrupt): a UUIDv4, deduplicated by the journal on receipt.
pub fn new_command_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn sha256_hex(text: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// A fresh managed name from the OS entropy source: `hq-` plus twelve hex
/// digits, the shape the inventory recognises. Cross-platform: `getrandom`
/// reads the CSPRNG on Windows too, where `/dev/urandom` does not exist.
pub fn new_session_name() -> Result<String, String> {
    let mut bytes = [0u8; 6];
    getrandom::fill(&mut bytes).map_err(|_| "No entropy source for a session name".to_owned())?;
    Ok(format!(
        "hq-{}",
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ))
}

/// The deployed `bash -lic` wrapper: every launch runs through a login,
/// interactive bash, which is what supports the user's aliases and functions
/// such as a `claude3` profile.
pub fn bash_login_wrapper(invocation: &str) -> String {
    shlex_join_all(&["bash".to_owned(), "-lic".to_owned(), invocation.to_owned()])
}

/// POSIX `shlex.split` for preset arguments: quotes, escapes, and whitespace,
/// with no comment characters. A backslash inside double quotes escapes only
/// `"`, `\`, `$`, and `` ` ``; inside single quotes everything is literal.
pub fn shlex_split(text: &str) -> Result<Vec<String>, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut started = false;
    let mut index = 0;
    while index < chars.len() {
        let c = chars[index];
        if matches!(c, ' ' | '\t' | '\n' | '\r' | '\u{0b}' | '\u{0c}') {
            if started {
                tokens.push(std::mem::take(&mut current));
                started = false;
            }
            index += 1;
        } else if c == '\'' {
            started = true;
            index += 1;
            loop {
                match chars.get(index) {
                    None => {
                        return Err("Preset arguments have an unterminated quote".into());
                    }
                    Some('\'') => {
                        index += 1;
                        break;
                    }
                    Some(c) => {
                        current.push(*c);
                        index += 1;
                    }
                }
            }
        } else if c == '"' {
            started = true;
            index += 1;
            loop {
                match chars.get(index) {
                    None => {
                        return Err("Preset arguments have an unterminated quote".into());
                    }
                    Some('"') => {
                        index += 1;
                        break;
                    }
                    Some('\\')
                        if matches!(
                            chars.get(index + 1),
                            Some('"') | Some('\\') | Some('$') | Some('`')
                        ) =>
                    {
                        current.push(chars[index + 1]);
                        index += 2;
                    }
                    Some('\\') => {
                        current.push('\\');
                        index += 1;
                    }
                    Some(c) => {
                        current.push(*c);
                        index += 1;
                    }
                }
            }
        } else if c == '\\' {
            started = true;
            match chars.get(index + 1) {
                Some(c) => {
                    current.push(*c);
                    index += 2;
                }
                None => return Err("Preset arguments end with an escape".into()),
            }
        } else {
            started = true;
            current.push(c);
            index += 1;
        }
    }
    if started {
        tokens.push(current);
    }
    Ok(tokens)
}

/// The deployed `agent_command`: the provider argv carrying the resolved
/// permission profile, the provider-specific resume path, the starting
/// instructions, and the background-agent attach. Without a preset the
/// provider binary starts the command; with one, its arguments are the
/// command's arguments.
pub fn agent_command(
    provider: &str,
    conversation_id: Option<&str>,
    agent_id: Option<&str>,
    preset: Option<&Preset>,
    instructions: &str,
    roe_profile: &str,
) -> Result<Vec<String>, String> {
    let mut command: Vec<String> = match preset {
        Some(preset) => shlex_split(&preset.args)?,
        None => vec![
            provider_binary(provider)
                .ok_or("Unsupported provider")?
                .to_owned(),
        ],
    };
    // Attach opens an already-running agent; its launch settings belong to
    // that process. No new agent is started by this command.
    if provider == "claude"
        && let Some(agent_id) = agent_id
    {
        command.push("attach".to_owned());
        command.push(agent_id.to_owned());
        return Ok(command);
    }
    match roe_profile {
        "full" => command.push(
            permission_flag(provider)
                .ok_or("Provider has no verified session-scoped mode")?
                .to_owned(),
        ),
        "gated" => match provider {
            "codex" => command.extend(
                ["--sandbox", "read-only", "--ask-for-approval", "on-request"]
                    .into_iter()
                    .map(str::to_owned),
            ),
            "claude" => command.extend(
                ["--permission-mode", "default"]
                    .into_iter()
                    .map(str::to_owned),
            ),
            _ => return Err("Provider does not support a verified gated mode".into()),
        },
        "provider-default" => {}
        _ => return Err("Invalid Rules of Engagement profile".into()),
    }
    if let Some(conversation_id) = conversation_id {
        // The provider-specific resume path, exactly as deployed.
        match provider {
            "codex" => command.extend(["resume", conversation_id].into_iter().map(str::to_owned)),
            "claude" => {
                command.extend(["--resume", conversation_id].into_iter().map(str::to_owned))
            }
            "opencode" => command.extend(
                ["--session", conversation_id]
                    .into_iter()
                    .map(str::to_owned),
            ),
            "antigravity" => command.extend(
                ["--conversation", conversation_id]
                    .into_iter()
                    .map(str::to_owned),
            ),
            _ => return Err("Unsupported provider".into()),
        }
    }
    if !instructions.is_empty() {
        if provider == "opencode" {
            command.extend(["--prompt".to_owned(), instructions.to_owned()]);
        } else {
            command.extend(["--".to_owned(), instructions.to_owned()]);
        }
    }
    Ok(command)
}

/// The deployed launch string. Gated starts bypass shell aliases through the
/// `command` builtin; a preset runs its configured command with the assembled
/// arguments (aliases apply, which is what supports a `claude3` profile); a
/// plain launch joins the full argv. The string runs under `bash -lic`.
pub fn launch_string(
    provider: &str,
    preset: Option<&Preset>,
    command: &[String],
    roe_profile: &str,
) -> String {
    let invocation = if roe_profile == "gated" {
        // Gated validation guarantees a standard command, so the preset's
        // argument list is only the hook settings; a plain launch drops the
        // binary the `command` builtin will run itself.
        let arguments = if preset.is_some() {
            command
        } else {
            &command[1..]
        };
        format!("builtin command {} {}", provider, shlex_join_all(arguments))
    } else if let Some(preset) = preset {
        format!("{} {}", preset.command, shlex_join_all(command))
    } else {
        shlex_join_all(command)
    };
    bash_login_wrapper(&invocation)
}

/// The deployed `hook_arguments`, without its file side effect: the extra argv
/// carrying the attention hooks and the Gated Claude permission rules. The
/// caller installs the hook script at `hook_path` on the host; with no hook
/// source the no-hooks shape applies, and Gated Claude still asks.
pub fn hook_arguments(
    provider: &str,
    preset: Option<&Preset>,
    agent_id: Option<&str>,
    roe_profile: &str,
    hook_source: Option<&str>,
    hook_path: Option<&str>,
) -> Vec<String> {
    let enabled = preset.is_none_or(|preset| preset.attention_hooks);
    let gated_claude = provider == "claude" && roe_profile == "gated" && agent_id.is_none();
    if !enabled
        || !matches!(provider, "codex" | "claude")
        || agent_id.is_some()
        || hook_source.is_none()
        || hook_path.is_none()
    {
        return if gated_claude {
            vec![
                "--settings".to_owned(),
                serde_json::json!({"permissions": {"ask": GATED_ASK_RULES}}).to_string(),
            ]
        } else {
            Vec::new()
        };
    }
    let path = hook_path.expect("checked above");
    if provider == "codex" {
        // An explicitly configured notify override wins over our adapter.
        let args = preset.map_or("", |preset| preset.args.as_str());
        if args.replace(' ', "").contains("notify=") {
            return Vec::new();
        }
        let tokens = shlex_split(args).unwrap_or_default();
        let profile = tokens
            .iter()
            .position(|token| token == "-p" || token == "--profile")
            .and_then(|index| tokens.get(index + 1))
            .map(String::as_str)
            .unwrap_or("");
        return vec![
            "-c".to_owned(),
            format!(
                "notify={}",
                serde_json::json!([
                    "python3",
                    path,
                    provider,
                    "notify",
                    format!("PROFILE={profile}"),
                ])
            ),
        ];
    }
    let command = shlex_join_all(&[
        "python3".to_owned(),
        path.to_owned(),
        provider.to_owned(),
        "hook".to_owned(),
    ]);
    let mut hooks = serde_json::Map::new();
    for event in [
        "Stop",
        "StopFailure",
        "PermissionRequest",
        "UserPromptSubmit",
        "PostToolUse",
        "PostToolUseFailure",
    ] {
        hooks.insert(
            event.to_owned(),
            serde_json::json!([{
                "hooks": [{"type": "command", "command": command,
                            "timeout": if event == "PermissionRequest" { 310 } else { 5}}],
            }]),
        );
    }
    hooks.insert(
        "Notification".to_owned(),
        serde_json::json!([{
            "matcher": "permission_prompt|elicitation_dialog",
            "hooks": [{"type": "command", "command": command, "timeout": 5}],
        }]),
    );
    hooks.insert(
        "PreToolUse".to_owned(),
        serde_json::json!([{
            "matcher": "AskUserQuestion",
            "hooks": [{"type": "command", "command": command, "timeout": 5}],
        }]),
    );
    let mut settings = serde_json::Map::new();
    settings.insert("hooks".to_owned(), serde_json::Value::Object(hooks));
    if gated_claude {
        settings.insert(
            "permissions".to_owned(),
            serde_json::json!({"ask": GATED_ASK_RULES}),
        );
    }
    // Compact JSON is equivalent to the deployed `json.dumps` output for the
    // CLI's parser; only the parsed structure is contractual.
    vec![
        "--settings".to_owned(),
        serde_json::Value::Object(settings).to_string(),
    ]
}

/// The deployed session title: whitespace collapsed, at most 100 characters,
/// with the provider's default when nothing usable is given.
pub fn normalize_title(provider: &str, title: &str) -> String {
    let collapsed = title.split_whitespace().collect::<Vec<_>>().join(" ");
    let truncated: String = collapsed.chars().take(100).collect();
    if truncated.is_empty() {
        format!("{} session", provider_title(provider))
    } else {
        truncated
    }
}

/// The deployed string slice: JavaScript `.slice(0, units)` counts UTF-16
/// code units, so a non-BMP character counts as two and is never split.
pub fn slice_utf16_units(text: &str, units: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in text.chars() {
        let width = ch.len_utf16();
        if used + width > units {
            break;
        }
        out.push(ch);
        used += width;
    }
    out
}

/// The deployed `provider.title()`: the first character uppercased.
pub fn provider_title(provider: &str) -> String {
    let mut chars = provider.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// The deployed conversation and background-agent ID shape (`ID_RE`).
pub fn valid_agent_id(value: &str) -> bool {
    (6..=100).contains(&value.len())
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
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
    fn launch_id_names_are_stable_and_well_formed() {
        // One operation identity keeps one managed name across retries.
        let id = "0123456789abcdef0123456789abcdef";
        let name = managed_name_from_launch_id(id).unwrap();
        assert_eq!(name, managed_name_from_launch_id(id).unwrap());
        assert_ne!(
            name,
            managed_name_from_launch_id("ffffffffffffffffffffffffffffffff").unwrap()
        );
        assert!(name.strip_prefix("hq-").is_some_and(|hex| {
            hex.len() == 12
                && hex
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }));
        assert!(managed_name_from_launch_id("short").is_err());
        assert!(managed_name_from_launch_id(&"0".repeat(31)).is_err());
        assert!(managed_name_from_launch_id(&"0".repeat(33)).is_err());
        assert!(managed_name_from_launch_id(&"g".repeat(32)).is_err());
    }

    #[test]
    fn the_chat_identities_are_deterministic_and_protocol_valid() {
        // The deployed identities: a UUID-shaped command ID derived from the
        // session name and the `chat-` placeholder identity. Both are stable,
        // so a same-name retry resolves through the worker's receipt instead
        // of replaying a launch. The shapes match the chat protocol's
        // validators: 36 hex characters with dashes, and `chat-` plus 32.
        let name = "hq-012345abcdef";
        let command_id = chat_command_id(name);
        assert_eq!(command_id, chat_command_id(name));
        assert_ne!(command_id, chat_command_id("hq-012345abcdeg"));
        // The deployed derivation is RFC 4122 UUIDv5 over NAMESPACE_URL, which
        // is what Electron and the v1 worker compute; a local hash fork would
        // mismatch every receipt.
        assert_eq!(
            command_id,
            uuid::Uuid::new_v5(
                &uuid::Uuid::NAMESPACE_URL,
                format!("agentc2-managed:{name}").as_bytes()
            )
            .to_string()
        );
        assert_eq!(command_id.len(), 36);
        assert!(command_id.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase()
            }
        }));
        let session_id = chat_session_id(name);
        assert_eq!(session_id, chat_session_id(name));
        // The worker derives its session id from the command id: `chat-` plus
        // the command id without dashes.
        assert_eq!(session_id, format!("chat-{}", command_id.replace('-', "")));
        assert!(session_id.strip_prefix("chat-").is_some_and(|hex| {
            hex.len() == 32 && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        }));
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
        let valid_worktree = serde_json::json!({
            "operationId": "a".repeat(32),
            "repository": "/repo",
            "baseRef": "HEAD",
            "slug": "task"
        });
        let mut isolated = request("codex");
        isolated.worktree = Some(serde_json::json!({"slug": "x"}));
        assert_eq!(validate(&isolated), Err("Invalid isolated task".into()));
        isolated.worktree = Some(valid_worktree.clone());
        assert_eq!(validate(&isolated), Ok(()));
        let mut resumed = isolated.clone();
        resumed.conversation_id = Some("conversation".into());
        assert_eq!(validate(&resumed), Err("Invalid isolated task".into()));
        let mut agent = isolated.clone();
        agent.agent_id = Some("agent-1".into());
        assert_eq!(validate(&agent), Err("Invalid isolated task".into()));
        let mut terminal = isolated.clone();
        terminal.provider = "terminal".into();
        assert_eq!(validate(&terminal), Err("Invalid isolated task".into()));
        let mut bad_slug = isolated.clone();
        bad_slug.worktree = Some(serde_json::json!({
            "operationId": "a".repeat(32),
            "repository": "/repo",
            "baseRef": "HEAD",
            "slug": "Task"
        }));
        assert_eq!(validate(&bad_slug), Err("Invalid isolated task".into()));
        let mut no_repo = isolated.clone();
        no_repo.worktree = Some(serde_json::json!({
            "operationId": "a".repeat(32),
            "baseRef": "HEAD",
            "slug": "task"
        }));
        assert_eq!(validate(&no_repo), Err("Invalid isolated task".into()));
        let mut no_base = isolated.clone();
        no_base.worktree = Some(serde_json::json!({
            "operationId": "a".repeat(32),
            "repository": "/repo",
            "slug": "task"
        }));
        assert_eq!(validate(&no_base), Err("Invalid isolated task".into()));
        let mut long_repo = isolated.clone();
        long_repo.worktree = Some(serde_json::json!({
            "operationId": "a".repeat(32),
            "repository": "x".repeat(4097),
            "baseRef": "HEAD",
            "slug": "task"
        }));
        assert_eq!(validate(&long_repo), Err("Invalid isolated task".into()));
        assert!(validate(&request("terminal")).is_ok());
    }

    #[test]
    fn presets_must_exist_and_match_the_provider() {
        let presets = vec![Preset {
            id: "codex".into(),
            provider: "codex".into(),
            command: "codex".into(),
            args: String::new(),
            ..Preset::default()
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
            ..Preset::default()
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

#[cfg(test)]
mod provider_command_tests {
    use super::*;

    fn preset(command: &str, args: &str, full: bool) -> Preset {
        Preset {
            id: "p".into(),
            provider: "codex".into(),
            command: command.into(),
            args: args.into(),
            full_permissions: full,
            ..Preset::default()
        }
    }

    #[test]
    fn full_mode_carries_the_deployed_bypass_flag_per_provider() {
        // The exact argv the deployed launch-modes suite asserts on real CLI
        // processes: every provider receives its own bypass flag.
        for provider in ["codex", "claude", "antigravity", "opencode"] {
            let command = agent_command(provider, None, None, None, "", "full").unwrap();
            assert_eq!(
                command,
                vec![
                    provider_binary(provider).unwrap().to_owned(),
                    permission_flag(provider).unwrap().to_owned()
                ],
                "{provider}"
            );
        }
    }

    #[test]
    fn provider_default_adds_no_permission_flags() {
        let command = agent_command("codex", None, None, None, "", "provider-default").unwrap();
        assert_eq!(command, vec!["codex".to_owned()]);
    }

    #[test]
    fn gated_mode_matches_the_deployed_codex_and_claude_flags() {
        // launch-modes: codex gated carries the sandbox/approval pair and no
        // bypass flag; claude gated carries `--permission-mode default`.
        let codex = agent_command("codex", None, None, None, "", "gated").unwrap();
        assert_eq!(
            codex,
            vec![
                "codex",
                "--sandbox",
                "read-only",
                "--ask-for-approval",
                "on-request"
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        );
        let claude = agent_command("claude", None, None, None, "", "gated").unwrap();
        assert_eq!(
            claude,
            vec!["claude", "--permission-mode", "default"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
        // No other provider has a verified gated mode.
        for provider in ["antigravity", "opencode", "terminal"] {
            assert!(agent_command(provider, None, None, None, "", "gated").is_err());
        }
    }

    #[test]
    fn resume_uses_the_provider_specific_path_and_id() {
        // launch-modes: the resume command carries the full-permissions flag
        // and the conversation id, per provider.
        let codex = agent_command(
            "codex",
            Some("00000000-0000-4000-8000-000000000000"),
            None,
            None,
            "",
            "full",
        )
        .unwrap();
        assert_eq!(
            codex,
            vec![
                "codex",
                "--dangerously-bypass-approvals-and-sandbox",
                "resume",
                "00000000-0000-4000-8000-000000000000"
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        );
        let claude = agent_command("claude", Some("conv-1"), None, None, "", "full").unwrap();
        assert_eq!(
            claude,
            vec![
                "claude",
                "--dangerously-skip-permissions",
                "--resume",
                "conv-1"
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
        );
        let opencode = agent_command(
            "opencode",
            Some("ses_fixture123456"),
            None,
            None,
            "",
            "full",
        )
        .unwrap();
        assert_eq!(
            opencode,
            vec!["opencode", "--auto", "--session", "ses_fixture123456"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
        let antigravity =
            agent_command("antigravity", Some("conv-9"), None, None, "", "full").unwrap();
        assert_eq!(
            antigravity,
            vec![
                "agy",
                "--dangerously-skip-permissions",
                "--conversation",
                "conv-9"
            ]
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>()
        );
    }

    #[test]
    fn instructions_are_passed_as_a_positional_prompt_except_opencode() {
        let codex = agent_command("codex", None, None, None, "Do the thing", "full").unwrap();
        assert_eq!(codex[codex.len() - 2..], ["--", "Do the thing"]);
        let opencode = agent_command("opencode", None, None, None, "Do the thing", "full").unwrap();
        assert_eq!(opencode[opencode.len() - 2..], ["--prompt", "Do the thing"]);
    }

    #[test]
    fn a_background_agent_attach_opens_without_new_permissions() {
        let command = agent_command("claude", None, Some("agent-7"), None, "", "full").unwrap();
        assert_eq!(
            command,
            vec!["claude", "attach", "agent-7"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
        // A preset's arguments still precede the attach.
        let with_preset = agent_command(
            "claude",
            None,
            Some("agent-7"),
            Some(&preset("claude", "--x y", true)),
            "",
            "full",
        )
        .unwrap();
        assert_eq!(
            with_preset,
            vec!["--x", "y", "attach", "agent-7"]
                .into_iter()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn gated_rejects_unsupported_providers_and_modified_commands() {
        // Antigravity gated is chat-only; terminal gated is refused.
        assert!(validate_roe_launch("antigravity", "terminal", None, "gated").is_err());
        assert!(validate_roe_launch("antigravity", "chat", None, "gated").is_ok());
        assert!(validate_roe_launch("opencode", "chat", None, "gated").is_err());
        // A custom command or a conflicting argument loses gated eligibility.
        assert!(
            validate_roe_launch(
                "codex",
                "terminal",
                Some(&preset("mycodex", "", true)),
                "gated"
            )
            .is_err()
        );
        assert!(
            validate_roe_launch(
                "codex",
                "terminal",
                Some(&preset("codex", "--model x", true)),
                "gated"
            )
            .is_ok()
        );
        assert!(
            validate_roe_launch(
                "codex",
                "terminal",
                Some(&preset("codex", "--config y", true)),
                "gated"
            )
            .is_err()
        );
        assert!(
            validate_roe_launch(
                "codex",
                "terminal",
                Some(&preset("codex", "-c key=val", true)),
                "gated"
            )
            .is_err()
        );
        assert!(
            validate_roe_launch(
                "codex",
                "terminal",
                Some(&preset("codex", "-xc", true)),
                "gated"
            )
            .is_ok()
        );
        // Non-gated profiles are never constrained by this rule.
        assert!(
            validate_roe_launch(
                "opencode",
                "terminal",
                Some(&preset("oc", "--auto", false)),
                "full"
            )
            .is_ok()
        );
    }

    #[test]
    fn roe_resolution_follows_the_deployed_order() {
        let legacy_full = preset("codex", "", true);
        let legacy_default = preset("codex", "", false);
        // Override wins over everything.
        assert_eq!(
            resolve_roe_profile(Some("gated"), Some(&legacy_full), Some("provider-default"))
                .unwrap(),
            "gated"
        );
        // Then the preset's explicit profile.
        let explicit = Preset {
            roe_profile: "gated".into(),
            ..legacy_full.clone()
        };
        assert_eq!(
            resolve_roe_profile(None, Some(&explicit), Some("full")).unwrap(),
            "gated"
        );
        // Then the SSH host default.
        assert_eq!(
            resolve_roe_profile(None, Some(&legacy_full), Some("provider-default")).unwrap(),
            "provider-default"
        );
        // Then legacy: fullPermissions false stays provider defaults, else full.
        assert_eq!(
            resolve_roe_profile(None, Some(&legacy_default), None).unwrap(),
            "provider-default"
        );
        assert_eq!(
            resolve_roe_profile(None, Some(&legacy_full), None).unwrap(),
            "full"
        );
        assert_eq!(resolve_roe_profile(None, None, None).unwrap(), "full");
        // An invalid override is refused before anything resolves.
        assert_eq!(
            resolve_roe_profile(Some("root"), None, None).unwrap_err(),
            "Invalid Rules of Engagement override"
        );
    }

    #[test]
    fn gated_claude_hook_arguments_carry_the_ask_rules() {
        // claude-gated: with no hook source the gated launch still asks for
        // Bash, Edit, Write, and NotebookEdit through `--settings`.
        let args = hook_arguments("claude", None, None, "gated", None, None);
        assert_eq!(args[0], "--settings");
        let settings: serde_json::Value = serde_json::from_str(&args[1]).unwrap();
        assert_eq!(
            settings["permissions"]["ask"],
            serde_json::json!(GATED_ASK_RULES)
        );
        // Non-gated Claude with no hooks gets nothing.
        assert!(hook_arguments("claude", None, None, "full", None, None).is_empty());
        // Other providers never carry Claude's ask rules.
        assert!(hook_arguments("codex", None, None, "full", None, None).is_empty());
        // A background agent keeps its own settings.
        assert!(hook_arguments("claude", None, Some("agent-1"), "gated", None, None).is_empty());
    }

    #[test]
    fn installed_hooks_carry_the_deployed_adapter_argv() {
        let source = "hook";
        let path = "/home/u/.cache/agent-hq/hq-012345abcdef/hook.py";
        // Codex: a `-c notify=` override pointing at the hook script.
        let codex = hook_arguments("codex", None, None, "full", Some(source), Some(path));
        assert_eq!(codex[0], "-c");
        let notify: serde_json::Value =
            serde_json::from_str(codex[1].strip_prefix("notify=").unwrap()).unwrap();
        assert_eq!(notify[0], "python3");
        assert_eq!(notify[1], "/home/u/.cache/agent-hq/hq-012345abcdef/hook.py");
        assert_eq!(notify[2], "codex");
        assert_eq!(notify[3], "notify");
        assert_eq!(notify[4], "PROFILE=");
        // An explicit notify override wins.
        let override_preset = preset("codex", "-c notify=other", true);
        assert!(
            hook_arguments(
                "codex",
                Some(&override_preset),
                None,
                "full",
                Some("hook"),
                Some("/p")
            )
            .is_empty()
        );
        // Claude carries the hook adapter through `--settings`.
        let claude_path = "/home/u/.cache/agent-hq/hq-012345abcdef/hook.py";
        let claude = hook_arguments(
            "claude",
            None,
            None,
            "full",
            Some("hook"),
            Some(claude_path),
        );
        assert_eq!(claude[0], "--settings");
        let settings: serde_json::Value = serde_json::from_str(&claude[1]).unwrap();
        let command = settings["hooks"]["Stop"][0]["hooks"][0]["command"]
            .as_str()
            .unwrap();
        assert_eq!(
            command,
            "python3 /home/u/.cache/agent-hq/hq-012345abcdef/hook.py claude hook"
        );
        assert_eq!(
            settings["hooks"]["PermissionRequest"][0]["hooks"][0]["timeout"],
            310
        );
        // Gated Claude folds the ask rules into the same settings.
        let gated = hook_arguments(
            "claude",
            None,
            None,
            "gated",
            Some("hook"),
            Some(claude_path),
        );
        let gated_settings: serde_json::Value = serde_json::from_str(&gated[1]).unwrap();
        assert_eq!(
            gated_settings["permissions"]["ask"],
            serde_json::json!(GATED_ASK_RULES)
        );
    }

    #[test]
    fn launch_string_bypasses_aliases_for_gated_and_runs_under_bash() {
        // Gated: the `command` builtin skips the user's aliases/functions.
        let gated = agent_command("claude", None, None, None, "", "gated").unwrap();
        let launch = launch_string("claude", None, &gated, "gated");
        assert!(launch.starts_with("bash -lic "), "{launch}");
        assert!(
            launch.contains("builtin command claude --permission-mode default"),
            "{launch}"
        );
        // A plain launch joins the full argv and still runs under bash -lic.
        let full = agent_command("codex", None, None, None, "", "full").unwrap();
        let plain = launch_string("codex", None, &full, "full");
        assert!(
            plain.contains("bash -lic 'codex --dangerously-bypass-approvals-and-sandbox'"),
            "{plain}"
        );
        // A preset runs its configured command with the assembled arguments.
        let custom = preset("claude3", "", true);
        let preset_command =
            agent_command("claude", None, None, Some(&custom), "", "full").unwrap();
        let preset_launch = launch_string("claude", Some(&custom), &preset_command, "full");
        assert!(preset_launch.contains("claude3"), "{preset_launch}");
    }

    #[test]
    fn shlex_round_trips_the_deployed_quoting() {
        assert_eq!(shlex_join("plain"), "plain");
        assert_eq!(shlex_join(""), "''");
        assert_eq!(shlex_join("with space"), "'with space'");
        assert_eq!(shlex_join("it's"), "'it'\\''s'");
        assert_eq!(shlex_join("$HOME;rm -rf"), "'$HOME;rm -rf'");
        // Preset arguments tokenize the way the deployed shlex.split does.
        assert_eq!(shlex_split("").unwrap(), Vec::<String>::new());
        assert_eq!(shlex_split("--model x").unwrap(), ["--model", "x"]);
        assert_eq!(shlex_split("'a b' c").unwrap(), ["a b", "c"]);
        assert_eq!(shlex_split("a\\ b").unwrap(), ["a b"]);
        assert_eq!(shlex_split("\"a\\\"b\"").unwrap(), ["a\"b"]);
        assert!(shlex_split("'unterminated").is_err());
        assert!(shlex_split("trailing\\").is_err());
    }

    #[test]
    fn titles_and_agent_ids_follow_the_deployed_rules() {
        assert_eq!(normalize_title("codex", "  my   session "), "my session");
        assert_eq!(normalize_title("codex", ""), "Codex session");
        assert_eq!(normalize_title("antigravity", ""), "Antigravity session");
        assert_eq!(slice_utf16_units("  raw   title ", 100), "  raw   title ");
        assert_eq!(slice_utf16_units(&"a".repeat(150), 100).len(), 100);
        // A non-BMP character is two UTF-16 units and never split.
        assert_eq!(
            slice_utf16_units(&"\u{1F600}".repeat(60), 100)
                .chars()
                .count(),
            50
        );
        assert_eq!(normalize_title("opencode", ""), "Opencode session");
        assert_eq!(
            normalize_title("codex", &"x".repeat(120)).chars().count(),
            100
        );
        assert!(valid_agent_id("abcdef"));
        assert!(valid_agent_id("agent_1-2"));
        assert!(!valid_agent_id("abcde")); // too short
        assert!(!valid_agent_id(&"a".repeat(101))); // too long
        assert!(!valid_agent_id("has space"));
        assert!(!valid_agent_id("has.dot"));
    }
}
