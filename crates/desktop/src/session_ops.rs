//! Writable session lifecycle: switching, stopping, and renaming the attached
//! tmux session, plus refusing a stop for anything not owned here.
//!
//! Stopping a session means ending it on the host; stopping a *client* is
//! detach and never goes through here. Every rule below mirrors the deployed
//! managed-session-only rule: the preview may only stop what it attached.

/// Fixed IPC classification for a refusal made before any launch mutation.
/// Other errors remain unclassified because their delivery may be uncertain.
pub(crate) const PRE_LAUNCH_REJECTION_PREFIX: &str = "AGENTC2_PRE_LAUNCH_REJECTION: ";

pub(crate) fn prelaunch_rejection(message: impl Into<String>) -> String {
    format!("{PRE_LAUNCH_REJECTION_PREFIX}{}", message.into())
}

pub(crate) fn split_prelaunch_rejection(error: String) -> (String, bool) {
    if let Some(message) = error.strip_prefix(PRE_LAUNCH_REJECTION_PREFIX) {
        (message.to_owned(), true)
    } else {
        (error, false)
    }
}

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

/// Remove the deployed private hook directory after a confirmed local stop.
/// Parent and target symlinks are refused rather than followed.
pub(super) fn cleanup_local_hook(home: &std::path::Path, name: &str) -> Result<(), String> {
    let failure =
        |detail: String| format!("Session stopped, but private hook cleanup failed: {detail}");
    if !is_managed(name) {
        return Err(failure("invalid managed session name".into()));
    }
    let root = home.join(agentc2_core::hook_events::HOOK_ROOT);
    for path in [home.join(".cache"), root.clone()] {
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {}
            Ok(_) => return Err(failure("unsafe hook parent".into())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(failure(error.to_string())),
        }
    }
    let directory = root.join(name);
    match std::fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => return Err(failure("unsafe hook directory".into())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(failure(error.to_string())),
    }
    std::fs::remove_dir_all(directory).map_err(|error| failure(error.to_string()))
}

/// Clean the execution home after a confirmed local stop. Windows tmux runs
/// through WSL, so route-aware callers use the deployed helper instead of
/// treating a Windows `Path` as the execution home.
pub(super) fn cleanup_stopped_hook(home: &std::path::Path, name: &str) -> Result<(), String> {
    #[cfg(windows)]
    {
        let _ = (home, name);
        // Defensive fallback: direct deletion must never target a Windows path.
        Err("WSL helper cleanup is required on Windows".into())
    }
    #[cfg(not(windows))]
    {
        cleanup_local_hook(home, name)
    }
}

/// The deployed session-title rule: 1–100 characters without control
/// characters, trimmed. A rename updates this title and keeps the session
/// name stable, so the title is the only user-facing rename surface.
pub fn validate_title(title: &str) -> Result<String, String> {
    let trimmed = title.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(|ch| ch.is_control())
        || trimmed.encode_utf16().count() > 100
    {
        return Err("Use a session title of 1–100 characters without control characters".into());
    }
    Ok(trimmed.to_owned())
}

/// The deployed exit-recording wrapper around an already-assembled launch
/// fragment. The provider plan's `bash -lic` string is shell-complete, so it
/// goes into the `if` unquoted, exactly as the deployed create embeds it.
pub fn launch_wrapper_fragment(launch: &str) -> String {
    format!(
        "tmux set-window-option -t \"$TMUX_PANE\" remain-on-exit on;          tmux set-option -pu -t \"$TMUX_PANE\" @hq_process_exit;          if {launch}; then hq_exit=0; else hq_exit=$?; fi;          tmux set-option -p -t \"$TMUX_PANE\" @hq_process_exit \"$$:$hq_exit\" || :;          exit \"$hq_exit\""
    )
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
    pub host_id: Option<String>,
    pub route: Option<serde_json::Value>,
    pub roe_profile: Option<String>,
    pub model: Option<String>,
    /// The deployed launch identity: one per dialog operation, so a retry of
    /// the same launch keeps one managed name instead of minting a second.
    pub launch_id: Option<String>,
    /// The deployed isolated-task input: `worktree` carries the operationId,
    /// repository, baseRef, and slug the worktree service provisions from.
    pub worktree: Option<serde_json::Value>,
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
    pub install_hook: bool,
    pub roe_profile: String,
    pub preset_id: String,
    /// The starting instructions actually launched: the request's, else the
    /// preset's, exactly as the deployed dialog seeds its fields.
    pub instructions: String,
    pub model: Option<String>,
}

/// The deployed launch rule set: validation, preset resolution, the ROE
/// resolution order, transport selection, and the provider argv assembly.
/// `login_shell` is the account shell the host resolved for a plain terminal
/// launch; it is unused for provider launches.
#[cfg(test)]
fn provider_plan(
    request: &CreateRequest,
    presets: &[agentc2_core::launch::Preset],
    login_shell: &str,
    host_roe_default: Option<&str>,
) -> Result<ProviderPlan, String> {
    provider_plan_with_hook(request, presets, login_shell, host_roe_default, None)
}

pub(super) fn provider_plan_with_hook(
    request: &CreateRequest,
    presets: &[agentc2_core::launch::Preset],
    login_shell: &str,
    host_roe_default: Option<&str>,
    hook_path: Option<&str>,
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
        worktree: request.worktree.clone(),
        roe_profile: request.roe_profile.clone(),
        launch_id: request.launch_id.clone(),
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
    // Empty means "the host's home directory", as deployed; a supplied path
    // must be absolute here and must exist on the host before anything is
    // launched, so a missing directory can never fall back to home silently.
    if !request.cwd.is_empty() && (!request.cwd.starts_with('/') || request.cwd.len() > 4096) {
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
    // The deployed resolution order: override, preset profile, the saved host
    // default, then the legacy preset behavior. A configured Gated host must
    // not launch with Full permissions because the default was dropped.
    let profile = launch::resolve_roe_profile(
        request.roe_profile.as_deref(),
        preset.as_ref(),
        host_roe_default,
    )?;
    // The deployed dialog seeds cwd and instructions from the selected
    // preset; an explicit request value always wins.
    let cwd = if request.cwd.is_empty() {
        preset
            .as_ref()
            .map_or("", |preset| preset.cwd.as_str())
            .to_owned()
    } else {
        request.cwd.clone()
    };
    let instructions = if request.instructions.as_deref().unwrap_or("").is_empty() {
        preset
            .as_ref()
            .map_or("", |preset| preset.instructions.as_str())
            .to_owned()
    } else {
        request.instructions.clone().unwrap_or_default()
    };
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
    if request.model.as_ref().is_some_and(|model| {
        transport != "chat"
            || model.is_empty()
            || model.encode_utf16().count() > 200
            || model
                .chars()
                .any(|ch| ch.is_whitespace() || ch.is_control())
    }) {
        return Err("Invalid launch model for the selected interaction mode".into());
    }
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
            cwd: cwd.clone(),
            title: launch::normalize_title(provider, request.title.as_deref().unwrap_or("")),
            window: "terminal",
            launch,
            install_hook: false,
            roe_profile: profile,
            preset_id: String::new(),
            instructions: instructions.clone(),
            model: None,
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
            cwd: cwd.clone(),
            title: launch::normalize_title(provider, request.title.as_deref().unwrap_or("")),
            window: "chat",
            launch: String::new(),
            install_hook: false,
            roe_profile: profile,
            preset_id: preset.map(|preset| preset.id).unwrap_or_default(),
            instructions: instructions.clone(),
            model: request.model.clone(),
        });
    }
    let command = launch::agent_command(
        provider,
        request.conversation_id.as_deref(),
        request.agent_id.as_deref(),
        preset.as_ref(),
        &instructions,
        &profile,
    )?;
    // Only the local Claude terminal adapter installs the deployed hook.
    let hook_path = hook_path.filter(|_| {
        provider == "claude"
            && request.agent_id.is_none()
            && preset.as_ref().is_none_or(|preset| preset.attention_hooks)
    });
    let extra = launch::hook_arguments(
        provider,
        preset.as_ref(),
        request.agent_id.as_deref(),
        &profile,
        hook_path.map(|_| "deployed"),
        hook_path,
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
        cwd,
        title: launch::normalize_title(provider, request.title.as_deref().unwrap_or("")),
        window: if transport == "chat" {
            "chat"
        } else {
            "terminal"
        },
        launch,
        install_hook: hook_path.is_some(),
        // An attach keeps the original process's mode, which the inventory
        // reports as unknown, exactly as deployed.
        roe_profile: if request.agent_id.is_some() {
            "unknown".to_owned()
        } else {
            profile
        },
        preset_id: preset.map(|preset| preset.id).unwrap_or_default(),
        instructions,
        model: None,
    })
}

/// The deployed ownership test, read from the session itself: only a session
/// carrying a known `@hq_provider` option may be stopped, interrupted, or
/// renamed. An inventory row's provider can be inferred for an unowned pane,
/// so it never authorizes a mutation.
pub async fn verify_owner(
    route: agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
    name: &str,
) -> Result<String, String> {
    match agentc2_core::terminal::session_option(route, home, name, "@hq_provider").await {
        Some(provider)
            if matches!(
                provider.as_str(),
                "codex" | "claude" | "antigravity" | "opencode" | "terminal"
            ) =>
        {
            Ok(provider)
        }
        _ => Err("This action is only available for AgentC2 sessions".into()),
    }
}

/// Verify ownership on the exact resolved session id used for a stop. Unlike
/// the deployed read used by rename/interrupt, an unreadable id is an error,
/// never evidence that the session is absent or unowned.
pub async fn verify_owner_id(
    route: agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
    id: &str,
) -> Result<String, String> {
    let provider = agentc2_core::terminal::session_option_checked(route, home, id, "@hq_provider")
        .await
        .map_err(|error| format!("The session ownership could not be read: {error}"))?;
    match provider {
        Some(provider)
            if matches!(
                provider.as_str(),
                "codex" | "claude" | "antigravity" | "opencode" | "terminal"
            ) =>
        {
            Ok(provider)
        }
        _ => Err("This action is only available for AgentC2 sessions".into()),
    }
}

/// Route a structured chat stop or interrupt through the worker: the placeholder
/// pane only hosts the chat session, so Ctrl-C or kill-session on it would
/// leave the provider running under worker control.
pub async fn chat_control(
    host: crate::chat_connect::ChatHost,
    chat_session_id: &str,
    operation: &str,
) -> Result<(), String> {
    crate::chat_connect::submit_chat_command(
        host,
        serde_json::json!({
            "protocolVersion": 1,
            "action": "command",
            "command": {
                "protocolVersion": 1,
                "commandId": agentc2_core::launch::new_command_id(),
                "operation": operation,
                "sessionId": chat_session_id,
                "payload": {},
            },
        }),
    )
    .await
    .map(|_| ())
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
    /// The isolated worktree operation this session belongs to; stamped as
    /// `@hq_worktree` so the worktree service can reconcile the session.
    pub worktree: Option<&'a str>,
}

/// The deployed two-stage create: a detached setup session carries the
/// ownership options while the real window is created under the
/// exit-recording wrapper, then the setup window is removed. `history-limit`
/// is set before the window exists so the pane inherits it. Any failure kills
/// the half-created session, as the deployed cleanup does: nothing partial
/// survives, and the caller never replays an uncertain create.
/// The execution host's history lock for one launch: the local flock on
/// this machine (Unix) or the default WSL distribution (Windows), and the
/// remote holder over the deployed strict ssh arguments for SSH hosts.
pub(super) fn acquire_history_lock(
    route: &agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
) -> Result<agentc2_host::history_lock::HistoryLock, String> {
    match route {
        agentc2_core::terminal::Route::Local => {
            agentc2_host::history_lock::acquire_local(home).map_err(|error| error.to_string())
        }
        agentc2_core::terminal::Route::Ssh { target, port } => {
            agentc2_host::history_lock::acquire_remote(target, *port)
                .map_err(|error| error.to_string())
        }
    }
}

pub async fn create_provider(
    route: agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
    name: &str,
    launch: &ProviderLaunch<'_>,
    authorize: impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    if !is_managed(name) {
        return Err(prelaunch_rejection("Only managed sessions can be created"));
    }
    // The caller holds the host's history lock for the whole launch: a Rust
    // launch and another desktop's cleanup must never interleave on the same
    // execution host.
    // Retry reconciliation: a previous attempt with this operation identity
    // may already have created the session, or may have died midway. The
    // presence read distinguishes a confirmed absence from an unknown state.
    // Reconcile a matching launch or refuse the occupied name. Only this call's
    // newly created session can be removed during rollback.
    let presence = agentc2_core::terminal::session_presence(route, home, name)
        .await
        .map_err(|error| format!("The session could not be reconciled: {error}"))?;
    if let Some(id) = presence {
        for (option, expected) in [
            ("@hq_provider", launch.provider),
            ("@hq_preset_id", launch.preset_id),
            ("@hq_cwd", launch.cwd),
            ("@hq_roe", launch.roe_profile),
            ("@hq_chat_session_id", ""),
        ] {
            let actual = agentc2_core::terminal::session_option_checked(route, home, &id, option)
                .await
                .map_err(|error| format!("The session could not be reconciled: {error}"))?;
            if actual.as_deref().unwrap_or_default() != expected {
                return Err(
                    "A different session already uses this launch identity; refresh sessions"
                        .into(),
                );
            }
        }
        let pending = verify_worktree_reservation(route, home, &id, launch.worktree).await?;
        let windows = agentc2_core::terminal::run_tmux_output(
            route,
            home,
            &["list-windows", "-t", &id, "-F", "#{window_name}"],
        )
        .await
        .map_err(|error| format!("The session could not be reconciled: {error}"))?;
        return if windows
            .split(|byte| *byte == b'\n')
            .any(|window| window == launch.window.as_bytes())
        {
            if let Some(operation_id) = pending {
                authorize()?;
                mark_launched_worktree(route, home, &id, operation_id).await?;
            }
            Ok(())
        } else {
            Err("The previous launch could not be confirmed; inspect the session before trying again".into())
        };
    }
    // The absence read above confirms that this attempt has not created a
    // session yet; authorization refusal is therefore a safe pre-launch rejection.
    authorize().map_err(prelaunch_rejection)?;
    let wrapper = launch_wrapper_fragment(launch.launch);
    let id = create_tmux_session(
        route,
        home,
        &[
            "new-session",
            "-P",
            "-F",
            "#{session_id}",
            "-d",
            "-s",
            name,
            "-n",
            "setup",
            "-c",
            launch.cwd,
        ],
    )
    .await?;
    let setup_window = format!("{id}:setup");
    let steps = [
        vec!["set-option", "-t", &id, "@hq_provider", launch.provider],
        vec!["set-option", "-t", &id, "@hq_title", launch.title],
        vec!["set-option", "-t", &id, "@hq_cwd", launch.cwd],
        vec!["set-option", "-t", &id, "@hq_preset_id", launch.preset_id],
        vec!["set-option", "-t", &id, "@hq_roe", launch.roe_profile],
        vec!["set-option", "-t", &id, "mouse", "off"],
        vec!["set-option", "-t", &id, "history-limit", "50000"],
        vec!["set-window-option", "-t", &id, "remain-on-exit", "on"],
    ];
    for step in &steps {
        if let Err(error) = agentc2_core::terminal::run_tmux(route, home, step).await {
            // Never leave a session the inventory cannot classify, or a
            // half-created pane behind. This attempt demonstrably created
            // the session — the id resolved above — so the cleanup binds to
            // that id, never to a name that could resolve elsewhere.
            let _ = agentc2_core::terminal::kill_session_by_id(route, home, &id).await;
            return Err(format!("The session could not be started: {error}"));
        }
    }
    stamp_worktree_reservation(route, home, &id, launch.worktree).await?;
    authorize()?;
    agentc2_core::terminal::run_tmux(
        route,
        home,
        &[
            "new-window",
            "-t",
            &id,
            "-n",
            launch.window,
            "-c",
            launch.cwd,
            &wrapper,
        ],
    )
    .await
    .map_err(|_| {
        "The terminal launch outcome could not be confirmed; refresh sessions".to_owned()
    })?;
    if let Some(operation_id) = launch.worktree {
        mark_launched_worktree(route, home, &id, operation_id).await?;
    }
    // With the provider window confirmed, a lost setup-window cleanup reply
    // cannot change the result of the launch or authorize a second launch.
    let _ =
        agentc2_core::terminal::run_tmux(route, home, &["kill-window", "-t", &setup_window]).await;
    Ok(())
}

async fn create_tmux_session(
    route: agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
    args: &[&str],
) -> Result<String, String> {
    let output = agentc2_core::terminal::run_tmux_output(route, home, args)
        .await
        .map_err(|error| format!("The session could not be started: {error}"))?;
    let text =
        String::from_utf8(output).map_err(|_| "The created session could not be identified")?;
    let id = text.trim();
    if !id.strip_prefix('$').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    }) {
        return Err("The created session could not be identified".into());
    }
    Ok(id.to_owned())
}

async fn mark_launched_worktree(
    route: agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
    id: &str,
    operation_id: &str,
) -> Result<(), String> {
    // Worktree recovery treats this marker as proof of a launch. Wait for a
    // terminal window or an accepted worker receipt before stamping it.
    agentc2_core::terminal::run_tmux(
        route,
        home,
        &["set-option", "-t", id, "@hq_worktree", operation_id],
    )
    .await
    .map_err(|_| {
        "The session was launched, but the worktree could not be confirmed; inspect the session"
            .into()
    })
}

async fn stamp_worktree_reservation(
    route: agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
    id: &str,
    worktree: Option<&str>,
) -> Result<(), String> {
    if let Some(operation) = worktree {
        agentc2_core::terminal::run_tmux(
            route,
            home,
            &["set-option", "-t", id, "@hq_worktree_pending", operation],
        )
        .await
        .map_err(|error| format!("The worktree launch could not be reserved: {error}"))?;
    }
    Ok(())
}

async fn verify_worktree_reservation<'a>(
    route: agentc2_core::terminal::Route<'_>,
    home: &std::path::Path,
    id: &str,
    worktree: Option<&'a str>,
) -> Result<Option<&'a str>, String> {
    let marker = agentc2_core::terminal::session_option_checked(route, home, id, "@hq_worktree")
        .await
        .map_err(|error| error.to_string())?;
    if marker.as_deref() == worktree {
        return Ok(None);
    }
    if marker.is_none()
        && let Some(operation) = worktree
    {
        let pending =
            agentc2_core::terminal::session_option_checked(route, home, id, "@hq_worktree_pending")
                .await
                .map_err(|error| error.to_string())?;
        if pending.as_deref() == Some(operation) {
            return Ok(Some(operation));
        }
    }
    Err("A different session already uses this launch identity; refresh sessions".into())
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
    conversation_id: Option<&str>,
    worktree: Option<&str>,
    authorize: impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    if !is_managed(name) {
        return Err(prelaunch_rejection("Only managed sessions can be created"));
    }
    // The caller holds the host's history lock for the whole launch: a Rust
    // launch and another desktop's cleanup must never interleave on the same
    // execution host.
    let chat_session_id = agentc2_core::launch::chat_session_id(name);
    let command_id = agentc2_core::launch::chat_command_id(name);
    let host = match route {
        agentc2_core::terminal::Route::Local => crate::chat_connect::ChatHost::Local,
        agentc2_core::terminal::Route::Ssh { target, port } => crate::chat_connect::ChatHost::Ssh {
            target: target.into(),
            port,
        },
    };
    let existing = agentc2_core::terminal::session_presence(route, home, name)
        .await
        .map_err(|error| format!("The session could not be reconciled: {error}"))?;
    if let Some(id) = existing {
        for (option, expected) in [
            ("@hq_chat_session_id", chat_session_id.as_str()),
            ("@hq_provider", plan.provider.as_str()),
            ("@hq_preset_id", plan.preset_id.as_str()),
            ("@hq_cwd", plan.cwd.as_str()),
        ] {
            let value = agentc2_core::terminal::session_option_checked(route, home, &id, option)
                .await
                .map_err(|error| format!("The session could not be reconciled: {error}"))?;
            if value.as_deref().unwrap_or_default() != expected {
                return Err("Managed session identity changed; refresh sessions".into());
            }
        }
        let pending = verify_worktree_reservation(route, home, &id, worktree).await?;
        confirm_chat_create(host, &command_id).await?;
        if let Some(operation) = pending {
            authorize()?;
            mark_launched_worktree(route, home, &id, operation).await?;
        }
        return Ok(());
    }
    // As in the provider path, a confirmed absence precedes this authorization.
    authorize().map_err(prelaunch_rejection)?;
    let id = {
        let wrapper = "printf 'AgentC2 structured chat session. Open Chat to interact.\\n'; while :; do sleep 86400; done";
        let id = create_tmux_session(
            route,
            home,
            &[
                "new-session",
                "-P",
                "-F",
                "#{session_id}",
                "-d",
                "-s",
                name,
                "-c",
                &plan.cwd,
                wrapper,
            ],
        )
        .await?;
        for (key, value) in [
            ("provider", plan.provider.as_str()),
            ("title", plan.title.as_str()),
            ("cwd", plan.cwd.as_str()),
            ("preset_id", plan.preset_id.as_str()),
            ("roe", plan.roe_profile.as_str()),
            ("chat_session_id", chat_session_id.as_str()),
        ] {
            agentc2_core::terminal::run_tmux(
                route,
                home,
                &["set-option", "-t", &id, &format!("@hq_{key}"), value],
            )
            .await
            .map_err(|error| format!("The chat session could not be stamped: {error}"))?;
        }
        stamp_worktree_reservation(route, home, &id, worktree).await?;
        id
    };
    // One v1 create command, submitted exactly once. A lost acknowledgement is
    // resolved by receipt lookup, never by resubmission.
    let mut payload = serde_json::json!({
        "provider": plan.provider,
        "cwd": plan.cwd,
        "title": plan.title,
        "roeProfile": plan.roe_profile,
        "managedName": name,
        "instructions": plan.instructions.as_str(),
    });
    if let Some(conversation_id) = conversation_id {
        payload["providerSessionId"] = serde_json::Value::from(conversation_id);
    }
    if let Some(model) = &plan.model {
        payload["model"] = serde_json::Value::from(model.as_str());
    }
    authorize()?;
    let submitted = crate::chat_connect::submit_chat_command(
        host.clone(),
        serde_json::json!({
            "protocolVersion": 1,
            "action": "command",
            "command": {
                "protocolVersion": 1,
                "commandId": command_id,
                "operation": "create",
                "payload": payload,
            },
        }),
    )
    .await;
    if !submitted.as_ref().is_ok_and(|reply| {
        matches!(
            reply["state"].as_str(),
            Some("accepted" | "dispatching" | "completed")
        )
    }) {
        confirm_chat_create(host, &command_id).await?;
    }
    if let Some(operation_id) = worktree {
        mark_launched_worktree(route, home, &id, operation_id).await?;
    }
    Ok(())
}

async fn confirm_chat_create(
    host: crate::chat_connect::ChatHost,
    command_id: &str,
) -> Result<(), String> {
    let receipt = crate::chat_connect::create_receipt_state(host, command_id).await;
    match receipt.as_ref().map(|state| state.as_deref()) {
        Ok(Some("accepted" | "dispatching" | "completed")) => Ok(()),
        Ok(Some("failed")) => Err("The structured chat create failed; inspect the session before retrying".into()),
        _ => Err("The structured chat launch outcome is unknown; inspect the session before trying again".into()),
    }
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
        let plan = provider_plan(&request(None, None), &[], "/usr/bin/zsh", None).unwrap();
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
        let plan = provider_plan(&request(Some("codex"), None), &[], "/bin/sh", None).unwrap();
        assert_eq!(plan.window, "chat");
        assert_eq!(plan.roe_profile, "full");
        assert!(plan.launch.is_empty());
        // A custom command with an explicit chat request is refused with the
        // deployed message: the custom command forces terminal transport, so
        // the chat request can never stand.
        let mut custom_chat = request(Some("codex"), Some("chat"));
        custom_chat.command = Some("my-codex".into());
        assert_eq!(
            provider_plan(&custom_chat, &[], "/bin/sh", None).unwrap_err(),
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
            let plan = provider_plan(
                &request(Some(provider), Some("terminal")),
                &[],
                "/bin/sh",
                None,
            )
            .unwrap();
            assert!(
                plan.launch.contains(flag),
                "{provider} lost its full-permissions flag"
            );
            let mut resume = request(Some(provider), Some("terminal"));
            resume.conversation_id = Some("00000000-0000-4000-8000-000000000000".into());
            let plan = provider_plan(&resume, &[], "/bin/sh", None).unwrap();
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
        let plan = provider_plan(&codex, &[], "/bin/sh", None).unwrap();
        assert_eq!(plan.roe_profile, "gated");
        assert!(plan.launch.contains("--sandbox read-only"));
        assert!(plan.launch.contains("--ask-for-approval on-request"));
        assert!(!plan.launch.contains("dangerously"));
        // Claude gated: default permission mode plus the ask rules, and the
        // builtin command shape the deployed gated launch uses.
        let mut claude = request(Some("claude"), Some("terminal"));
        claude.roe_profile = Some("gated".into());
        let plan = provider_plan(&claude, &[], "/bin/sh", None).unwrap();
        assert!(plan.launch.contains("builtin command claude"));
        assert!(plan.launch.contains("--permission-mode default"));
        assert!(plan.launch.contains("\"ask\""));
        assert!(plan.launch.contains("Bash"));
        assert!(!plan.launch.contains("dangerously"));
        // A Gated antigravity launch is chat-only, exactly as deployed.
        let mut agy = request(Some("antigravity"), Some("terminal"));
        agy.roe_profile = Some("gated".into());
        assert!(provider_plan(&agy, &[], "/bin/sh", None).is_err());
        let mut agy_chat = request(Some("antigravity"), Some("chat"));
        agy_chat.roe_profile = Some("gated".into());
        assert!(provider_plan(&agy_chat, &[], "/bin/sh", None).is_ok());
        // Gated opencode and terminal launches are refused.
        let mut opencode = request(Some("opencode"), Some("terminal"));
        opencode.roe_profile = Some("gated".into());
        assert!(provider_plan(&opencode, &[], "/bin/sh", None).is_err());
    }

    #[test]
    fn a_custom_command_forces_terminal_transport_and_refuses_a_chat_request() {
        // The deployed rule: a custom command or an existing background agent
        // always runs in the terminal, and an explicit chat request for one of
        // those is refused with the deployed message.
        let mut custom = request(Some("claude"), Some("chat"));
        custom.command = Some("claude3".into());
        let error = provider_plan(&custom, &[], "/bin/sh", None).unwrap_err();
        assert_eq!(
            error,
            "This launch requires terminal mode because it uses a custom command or an existing background agent"
        );
        custom.transport = None;
        let plan = provider_plan(&custom, &[], "/bin/sh", None).unwrap();
        assert_eq!(plan.window, "terminal");
        assert!(plan.launch.contains("claude3"));
        // An existing agent keeps its original mode: no new permission flag
        // and unknown ROE metadata, as deployed.
        let mut attach = request(Some("claude"), Some("terminal"));
        attach.agent_id = Some("agent-1".into());
        let plan = provider_plan(&attach, &[], "/bin/sh", None).unwrap();
        assert_eq!(plan.roe_profile, "unknown");
        assert!(plan.launch.contains("attach agent-1"));
        assert!(!plan.launch.contains("dangerously"));
        // Terminal refuses agent launch options, as deployed.
        let mut terminal = request(None, None);
        terminal.instructions = Some("do the thing".into());
        assert_eq!(
            provider_plan(&terminal, &[], "/bin/sh", None).unwrap_err(),
            "Terminal sessions do not accept agent launch options"
        );
        // Invalid resume and attach identifiers are refused before any host
        // contact.
        let mut bad = request(Some("codex"), Some("terminal"));
        bad.conversation_id = Some("not an id; rm -rf".into());
        assert_eq!(
            provider_plan(&bad, &[], "/bin/sh", None).unwrap_err(),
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
        let plan = provider_plan(&launch, std::slice::from_ref(&preset), "/bin/sh", None).unwrap();
        assert_eq!(plan.preset_id, "codex-full");
        assert!(plan.launch.contains("codex"));
        // A preset of another provider is unavailable, as deployed.
        launch.provider = Some("claude".into());
        assert_eq!(
            provider_plan(&launch, &[preset], "/bin/sh", None).unwrap_err(),
            "Launch preset is unavailable"
        );
    }

    #[test]
    fn preset_defaults_and_host_roe_default_apply() {
        // The deployed dialog seeds cwd and instructions from the selected
        // preset, and the saved host ROE default outranks a legacy Full
        // preset: a configured Gated host must not launch with Full.
        let preset = agentc2_core::launch::Preset {
            id: "gated-codex".into(),
            provider: "codex".into(),
            command: "codex".into(),
            cwd: "/work/preset".into(),
            instructions: "preset instructions".into(),
            full_permissions: true,
            ..agentc2_core::launch::Preset::default()
        };
        let mut launch = request(Some("codex"), Some("terminal"));
        launch.preset_id = Some("gated-codex".into());
        launch.cwd = String::new();
        let plan = provider_plan(
            &launch,
            std::slice::from_ref(&preset),
            "/bin/sh",
            Some("gated"),
        )
        .unwrap();
        assert_eq!(plan.cwd, "/work/preset");
        assert_eq!(plan.instructions, "preset instructions");
        assert_eq!(plan.roe_profile, "gated");
        // An explicit request value still wins over the preset default, and
        // a one-launch override outranks everything.
        let mut explicit = request(Some("codex"), Some("terminal"));
        explicit.preset_id = Some("gated-codex".into());
        explicit.cwd = "/work/explicit".to_owned();
        explicit.instructions = Some("explicit instructions".into());
        let plan = provider_plan(&explicit, &[preset], "/bin/sh", Some("gated")).unwrap();
        assert_eq!(plan.cwd, "/work/explicit");
        assert_eq!(plan.instructions, "explicit instructions");
        assert_eq!(plan.roe_profile, "gated");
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
    fn local_stop_cleanup_removes_only_the_private_hook_directory() {
        let home = tempfile::tempdir().unwrap();
        let name = "hq-012345abcdef";
        let root = home.path().join(agentc2_core::hook_events::HOOK_ROOT);
        let directory = root.join(name);
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(directory.join("hook.py"), "private").unwrap();
        std::fs::write(directory.join("events.jsonl"), "private").unwrap();
        let sibling = root.join("hq-ffffffffffff");
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("keep"), "sibling").unwrap();

        cleanup_local_hook(home.path(), name).unwrap();
        assert!(!directory.exists());
        assert!(sibling.join("keep").exists());
        cleanup_local_hook(home.path(), name).unwrap();

        #[cfg(unix)]
        {
            let outside = home.path().join("outside");
            std::fs::create_dir(&outside).unwrap();
            std::fs::write(outside.join("keep"), "outside").unwrap();
            std::os::unix::fs::symlink(&outside, &directory).unwrap();
            assert!(cleanup_local_hook(home.path(), name).is_err());
            assert!(outside.join("keep").exists());
            assert!(
                std::fs::symlink_metadata(&directory)
                    .unwrap()
                    .file_type()
                    .is_symlink()
            );
        }
    }

    #[test]
    fn titles_follow_the_deployed_validation() {
        // The deployed rule: 1–100 characters, no control characters, trimmed.
        assert_eq!(validate_title("  My title  ").unwrap(), "My title");
        assert!(validate_title("").is_err());
        assert!(validate_title("   ").is_err());
        assert!(validate_title("bad\u{7}title").is_err());
        assert_eq!(validate_title(&"x".repeat(100)).unwrap().len(), 100);
        assert!(validate_title(&"x".repeat(101)).is_err());
    }

    #[test]
    fn generated_names_are_unique_and_the_shape_the_inventory_accepts() {
        let names: std::collections::HashSet<String> = (0..64)
            .map(|_| agentc2_core::launch::new_session_name().unwrap())
            .collect();
        assert_eq!(names.len(), 64, "names must not repeat");
        for name in &names {
            assert!(is_managed(name), "{name}");
        }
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
    }
}

#[cfg(all(test, target_os = "linux"))]
pub(super) mod tmux_env {
    use std::sync::{Mutex, MutexGuard, OnceLock};

    /// `TMUX_TMPDIR` is process-wide, so tests that set it take this lock.
    pub(crate) fn lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|error| error.into_inner())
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
            worktree: None,
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let created = runtime.block_on(create_provider(
            agentc2_core::terminal::Route::Local,
            scratch.path(),
            name,
            &plan,
            || Ok(()),
        ));
        // A create that failed must say so; the host reads below only make
        // sense once the session actually exists.
        if let Err(error) = &created {
            panic!("the create failed: {error}");
        }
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

    /// The retry reconciliation distinguishes a confirmed absence from an
    /// unknown state, and reads a live session by its exact name.
    #[test]
    fn presence_distinguishes_absence_from_a_live_session() {
        let scratch = tempfile::tempdir().unwrap();
        let _serial = super::tmux_env::lock();
        let previous = std::env::var_os("TMUX_TMPDIR");
        unsafe { std::env::set_var("TMUX_TMPDIR", scratch.path()) };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        // A clean host with no tmux server reads as confirmed absence.
        let absence = runtime.block_on(agentc2_core::terminal::session_presence(
            agentc2_core::terminal::Route::Local,
            scratch.path(),
            "hq-aaaaaaaaaaaa",
        ));
        assert!(absence.unwrap().is_none(), "a clean host reads as absence");
        assert!(
            !runtime
                .block_on(agentc2_core::terminal::session_exists(
                    agentc2_core::terminal::Route::Local,
                    scratch.path(),
                    "hq-aaaaaaaaaaaa",
                ))
                .unwrap()
        );
        let name = "hq-aaaaaaaaaaaa";
        std::process::Command::new("tmux")
            .args(["new-session", "-d", "-s", name, "sleep", "300"])
            .env_remove("TMUX")
            .output()
            .unwrap();
        let presence = runtime.block_on(agentc2_core::terminal::session_presence(
            agentc2_core::terminal::Route::Local,
            scratch.path(),
            name,
        ));
        let id = presence
            .unwrap()
            .expect("the live session reads as present");
        assert!(id.starts_with('$'), "tmux ids carry their $ prefix: {id}");
        assert!(
            runtime
                .block_on(agentc2_core::terminal::session_exists(
                    agentc2_core::terminal::Route::Local,
                    scratch.path(),
                    name,
                ))
                .unwrap()
        );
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
    }

    /// A session that already carries the ownership marker is reused as-is:
    /// the retry never kills or recreates it, so two callers that both
    /// reconcile the same operation can never destroy the winner's session.
    #[test]
    fn a_marked_session_is_reused_not_killed() {
        let scratch = tempfile::tempdir().unwrap();
        let _serial = super::tmux_env::lock();
        let previous = std::env::var_os("TMUX_TMPDIR");
        unsafe { std::env::set_var("TMUX_TMPDIR", scratch.path()) };
        let name = "hq-bbbbbbbbbbbb";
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
        tmux(&[
            "new-session",
            "-d",
            "-s",
            name,
            "-n",
            "terminal",
            "sleep",
            "300",
        ]);
        for (option, value) in [
            ("@hq_provider", "codex"),
            ("@hq_preset_id", "codex-full"),
            ("@hq_cwd", "/tmp"),
            ("@hq_roe", "full"),
        ] {
            assert!(tmux(&["set-option", "-t", name, option, value]).0);
        }
        let (_, before) = tmux(&["display-message", "-p", "-t", name, "#{pane_id}"]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let plan = ProviderLaunch {
            provider: "codex",
            cwd: "/tmp",
            title: "retry",
            window: "terminal",
            launch: "bash -lic 'exit 7'",
            roe_profile: "full",
            preset_id: "codex-full",
            worktree: None,
        };
        let result = runtime.block_on(create_provider(
            agentc2_core::terminal::Route::Local,
            scratch.path(),
            name,
            &plan,
            || Ok(()),
        ));
        assert!(
            result.is_ok(),
            "the marked session must reconcile: {result:?}"
        );
        let (ok, after) = tmux(&["display-message", "-p", "-t", name, "#{pane_id}"]);
        assert!(
            ok && after == before,
            "the reused session keeps its pane: {before} -> {after}"
        );
        let _ = tmux(&["kill-session", "-t", name]);
        unsafe {
            match previous {
                Some(value) => std::env::set_var("TMUX_TMPDIR", value),
                None => std::env::remove_var("TMUX_TMPDIR"),
            }
        }
    }

    /// A name collision with an unmanaged session cannot authorize removal.
    #[test]
    fn a_markerless_session_keeps_its_pane() {
        let scratch = tempfile::tempdir().unwrap();
        let _serial = super::tmux_env::lock();
        let previous = std::env::var_os("TMUX_TMPDIR");
        unsafe { std::env::set_var("TMUX_TMPDIR", scratch.path()) };
        let name = "hq-cccccccccccc";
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
        tmux(&["new-session", "-d", "-s", name, "sleep", "300"]);
        let (_, before) = tmux(&["display-message", "-p", "-t", name, "#{pane_id}"]);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let plan = ProviderLaunch {
            provider: "codex",
            cwd: "/tmp",
            title: "retry",
            window: "terminal",
            launch: "bash -lic 'exit 7'",
            roe_profile: "full",
            preset_id: "codex-full",
            worktree: None,
        };
        let result = runtime.block_on(create_provider(
            agentc2_core::terminal::Route::Local,
            scratch.path(),
            name,
            &plan,
            || Ok(()),
        ));
        assert!(result.unwrap_err().contains("different session"));
        let (_, after) = tmux(&["display-message", "-p", "-t", name, "#{pane_id}"]);
        assert_eq!(after, before);
        let _ = tmux(&["kill-session", "-t", name]);
        unsafe {
            match previous {
                Some(value) => std::env::set_var("TMUX_TMPDIR", value),
                None => std::env::remove_var("TMUX_TMPDIR"),
            }
        }
    }
}
