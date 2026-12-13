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
    format!(
        "tmux set-window-option -t \"$TMUX_PANE\" remain-on-exit on; \
         tmux set-option -pu -t \"$TMUX_PANE\" @hq_process_exit; \
         if {inner}; then hq_exit=0; else hq_exit=$?; fi; \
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

#[cfg(test)]
mod tests {
    use super::*;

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
