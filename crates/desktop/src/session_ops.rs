//! Writable session lifecycle: switching, stopping, and renaming the attached
//! tmux session, plus refusing a stop for anything not owned here.
//!
//! Stopping a session means ending it on the host; stopping a *client* is
//! detach and never goes through here. Every rule below mirrors the deployed
//! managed-session-only rule: the preview may only stop what it attached.

/// A session name is safe to pass to tmux when it is the managed shape.
pub fn is_managed(name: &str) -> bool {
    name.len() == 15
        && name.starts_with("hq-")
        && name[3..]
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

/// Stopping is allowed only for a managed session the preview is attached to.
pub fn can_stop(attached: Option<&str>, target: &str) -> Result<(), String> {
    if !is_managed(target) {
        return Err("Only managed sessions can be stopped".into());
    }
    match attached {
        Some(name) if name == target => Ok(()),
        _ => Err("Select the managed session before stopping it".into()),
    }
}

/// The deployed stop ends the session on the host with `tmux kill-session`; it
/// is not a keystroke, because a foreground program can swallow the prefix key.
pub fn stop_plan<'a>(
    attached: Option<&'a str>,
    target: &'a str,
    provider: Option<&str>,
) -> Result<&'a str, String> {
    can_stop(attached, target)?;
    // Deployed ownership test: the session must carry a known provider option.
    match provider {
        Some("codex" | "claude" | "antigravity" | "opencode" | "terminal") => Ok(target),
        _ => Err("This action is only available for AgentC2 sessions".into()),
    }
}

/// Validates and builds the `rename-session` invocation for a managed session.
pub fn rename_plan<'a>(
    attached: Option<&'a str>,
    from: &'a str,
    to: &'a str,
) -> Result<(&'a str, &'a str), String> {
    if attached != Some(from) {
        return Err("Select the managed session before renaming it".into());
    }
    if !is_managed(from) || !is_managed(to) {
        return Err("Only managed sessions can be renamed".into());
    }
    if from == to {
        return Err("The session already has that name".into());
    }
    Ok((from, to))
}

/// Rename runs `tmux rename-session` on the host, like stop, and also requires
/// the deployed AgentC2 ownership option.
pub fn rename_target<'a>(
    attached: Option<&'a str>,
    from: &'a str,
    to: &'a str,
    provider: Option<&str>,
) -> Result<(&'a str, &'a str), String> {
    rename_plan(attached, from, to)?;
    match provider {
        Some("codex" | "claude" | "antigravity" | "opencode" | "terminal") => Ok((from, to)),
        _ => Err("This action is only available for AgentC2 sessions".into()),
    }
}

/// A managed terminal launch, assembled the way the deployed remote helper does:
/// a detached session named `hq-…` carrying the provider option, whose single
/// window runs the command under a wrapper that records `$$:$status` in
/// `@hq_process_exit` so a later inventory can report the real exit code.
///
/// This is the portable half of create. Starting the provider CLI itself stays
/// with the worker, because it needs the host's PATH, presets, and shell.
#[derive(Debug)]
pub struct Launch {
    pub name: String,
    /// Recorded in `@hq_provider`; without it the inventory cannot classify the
    /// row and stop or rename would refuse it as a non-AgentC2 session.
    pub provider: String,
    pub command: Vec<String>,
}

/// A fresh managed name from the OS entropy source: `hq-` plus twelve hex
/// digits, the shape the inventory recognises.
pub fn new_session_name() -> Result<String, String> {
    use std::io::Read;
    let mut bytes = [0u8; 6];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .map_err(|_| "No entropy source for a session name".to_owned())?;
    Ok(format!(
        "hq-{}",
        bytes
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>()
    ))
}

/// Start a managed session on the route, then record the provider option the
/// inventory needs. On failure the session is killed, as the deployed helper
/// does, so a half-created session is never left behind.
pub async fn create(
    route: agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
    launch: &Launch,
) -> Result<String, String> {
    let args: Vec<&str> = launch.command.iter().map(String::as_str).collect();
    agentc2_core::terminal::run_tmux(route, home, &args)
        .await
        .map_err(|error| format!("The session could not be started: {error}"))?;
    let provider = [
        "set-option",
        "-t",
        &launch.name,
        "@hq_provider",
        &launch.provider,
    ];
    if let Err(error) = agentc2_core::terminal::run_tmux(route, home, &provider).await {
        // Never leave a session the inventory cannot classify.
        let _ = agentc2_core::terminal::kill_session(route, home, &launch.name).await;
        return Err(format!("The session could not be recorded: {error}"));
    }
    Ok(launch.name.clone())
}

/// Quote one argument so a POSIX shell yields it unchanged.
fn shell_quote(argument: &str) -> String {
    if !argument.is_empty()
        && argument
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@%_+=:,./-".contains(&b))
    {
        return argument.to_owned();
    }
    format!("'{}'", argument.replace('\'', "'\\''"))
}

/// The wrapper the deployed helper puts around every managed launch.
pub fn launch_wrapper(command: &[String]) -> String {
    let inner = command
        .iter()
        .map(|part| shell_quote(part))
        .collect::<Vec<_>>()
        .join(" ");
    launch_wrapper_fragment(&inner)
}

/// The deployed exit-recording wrapper around an already-assembled launch
/// fragment. The provider plan's `bash -lic` string is shell-complete, so it
/// goes into the `if` unquoted, exactly as the deployed create embeds it.
pub fn launch_wrapper_fragment(launch: &str) -> String {
    format!(
        "tmux set-window-option -t \"$TMUX_PANE\" remain-on-exit on; \
         tmux set-option -pu -t \"$TMUX_PANE\" @hq_process_exit; \
         if {launch}; then hq_exit=0; else hq_exit=$?; fi; \
         tmux set-option -p -t \"$TMUX_PANE\" @hq_process_exit \"$$:$hq_exit\" || :; \
         exit \"$hq_exit\""
    )
}

/// Build the `tmux new-session` argument list for a validated launch.
pub fn launch_plan(
    name: &str,
    provider: &str,
    cwd: &str,
    command: &[String],
) -> Result<Launch, String> {
    if !is_managed(name) {
        return Err("Only managed sessions can be created".into());
    }
    if !matches!(
        provider,
        "codex" | "claude" | "antigravity" | "opencode" | "terminal"
    ) {
        return Err("Invalid provider".into());
    }
    if command.is_empty() || command[0].is_empty() {
        return Err("A launch command is required".into());
    }
    if !cwd.starts_with('/') || cwd.len() > 4096 {
        return Err("Invalid working directory".into());
    }
    let mut argv = vec![
        "new-session".to_owned(),
        "-d".to_owned(),
        "-s".to_owned(),
        name.to_owned(),
        "-n".to_owned(),
        if provider == "terminal" {
            "terminal"
        } else {
            "chat"
        }
        .to_owned(),
        "-c".to_owned(),
        cwd.to_owned(),
    ];
    argv.push(launch_wrapper(command));
    Ok(Launch {
        name: name.to_owned(),
        provider: provider.to_owned(),
        command: argv,
    })
}

/// The launch request the UI sends: a provider (or the plain login shell)
/// with an optional saved preset, one-launch Rules of Engagement override,
/// working directory, title, starting instructions, and resume/attach
/// targets. Every field is optional except the working directory, so the
/// deployed `{cwd}`-only terminal create keeps working unchanged.
#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct CreateRequest {
    pub provider: Option<String>,
    pub preset_id: Option<String>,
    pub command: Option<String>,
    pub args: Option<String>,
    pub cwd: String,
    pub title: Option<String>,
    pub instructions: Option<String>,
    pub conversation_id: Option<String>,
    pub agent_id: Option<String>,
    pub transport: Option<String>,
    pub roe_profile: Option<String>,
}

/// The validated launch inputs, resolved exactly as the deployed
/// `createSession` resolves them: provider, permission profile, transport,
/// title, and the `bash -lic` command the window runs. Pure — no host
/// contact — so the whole deployed launch rule set is unit-testable.
#[derive(Debug)]
pub struct ProviderPlan {
    pub provider: String,
    pub cwd: String,
    pub title: String,
    pub window: &'static str,
    pub launch: String,
    pub roe_profile: String,
    pub preset_id: String,
}

/// The deployed launch rule set: validation, preset resolution, the ROE
/// resolution order, transport selection, and the provider argv assembly.
/// `login_shell` is the account shell the host resolved for a plain terminal
/// launch; it is unused for provider launches.
pub fn provider_plan(
    request: &CreateRequest,
    presets: &[agentc2_core::launch::Preset],
    login_shell: &str,
) -> Result<ProviderPlan, String> {
    use agentc2_core::launch::{self, Preset};
    let provider = request.provider.as_deref().unwrap_or("terminal");
    // The deployed createSession validation first: provider, transport, the
    // terminal-option refusal, the agent/ROE conflict, and the launch ID.
    launch::validate(&launch::LaunchRequest {
        provider: provider.to_owned(),
        transport: request.transport.clone(),
        preset_id: request.preset_id.clone(),
        conversation_id: request.conversation_id.clone(),
        agent_id: request.agent_id.clone(),
        instructions: request.instructions.clone(),
        worktree: None,
        roe_profile: request.roe_profile.clone(),
        launch_id: None,
    })?;
    if provider == "terminal" && request.command.is_some() {
        return Err("Terminal sessions do not accept agent launch options".into());
    }
    if let Some(id) = &request.conversation_id
        && !launch::valid_agent_id(id)
    {
        return Err("Invalid conversation ID".into());
    }
    if let Some(id) = &request.agent_id
        && !launch::valid_agent_id(id)
    {
        return Err("Invalid background agent ID".into());
    }
    if !request.cwd.starts_with('/') || request.cwd.len() > 4096 {
        return Err("Invalid working directory".into());
    }
    // A saved preset by id, else an inline custom command, else none.
    let preset = match &request.preset_id {
        Some(id) => Some(
            presets
                .iter()
                .find(|preset| preset.id == *id && preset.provider == provider)
                .cloned()
                .ok_or("Launch preset is unavailable")?,
        ),
        None => request
            .command
            .as_deref()
            .filter(|command| !command.trim().is_empty())
            .map(|command| Preset {
                id: "custom".into(),
                provider: provider.to_owned(),
                command: command.trim().to_owned(),
                args: request.args.clone().unwrap_or_default(),
                ..Preset::default()
            }),
    };
    // The deployed resolution order, then the Gated constraints. The preview
    // has no host-id-keyed settings, so the SSH host default stays unset.
    let profile =
        launch::resolve_roe_profile(request.roe_profile.as_deref(), preset.as_ref(), None)?;
    let custom_command = preset.as_ref().is_some_and(|preset| {
        preset.command != launch::provider_binary(provider).unwrap_or_default()
            || !preset.args.trim().is_empty()
    });
    // The deployed transport rule: a terminal provider, an existing
    // background agent, or a custom command always runs in the terminal.
    let transport = if provider == "terminal" || request.agent_id.is_some() || custom_command {
        "terminal"
    } else {
        request.transport.as_deref().unwrap_or("chat")
    };
    launch::validate_roe_launch(provider, transport, preset.as_ref(), &profile)?;
    if request.transport.as_deref() == Some("chat") && transport != "chat" {
        return Err(
            "This launch requires terminal mode because it uses a custom command or an existing background agent"
                .into(),
        );
    }
    if provider == "terminal" {
        // The deployed plain launch: the account's login shell, interactively,
        // under the same bash -lic wrapper as every managed launch.
        let launch = launch::bash_login_wrapper(&launch::shlex_join_all(&[
            login_shell.to_owned(),
            "-l".to_owned(),
            "-i".to_owned(),
        ]));
        return Ok(ProviderPlan {
            provider: provider.to_owned(),
            cwd: request.cwd.clone(),
            title: launch::normalize_title(provider, request.title.as_deref().unwrap_or("")),
            window: "terminal",
            launch,
            roe_profile: profile,
            preset_id: String::new(),
        });
    }
    if transport == "chat" {
        // Structured chat runs through the persistent worker, not a CLI argv:
        // the plan carries the metadata the placeholder stamps, and the
        // deployed create refuses a custom or non-standard command here.
        if let Some(preset) = preset.as_ref()
            && (preset.command != launch::provider_binary(provider).unwrap_or_default()
                || !preset.args.trim().is_empty())
        {
            return Err(
                "Structured chat requires the standard provider command without custom arguments"
                    .into(),
            );
        }
        return Ok(ProviderPlan {
            provider: provider.to_owned(),
            cwd: request.cwd.clone(),
            title: launch::normalize_title(provider, request.title.as_deref().unwrap_or("")),
            window: "chat",
            launch: String::new(),
            roe_profile: profile,
            preset_id: preset.map(|preset| preset.id).unwrap_or_default(),
        });
    }
    let command = launch::agent_command(
        provider,
        request.conversation_id.as_deref(),
        request.agent_id.as_deref(),
        preset.as_ref(),
        request.instructions.as_deref().unwrap_or(""),
        &profile,
    )?;
    // The deployed extra-argument placement: with a preset the hook arguments
    // lead, otherwise they follow the provider binary. The preview installs no
    // hook script, so only the Gated Claude ask rules can appear here.
    let extra = launch::hook_arguments(
        provider,
        preset.as_ref(),
        request.agent_id.as_deref(),
        &profile,
        None,
        None,
    );
    let command = match preset {
        Some(_) => {
            let mut full = extra.clone();
            full.extend(command);
            full
        }
        None => {
            let mut full = vec![command.first().cloned().ok_or("Empty launch command")?];
            full.extend(extra);
            full.extend(command[1..].to_vec());
            full
        }
    };
    let launch = launch::launch_string(provider, preset.as_ref(), &command, &profile);
    Ok(ProviderPlan {
        provider: provider.to_owned(),
        cwd: request.cwd.clone(),
        title: launch::normalize_title(provider, request.title.as_deref().unwrap_or("")),
        window: if transport == "chat" {
            "chat"
        } else {
            "terminal"
        },
        launch,
        // An attach keeps the original process's mode, which the inventory
        // reports as unknown, exactly as deployed.
        roe_profile: if request.agent_id.is_some() {
            "unknown".to_owned()
        } else {
            profile
        },
        preset_id: preset.map(|preset| preset.id).unwrap_or_default(),
    })
}

/// The deployed interrupt ownership rule: the same managed-session test as
/// stop — the preview must own the attachment, and the row must be one of ours.
pub fn interrupt_target<'a>(
    attached: Option<&'a str>,
    target: &'a str,
    provider: Option<&str>,
) -> Result<&'a str, String> {
    can_stop(attached, target)?;
    match provider.as_deref() {
        Some("codex" | "claude" | "antigravity" | "opencode" | "terminal") => Ok(target),
        _ => Err("This action is only available for AgentC2 sessions".into()),
    }
}

/// The full launch the host receives: the `bash -lic` command the window
/// runs, plus the ownership metadata tmux records so a later inventory can
/// classify the row and stop, rename, interrupt, or resume it.
pub struct ProviderLaunch<'a> {
    pub provider: &'a str,
    pub cwd: &'a str,
    pub title: &'a str,
    pub window: &'a str,
    pub launch: &'a str,
    pub roe_profile: &'a str,
    pub preset_id: &'a str,
}

/// The deployed two-stage create: a detached setup session carries the
/// ownership options while the real window is created under the
/// exit-recording wrapper, then the setup window is removed. `history-limit`
/// is set before the window exists so the pane inherits it. Any failure kills
/// the half-created session, as the deployed cleanup does: nothing partial
/// survives, and the caller never replays an uncertain create.
pub async fn create_provider(
    route: agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
    name: &str,
    launch: &ProviderLaunch<'_>,
) -> Result<(), String> {
    if !is_managed(name) {
        return Err("Only managed sessions can be created".into());
    }
    let wrapper = launch_wrapper_fragment(launch.launch);
    let setup_window = format!("{name}:setup");
    let steps: Vec<Vec<&str>> = vec![
        vec![
            "new-session",
            "-d",
            "-s",
            name,
            "-n",
            "setup",
            "-c",
            launch.cwd,
        ],
        vec!["set-option", "-t", name, "@hq_provider", launch.provider],
        vec!["set-option", "-t", name, "@hq_title", launch.title],
        vec!["set-option", "-t", name, "@hq_cwd", launch.cwd],
        vec!["set-option", "-t", name, "@hq_preset_id", launch.preset_id],
        vec!["set-option", "-t", name, "@hq_roe", launch.roe_profile],
        vec!["set-option", "-t", name, "mouse", "off"],
        vec!["set-option", "-t", name, "history-limit", "50000"],
        vec!["set-window-option", "-t", name, "remain-on-exit", "on"],
        vec![
            "new-window",
            "-t",
            name,
            "-n",
            launch.window,
            "-c",
            launch.cwd,
            &wrapper,
        ],
        vec!["kill-window", "-t", &setup_window],
    ];
    for step in &steps {
        if let Err(error) = agentc2_core::terminal::run_tmux(route, home, step).await {
            // Never leave a session the inventory cannot classify, or a
            // half-created pane behind.
            let _ = agentc2_core::terminal::kill_session(route, home, name).await;
            return Err(format!("The session could not be started: {error}"));
        }
    }
    Ok(())
}

/// The deployed structured-chat create: a placeholder tmux session carrying
/// the ownership metadata, then one worker command that starts the provider.
/// The command ID is derived from the session name, so a same-name retry
/// resolves through the worker's durable receipt instead of replaying a
/// launch. If the command's delivery is uncertain the placeholder stays
/// stamped and the error travels to the caller; nothing is ever replayed.
pub async fn create_chat_session(
    route: agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
    name: &str,
    plan: &ProviderPlan,
    host: crate::chat_connect::ChatHost,
    conversation_id: Option<&str>,
    instructions: &str,
) -> Result<(), String> {
    if !is_managed(name) {
        return Err("Only managed sessions can be created".into());
    }
    let chat_session_id = agentc2_core::launch::chat_session_id(name);
    // An existing placeholder keeps its identity, exactly as deployed: never
    // re-stamp it, and a different identity means the session changed.
    let existing = agentc2_core::terminal::session_option(route, home, name, "@hq_chat_session_id")
        .await
        .map_err(|_| "The chat placeholder could not be read".to_owned())?;
    if !existing.is_empty() {
        if existing != chat_session_id {
            return Err("Managed session identity changed".into());
        }
        return Ok(());
    }
    let wrapper = "printf 'AgentC2 structured chat session. Open Chat to interact.\\n'; while :; do sleep 86400; done";
    agentc2_core::terminal::run_tmux(
        route,
        home,
        &["new-session", "-d", "-s", name, "-c", &plan.cwd, wrapper],
    )
    .await
    .map_err(|error| format!("The chat session could not be started: {error}"))?;
    for (key, value) in [
        ("provider", plan.provider.as_str()),
        ("title", plan.title.as_str()),
        ("cwd", plan.cwd.as_str()),
        ("preset_id", plan.preset_id.as_str()),
        ("worktree", ""),
        ("roe", plan.roe_profile.as_str()),
        ("chat_session_id", chat_session_id.as_str()),
    ] {
        agentc2_core::terminal::run_tmux(
            route,
            home,
            &["set-option", "-t", name, &format!("@hq_{key}"), value],
        )
        .await
        .map_err(|error| format!("The chat session could not be stamped: {error}"))?;
    }
    // One v1 create command, submitted exactly once. A lost acknowledgement is
    // resolved by receipt lookup, never by resubmission.
    let mut payload = serde_json::json!({
        "provider": plan.provider,
        "cwd": plan.cwd,
        "title": plan.title,
        "roeProfile": plan.roe_profile,
        "managedName": name,
        "instructions": instructions,
    });
    if let Some(conversation_id) = conversation_id {
        payload["providerSessionId"] = serde_json::Value::from(conversation_id);
    }
    crate::chat_connect::submit_chat_command(
        host,
        serde_json::json!({
            "protocolVersion": 1,
            "action": "command",
            "command": {
                "protocolVersion": 1,
                "commandId": agentc2_core::launch::chat_command_id(name),
                "operation": "create",
                "payload": payload,
            },
        }),
    )
    .await?;
    Ok(())
}

/// The deployed login shell for a plain terminal launch: the account's shell,
/// with `/bin/bash` as the deployed fallback. Resolved on the host itself, so
/// an SSH launch uses the remote account's shell.
pub async fn login_shell(
    route: agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
) -> String {
    let output = agentc2_core::terminal::run_host_command(
        route,
        home,
        &["sh", "-c", "getent passwd $(id -u) | cut -d: -f7"],
    )
    .await
    .unwrap_or_default();
    let shell = output.trim().to_owned();
    if shell.is_empty() || !shell.starts_with('/') {
        return "/bin/bash".to_owned();
    }
    shell
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(provider: Option<&str>, transport: Option<&str>) -> CreateRequest {
        CreateRequest {
            provider: provider.map(str::to_owned),
            transport: transport.map(str::to_owned),
            cwd: String::from("/work"),
            ..CreateRequest::default()
        }
    }

    #[test]
    fn a_plain_terminal_launch_runs_the_login_shell_under_bash_lic() {
        // The deployed plain launch: the account's shell, interactively, with
        // no permission flag and the terminal window name.
        let plan = provider_plan(&request(None, None), &[], "/usr/bin/zsh").unwrap();
        assert_eq!(plan.provider, "terminal");
        assert_eq!(plan.window, "terminal");
        assert_eq!(plan.roe_profile, "full");
        assert!(plan.preset_id.is_empty());
        assert_eq!(
            plan.launch, "bash -lic '/usr/bin/zsh -l -i'",
            "the deployed bash -lic wrapper carries the shell"
        );
    }

    #[test]
    fn a_provider_launch_defaults_to_chat_and_a_terminal_launch_carries_the_flag() {
        // The deployed transport default for a provider launch is chat, and a
        // chat plan carries the placeholder metadata instead of a CLI argv.
        let plan = provider_plan(&request(Some("codex"), None), &[], "/bin/sh").unwrap();
        assert_eq!(plan.window, "chat");
        assert_eq!(plan.roe_profile, "full");
        assert!(plan.launch.is_empty());
        // A custom command with an explicit chat request is refused with the
        // deployed message: the custom command forces terminal transport, so
        // the chat request can never stand.
        let mut custom_chat = request(Some("codex"), Some("chat"));
        custom_chat.command = Some("my-codex".into());
        assert_eq!(
            provider_plan(&custom_chat, &[], "/bin/sh").unwrap_err(),
            "This launch requires terminal mode because it uses a custom command or an existing background agent"
        );
        // A terminal-transport launch puts the permission flag after the
        // binary, and every provider carries its deployed flag; resume uses
        // it too.
        for (provider, flag) in [
            ("codex", "--dangerously-bypass-approvals-and-sandbox"),
            ("claude", "--dangerously-skip-permissions"),
            ("antigravity", "--dangerously-skip-permissions"),
            ("opencode", "--auto"),
        ] {
            let plan =
                provider_plan(&request(Some(provider), Some("terminal")), &[], "/bin/sh").unwrap();
            assert!(
                plan.launch.contains(flag),
                "{provider} lost its full-permissions flag"
            );
            let mut resume = request(Some(provider), Some("terminal"));
            resume.conversation_id = Some("00000000-0000-4000-8000-000000000000".into());
            let plan = provider_plan(&resume, &[], "/bin/sh").unwrap();
            assert!(
                plan.launch.contains(flag),
                "{provider} resume lost the flag"
            );
            assert!(
                plan.launch.contains("00000000-0000-4000-8000-000000000000"),
                "{provider} resume lost the conversation"
            );
        }
    }

    #[test]
    fn a_gated_launch_uses_the_deployed_restricted_argv_and_stamps_roe() {
        // Codex gated: sandbox read-only with on-request approval, no bypass.
        let mut codex = request(Some("codex"), Some("terminal"));
        codex.roe_profile = Some("gated".into());
        let plan = provider_plan(&codex, &[], "/bin/sh").unwrap();
        assert_eq!(plan.roe_profile, "gated");
        assert!(plan.launch.contains("--sandbox read-only"));
        assert!(plan.launch.contains("--ask-for-approval on-request"));
        assert!(!plan.launch.contains("dangerously"));
        // Claude gated: default permission mode plus the ask rules, and the
        // builtin command shape the deployed gated launch uses.
        let mut claude = request(Some("claude"), Some("terminal"));
        claude.roe_profile = Some("gated".into());
        let plan = provider_plan(&claude, &[], "/bin/sh").unwrap();
        assert!(plan.launch.contains("builtin command claude"));
        assert!(plan.launch.contains("--permission-mode default"));
        assert!(plan.launch.contains("\"ask\""));
        assert!(plan.launch.contains("Bash"));
        assert!(!plan.launch.contains("dangerously"));
        // A Gated antigravity launch is chat-only, exactly as deployed.
        let mut agy = request(Some("antigravity"), Some("terminal"));
        agy.roe_profile = Some("gated".into());
        assert!(provider_plan(&agy, &[], "/bin/sh").is_err());
        let mut agy_chat = request(Some("antigravity"), Some("chat"));
        agy_chat.roe_profile = Some("gated".into());
        assert!(provider_plan(&agy_chat, &[], "/bin/sh").is_ok());
        // Gated opencode and terminal launches are refused.
        let mut opencode = request(Some("opencode"), Some("terminal"));
        opencode.roe_profile = Some("gated".into());
        assert!(provider_plan(&opencode, &[], "/bin/sh").is_err());
    }

    #[test]
    fn a_custom_command_forces_terminal_transport_and_refuses_a_chat_request() {
        // The deployed rule: a custom command or an existing background agent
        // always runs in the terminal, and an explicit chat request for one of
        // those is refused with the deployed message.
        let mut custom = request(Some("claude"), Some("chat"));
        custom.command = Some("claude3".into());
        let error = provider_plan(&custom, &[], "/bin/sh").unwrap_err();
        assert_eq!(
            error,
            "This launch requires terminal mode because it uses a custom command or an existing background agent"
        );
        custom.transport = None;
        let plan = provider_plan(&custom, &[], "/bin/sh").unwrap();
        assert_eq!(plan.window, "terminal");
        assert!(plan.launch.contains("claude3"));
        // An existing agent keeps its original mode: no new permission flag
        // and unknown ROE metadata, as deployed.
        let mut attach = request(Some("claude"), Some("terminal"));
        attach.agent_id = Some("agent-1".into());
        let plan = provider_plan(&attach, &[], "/bin/sh").unwrap();
        assert_eq!(plan.roe_profile, "unknown");
        assert!(plan.launch.contains("attach agent-1"));
        assert!(!plan.launch.contains("dangerously"));
        // Terminal refuses agent launch options, as deployed.
        let mut terminal = request(None, None);
        terminal.instructions = Some("do the thing".into());
        assert_eq!(
            provider_plan(&terminal, &[], "/bin/sh").unwrap_err(),
            "Terminal sessions do not accept agent launch options"
        );
        // Invalid resume and attach identifiers are refused before any host
        // contact.
        let mut bad = request(Some("codex"), Some("terminal"));
        bad.conversation_id = Some("not an id; rm -rf".into());
        assert_eq!(
            provider_plan(&bad, &[], "/bin/sh").unwrap_err(),
            "Invalid conversation ID"
        );
    }

    #[test]
    fn a_saved_preset_resolves_by_id_and_provider_only() {
        let preset = agentc2_core::launch::Preset {
            id: "codex-full".into(),
            provider: "codex".into(),
            command: "codex".into(),
            args: String::new(),
            full_permissions: true,
            ..agentc2_core::launch::Preset::default()
        };
        let mut launch = request(Some("codex"), Some("terminal"));
        launch.preset_id = Some("codex-full".into());
        let plan = provider_plan(&launch, &[preset.clone()], "/bin/sh").unwrap();
        assert_eq!(plan.preset_id, "codex-full");
        assert!(plan.launch.contains("codex"));
        // A preset of another provider is unavailable, as deployed.
        launch.provider = Some("claude".into());
        assert_eq!(
            provider_plan(&launch, &[preset], "/bin/sh").unwrap_err(),
            "Launch preset is unavailable"
        );
    }

    #[test]
    fn only_the_managed_name_shape_can_be_stopped_or_renamed() {
        assert!(is_managed("hq-012345abcdef"));
        for name in [
            "preview-1",
            "hq-012345ABCDEF",
            "hq-012345abcde",
            "hq-012345abcdef0",
            "hq-012345abcdeg",
            "",
        ] {
            assert!(!is_managed(name), "{name}");
        }
        assert_eq!(
            can_stop(Some("hq-012345abcdef"), "preview-1").unwrap_err(),
            "Only managed sessions can be stopped"
        );
        // Attached to one session, asked to stop another: refuse.
        assert_eq!(
            can_stop(Some("hq-012345abcdef"), "hq-abcdef012345").unwrap_err(),
            "Select the managed session before stopping it"
        );
        assert!(can_stop(Some("hq-012345abcdef"), "hq-012345abcdef").is_ok());
        assert!(can_stop(None, "hq-012345abcdef").is_err());
    }

    #[test]
    fn rename_requires_the_attached_session_and_a_different_managed_name() {
        let (from, to) = rename_plan(
            Some("hq-012345abcdef"),
            "hq-012345abcdef",
            "hq-abcdef012345",
        )
        .unwrap();
        assert_eq!((from, to), ("hq-012345abcdef", "hq-abcdef012345"));
        assert_eq!(
            rename_plan(None, "hq-012345abcdef", "hq-abcdef012345").unwrap_err(),
            "Select the managed session before renaming it"
        );
        assert_eq!(
            rename_plan(Some("hq-012345abcdef"), "hq-012345abcdef", "preview-1").unwrap_err(),
            "Only managed sessions can be renamed"
        );
        assert_eq!(
            rename_plan(
                Some("hq-012345abcdef"),
                "hq-012345abcdef",
                "hq-012345abcdef"
            )
            .unwrap_err(),
            "The session already has that name"
        );
    }

    #[test]
    fn launch_plan_matches_the_deployed_wrapper_and_quotes_arguments() {
        let launch = launch_plan(
            "hq-012345abcdef",
            "codex",
            "/work",
            &["bash".into(), "-lic".into(), "codex --model x'y".into()],
        )
        .unwrap();
        assert_eq!(launch.name, "hq-012345abcdef");
        assert_eq!(
            &launch.command[..8],
            [
                "new-session",
                "-d",
                "-s",
                "hq-012345abcdef",
                "-n",
                "chat",
                "-c",
                "/work"
            ]
        );
        let wrapper = &launch.command[8];
        // The exit code is recorded for the pane's own PID, exactly as deployed.
        assert!(wrapper.contains("remain-on-exit on"), "{wrapper}");
        assert!(
            wrapper.contains("@hq_process_exit \"$$:$hq_exit\""),
            "{wrapper}"
        );
        assert!(
            wrapper.contains("if bash -lic 'codex --model x'\\''y';"),
            "{wrapper}"
        );
        assert!(
            wrapper.contains("'\\''"),
            "an embedded quote must be escaped: {wrapper}"
        );
        // A terminal session uses the `terminal` window name.
        let terminal = launch_plan("hq-012345abcdef", "terminal", "/work", &["sh".into()]).unwrap();
        assert_eq!(terminal.command[5], "terminal");
    }

    #[test]
    fn launch_plan_refuses_unmanaged_names_bad_providers_and_relative_paths() {
        assert_eq!(
            launch_plan("preview-1", "codex", "/work", &["codex".into()]).unwrap_err(),
            "Only managed sessions can be created"
        );
        assert_eq!(
            launch_plan("hq-012345abcdef", "vim", "/work", &["vim".into()]).unwrap_err(),
            "Invalid provider"
        );
        assert_eq!(
            launch_plan("hq-012345abcdef", "codex", "work", &["codex".into()]).unwrap_err(),
            "Invalid working directory"
        );
        assert_eq!(
            launch_plan("hq-012345abcdef", "codex", "/work", &[]).unwrap_err(),
            "A launch command is required"
        );
        assert_eq!(
            launch_plan("hq-012345abcdef", "codex", "/work", &[String::new()]).unwrap_err(),
            "A launch command is required"
        );
    }

    #[test]
    fn generated_names_are_unique_and_the_shape_the_inventory_accepts() {
        let names: std::collections::HashSet<String> =
            (0..64).map(|_| new_session_name().unwrap()).collect();
        assert_eq!(names.len(), 64, "names must not repeat");
        for name in &names {
            assert!(is_managed(name), "{name}");
        }
    }

    #[test]
    fn shell_quoting_round_trips_awkward_arguments() {
        assert_eq!(shell_quote("plain"), "plain");
        assert_eq!(shell_quote("with space"), "'with space'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("$HOME;rm -rf"), "'$HOME;rm -rf'");
    }

    #[test]
    fn stop_requires_a_known_provider_option_like_the_deployed_action() {
        for provider in ["codex", "claude", "antigravity", "opencode", "terminal"] {
            assert_eq!(
                stop_plan(Some("hq-012345abcdef"), "hq-012345abcdef", Some(provider)),
                Ok("hq-012345abcdef"),
                "{provider}"
            );
        }
        // A session without a @hq_provider option is not an AgentC2 session.
        assert_eq!(
            stop_plan(Some("hq-012345abcdef"), "hq-012345abcdef", None).unwrap_err(),
            "This action is only available for AgentC2 sessions"
        );
        assert_eq!(
            stop_plan(Some("hq-012345abcdef"), "hq-012345abcdef", Some("vim")).unwrap_err(),
            "This action is only available for AgentC2 sessions"
        );
        // Ownership checks still come first.
        assert!(stop_plan(None, "hq-012345abcdef", Some("codex")).is_err());
        // Rename needs the same ownership evidence and a managed target.
        assert_eq!(
            rename_target(
                Some("hq-012345abcdef"),
                "hq-012345abcdef",
                "hq-abcdef012345",
                Some("codex")
            ),
            Ok(("hq-012345abcdef", "hq-abcdef012345"))
        );
        assert_eq!(
            rename_target(
                Some("hq-012345abcdef"),
                "hq-012345abcdef",
                "hq-abcdef012345",
                None
            )
            .unwrap_err(),
            "This action is only available for AgentC2 sessions"
        );
        assert!(
            rename_target(
                Some("preview-1"),
                "preview-1",
                "hq-abcdef012345",
                Some("codex")
            )
            .is_err()
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tmux_env {
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// `TMUX_TMPDIR` is process-wide, so tests that set it take this lock.
    pub(super) fn lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }
}

#[cfg(all(test, target_os = "linux"))]
mod launch_proof {
    use super::*;

    /// The wrapper must produce an argv that real tmux accepts and whose
    /// `@hq_process_exit` is the `$$:$status` the inventory parses. A string
    /// comparison cannot catch a shell quoting mistake; this runs it.
    #[test]
    fn the_launch_plan_runs_under_real_tmux_and_records_the_exit() {
        let scratch = tempfile::tempdir().unwrap();
        // Both the direct calls and the inventory read the ambient socket dir,
        // which is process-wide: share the lock with the create proof.
        let _serial = super::tmux_env::lock();
        let previous = std::env::var_os("TMUX_TMPDIR");
        // SAFETY: this test owns the process environment for its duration and
        // no other test in this binary reads TMUX_TMPDIR.
        unsafe { std::env::set_var("TMUX_TMPDIR", scratch.path()) };
        let name = "hq-012345abcdef";
        // A failing command proves the non-zero branch of the wrapper.
        let launch = launch_plan(
            name,
            "terminal",
            "/tmp",
            &["sh".into(), "-c".into(), "exit 7".into()],
        )
        .unwrap();
        let tmux = |args: &[&str]| {
            let output = std::process::Command::new("tmux")
                .args(args)
                .env_remove("TMUX")
                .output()
                .unwrap();
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            )
        };
        let _ = tmux(&["kill-session", "-t", name]);
        let args: Vec<&str> = launch.command.iter().map(String::as_str).collect();
        assert_eq!(launch.provider, "terminal");
        let started = tmux(&args);
        assert!(
            started.0,
            "tmux rejected the generated command: {started:?}"
        );
        // The pane exits immediately; wait for the wrapper to record the status.
        let mut recorded = String::new();
        for _ in 0..50 {
            let (ok, value) = tmux(&["show-options", "-p", "-t", name, "-v", "@hq_process_exit"]);
            if ok && !value.is_empty() {
                recorded = value;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let (pid, status) = recorded
            .split_once(':')
            .unwrap_or_else(|| panic!("no exit recorded; got {recorded:?}"));
        assert!(
            pid.parse::<u32>().is_ok(),
            "pid must be numeric: {recorded}"
        );
        assert_eq!(status, "7", "the wrapper must record the real exit code");
        // The exited session is still listed (remain-on-exit) once its provider
        // option is recorded, and the inventory reads the wrapper's own
        // `@hq_process_exit` format.
        let _ = tmux(&["set-option", "-t", name, "@hq_provider", &launch.provider]);
        let listed = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(agentc2_core::terminal::list_sessions(
                agentc2_core::terminal::Route::Local,
                scratch.path(),
            ))
            .unwrap_or_else(|error| {
                let probe = std::process::Command::new("tmux")
                    .args(["list-sessions"])
                    .output()
                    .map(|o| {
                        (
                            o.status.code(),
                            String::from_utf8_lossy(&o.stderr).to_string(),
                        )
                    })
                    .unwrap_or((None, "tmux missing".into()));
                panic!("inventory could not read the route: {error}; ambient={probe:?}")
            });
        let row = listed
            .iter()
            .find(|row| row.id == name)
            .expect("the launched session must appear in the inventory");
        assert_eq!(row.provider, "terminal");
        let _ = tmux(&["kill-session", "-t", name]);
        // SAFETY: see the set above.
        unsafe {
            match previous {
                Some(value) => std::env::set_var("TMUX_TMPDIR", value),
                None => std::env::remove_var("TMUX_TMPDIR"),
            }
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod create_provider_proof {
    use super::*;

    /// The deployed two-stage create under real tmux: the ownership metadata
    /// the inventory reads back, `mouse off`, `history-limit` 50000 set before
    /// the window exists, one window after the setup window is removed, and
    /// the exit-recording wrapper — the same assertions the deployed
    /// launch-modes check makes about a real provider launch.
    #[test]
    fn the_provider_create_stamps_metadata_and_records_the_exit() {
        let scratch = tempfile::tempdir().unwrap();
        // SAFETY: the shared lock serialises environment changes, and the
        // previous value is restored before returning.
        let _serial = super::tmux_env::lock();
        let previous = std::env::var_os("TMUX_TMPDIR");
        unsafe { std::env::set_var("TMUX_TMPDIR", scratch.path()) };
        let name = "hq-fedcba987654";
        // A failing command stands in for the provider CLI, which is not
        // installed on this host; the create path never sees the difference.
        let plan = ProviderLaunch {
            provider: "codex",
            cwd: "/tmp",
            title: "AgentC2 launch permissions test",
            window: "terminal",
            launch: "bash -lic 'exit 7'",
            roe_profile: "full",
            preset_id: "codex-full",
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let created = runtime.block_on(create_provider(
            agentc2_core::terminal::Route::Local,
            scratch.path(),
            name,
            &plan,
        ));
        let tmux = |args: &[&str]| {
            let output = std::process::Command::new("tmux")
                .args(args)
                .env_remove("TMUX")
                .output()
                .unwrap();
            (
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).trim().to_owned(),
            )
        };
        // The setup window is gone: one window carries the launch.
        let (ok, value) = tmux(&[
            "display-message",
            "-p",
            "-t",
            name,
            "#{history_limit}|#{session_windows}",
        ]);
        assert!(ok, "the created session must be readable by tmux");
        assert_eq!(
            value, "50000|1",
            "the deployed history limit and window count"
        );
        for (option, expected) in [
            ("@hq_provider", "codex"),
            ("@hq_title", "AgentC2 launch permissions test"),
            ("@hq_cwd", "/tmp"),
            ("@hq_preset_id", "codex-full"),
            ("@hq_roe", "full"),
        ] {
            let (ok, value) = tmux(&["show-options", "-qv", "-t", name, option]);
            assert!(
                ok && value == expected,
                "{option} read back {value:?}, want {expected:?}"
            );
        }
        let (ok, value) = tmux(&["show-options", "-qv", "-t", name, "mouse"]);
        assert!(
            ok && value == "off",
            "the deployed create turns mouse mode off"
        );
        // The pane exits immediately; wait for the wrapper to record the status.
        let mut recorded = String::new();
        for _ in 0..50 {
            let (ok, value) =
                // @hq_process_exit is a pane option: the `-p` scope read the
                // launch proof uses, not the session-scope `-qv`.
                tmux(&["show-options", "-p", "-t", name, "-v", "@hq_process_exit"]);
            if ok && !value.is_empty() {
                recorded = value;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let (_, status) = recorded
            .split_once(':')
            .unwrap_or_else(|| panic!("no exit recorded; got {recorded:?}"));
        assert_eq!(status, "7", "the wrapper must record the real exit code");
        // The inventory reads the stamped metadata back, so a later stop,
        // rename, interrupt, and resume all classify the row.
        let listed = runtime
            .block_on(agentc2_core::terminal::list_sessions(
                agentc2_core::terminal::Route::Local,
                scratch.path(),
            ))
            .unwrap_or_else(|error| panic!("inventory failed: {error}"));
        let _ = runtime.block_on(agentc2_core::terminal::kill_session(
            agentc2_core::terminal::Route::Local,
            scratch.path(),
            name,
        ));
        unsafe {
            match previous {
                Some(value) => std::env::set_var("TMUX_TMPDIR", value),
                None => std::env::remove_var("TMUX_TMPDIR"),
            }
        }
        assert!(created.is_ok(), "the create must succeed: {created:?}");
        let row = listed
            .iter()
            .find(|row| row.id == name)
            .expect("the created session must be listed");
        assert_eq!(row.provider, "codex");
        assert_eq!(row.kind, "managed");
        assert_eq!(row.title, "AgentC2 launch permissions test");
        assert_eq!(row.roe_profile, "full");
        assert_eq!(row.cwd, "/tmp");
        assert_eq!(row.preset_id, "codex-full");
        assert_eq!(row.state, "exited");
        assert_eq!(row.exit_code, Some(7));
    }
}

#[cfg(all(test, target_os = "linux"))]
mod create_proof {
    use super::*;

    /// Creating end to end: the session appears as a managed row with the
    /// provider recorded, which is what stop, rename, and the phone all rely on.
    #[test]
    fn creating_a_session_records_the_provider_so_it_is_recognised() {
        let scratch = tempfile::tempdir().unwrap();
        // SAFETY: the shared lock serialises environment changes, and the
        // previous value is restored before returning.
        let _serial = super::tmux_env::lock();
        let previous = std::env::var_os("TMUX_TMPDIR");
        unsafe { std::env::set_var("TMUX_TMPDIR", scratch.path()) };

        let name = "hq-012345abcdea";
        let launch = launch_plan(
            name,
            "terminal",
            "/tmp",
            &["sh".into(), "-c".into(), "exec sleep 30".into()],
        )
        .unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let created = runtime.block_on(create(
            agentc2_core::terminal::Route::Local,
            scratch.path(),
            &launch,
        ));
        let listed = runtime
            .block_on(agentc2_core::terminal::list_sessions(
                agentc2_core::terminal::Route::Local,
                scratch.path(),
            ))
            .unwrap_or_else(|error| panic!("inventory failed: {error}"));
        let _ = runtime.block_on(agentc2_core::terminal::kill_session(
            agentc2_core::terminal::Route::Local,
            scratch.path(),
            name,
        ));
        unsafe {
            match previous {
                Some(value) => std::env::set_var("TMUX_TMPDIR", value),
                None => std::env::remove_var("TMUX_TMPDIR"),
            }
        }
        assert_eq!(created.as_deref(), Ok(name));
        let row = listed
            .iter()
            .find(|row| row.id == name)
            .expect("the created session must be listed");
        assert_eq!(row.provider, "terminal");
        assert_eq!(row.kind, "managed");
        assert_eq!(row.state, "live");
    }
}
