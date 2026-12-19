use std::{
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::{
    attention_log::parse_time_ms,
    companion_gateway::ConfiguredRoute,
    hook_events::{HookEvent, decode_events, read_events},
    terminal::{self, Route},
    workspace_store::WorkspaceStore,
};
use serde_json::{Value, json};

pub fn hook_path(home: &std::path::Path, name: &str) -> std::path::PathBuf {
    home.join(crate::hook_events::HOOK_ROOT)
        .join(name)
        .join("hook.py")
}

pub fn install_hook(home: &std::path::Path, name: &str) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        use std::{
            fs,
            io::Write,
            os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        };
        let unsafe_path =
            || std::io::Error::other("Claude attention hook path is unsafe or changed");
        if !crate::chat_protocol::prefixed_hex(name, "hq-", 12) {
            return Err(unsafe_path());
        }
        let root = home.join(crate::hook_events::HOOK_ROOT);
        let directory = root.join(name);
        for path in [home.join(".cache"), root, directory.clone()] {
            match fs::DirBuilder::new().mode(0o700).create(&path) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
            let meta = fs::symlink_metadata(&path)?;
            if !meta.is_dir() || (path == directory && meta.mode() & 0o077 != 0) {
                return Err(unsafe_path());
            }
        }
        let path = hook_path(home, name);
        let source = include_bytes!("../../../electron/session-hook.py");
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(mut file) => {
                file.write_all(source)?;
                file.sync_all()
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                let meta = fs::symlink_metadata(&path)?;
                if !meta.is_file()
                    || meta.len() != source.len() as u64
                    || meta.mode() & 0o077 != 0
                    || fs::read(path)? != source
                {
                    return Err(unsafe_path());
                }
                Ok(())
            }
            Err(error) => Err(error),
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (home, name);
        Err(std::io::Error::other(
            "Claude attention hook installation requires a local Linux host",
        ))
    }
}

fn clear_streak(state: &mut Value) {
    state["signature"] = json!("");
    state["failurePane"] = Value::Null;
    state["failureProcess"] = Value::Null;
    state["count"] = json!(0);
    state["firstAt"] = json!(0);
}

fn recover_attempt(state: &mut Value) {
    if matches!(
        state["fault"]["status"].as_str(),
        Some("pending" | "attempted")
    ) {
        state["fault"]["status"] = json!("unknown");
        state["fault"]["result"] = json!(
            "An earlier interrupt has no recorded result; inspect the terminal. No action was resent."
        );
    }
}

fn signature(value: &str) -> bool {
    if let Some(category) = value.strip_prefix("api:") {
        !category.is_empty()
            && category.len() <= 40
            && category
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b == b'_')
    } else {
        value.len() == 32
            && value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

fn observe(state: &mut Value, events: &[HookEvent], head: Option<&str>, policy: &Value, now: i64) {
    // An unreadable owned worktree is not stationary evidence.
    if head.is_none() && state["headCommit"].is_string() {
        return;
    }
    let cursor = state["cursor"].as_str().filter(|value| !value.is_empty());
    let previous = cursor.and_then(|id| events.iter().position(|event| event.id == id));
    let changed = head
        .zip(state["headCommit"].as_str())
        .is_some_and(|(head, old)| head != old);
    if changed || (cursor.is_some() && previous.is_none()) {
        clear_streak(state);
        if let Some(last) = events.last() {
            state["cursor"] = json!(last.id);
        }
        state["headCommit"] = json!(head);
        return;
    }
    state["headCommit"] = json!(head);
    let threshold = policy["threshold"].as_u64().unwrap_or(4).clamp(2, 20);
    let minutes = policy["windowMinutes"].as_i64().unwrap_or(10).clamp(1, 120);
    let window = minutes * 60_000;
    let cooldown = policy["cooldownMinutes"]
        .as_i64()
        .unwrap_or(15)
        .clamp(1, 1440)
        * 60_000;
    for event in &events[previous.map_or(0, |idx| idx + 1)..] {
        if event.source.as_deref() != Some("claude")
            || event.id.starts_with("api:")
            || !signature(&event.id)
            || state["cursor"].as_str() == Some(&event.id)
        {
            continue;
        }
        let Some(at) = parse_time_ms(&event.at).filter(|at| *at <= now + 60_000) else {
            continue;
        };
        let failure = event
            .failure_signature
            .as_deref()
            .filter(|value| signature(value));
        match (event.kind.as_str(), failure) {
            ("tool_failed" | "failed", Some(signature)) if at >= now - window => {
                let first = state["firstAt"].as_i64().unwrap_or_default();
                let same = state["signature"].as_str() == Some(signature)
                    && state["failurePane"].as_str() == event.pane.as_deref()
                    && state["failureProcess"].as_str() == event.pane_process.as_deref()
                    && at >= first
                    && at - first <= window;
                let count = if same {
                    state["count"].as_u64().unwrap_or_default().min(128) + 1
                } else {
                    1
                };
                state["count"] = json!(count);
                state["signature"] = json!(signature);
                state["failurePane"] = json!(event.pane);
                state["failureProcess"] = json!(event.pane_process);
                state["firstAt"] = json!(if same { first } else { at });
                if state["fault"].is_null()
                    && count >= threshold
                    && at.saturating_sub(state["lastFaultAt"].as_i64().unwrap_or_default())
                        >= cooldown
                {
                    state["lastFaultAt"] = json!(at);
                    let label: String = event
                        .failure_label
                        .as_deref()
                        .unwrap_or("Repeated confirmed failure")
                        .chars()
                        .take(100)
                        .collect();
                    state["fault"] = json!({"id":event.id,"at":event.at,"count":count,"label":label,"status":"review","detail":format!("{count} consecutive matching provider failures in {minutes} minutes"),"autoInterrupt":policy["autoInterrupt"] == true});
                }
            }
            ("working" | "completed" | "tool_ok" | "input" | "tool_failed" | "failed", _) => {
                clear_streak(state)
            }
            _ if at < now - window => clear_streak(state),
            _ => {}
        }
        state["cursor"] = json!(event.id);
    }
}

#[derive(PartialEq, Eq)]
struct InterruptTarget {
    generation: String,
    pane: String,
    process: String,
    started: i64,
}

impl InterruptTarget {
    fn matches_fault(&self, fault: &Value) -> bool {
        fault["generation"] == self.generation
            && fault["pane"] == self.pane
            && fault["paneProcess"] == self.process
    }

    fn matches_event(&self, event: &HookEvent) -> bool {
        event.pane.as_deref() == Some(&self.pane)
            && event.pane_process.as_deref() == Some(&self.process)
            && parse_time_ms(&event.at).is_some_and(|at| at >= self.started)
    }
}

fn pane_process(pid: &str) -> Option<String> {
    if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    process_generation(pid, &stat)
}

fn process_generation(pid: &str, stat: &str) -> Option<String> {
    if stat.split_once(' ')?.0 != pid {
        return None;
    }
    let (_, fields) = stat.rsplit_once(')')?;
    let start = fields.split_ascii_whitespace().nth(19)?;
    start.parse::<u64>().ok()?;
    Some(format!("{pid}/{start}"))
}

async fn loop_events(route: Route<'_>, home: &Path, name: &str) -> Result<Vec<HookEvent>, String> {
    if matches!(route, Route::Local) {
        return Ok(read_events(home, name));
    }
    const READ_LOG: &str = r#"
import json, os, stat, sys
from pathlib import Path
root = Path.home()
directories = [root / '.cache', root / '.cache' / 'agent-hq']
directories.append(directories[-1] / sys.argv[1])
try:
    for path in directories:
        info = path.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid():
            raise ValueError('Invalid Claude hook directory')
    path = directories[-1] / 'events.jsonl'
    with os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), 'rb') as log:
        info = os.fstat(log.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid():
            raise ValueError('Invalid Claude hook log')
        data = log.read(256 * 1024 + 1)
    if len(data) > 256 * 1024:
        raise ValueError('Claude hook log exceeds its expected size')
except FileNotFoundError:
    sys.exit(0)
keys = ('id', 'kind', 'at', 'source', 'pane', 'paneProcess', 'failureSignature', 'failureLabel')
for line in data.splitlines()[-128:]:
    try:
        event = json.loads(line)
    except (UnicodeError, ValueError):
        continue
    if isinstance(event, dict):
        print(json.dumps({key: event[key][:100] for key in keys if isinstance(event.get(key), str)}, ensure_ascii=False))
"#;
    let output = terminal::run_host_command(route, home, &["python3", "-Es", "-c", READ_LOG, name])
        .await
        .map_err(|_| "Could not read the Claude hook log from the selected host")?;
    Ok(decode_events(&output))
}

async fn interrupt_target(
    route: Route<'_>,
    home: &Path,
    session_id: &str,
    name: &str,
) -> Result<InterruptTarget, String> {
    let output = terminal::run_tmux_output(
        route,
        home,
        &[
            "display-message",
            "-p",
            "-t",
            session_id,
            "#{session_name} #{session_created} #{pid} #{pane_id} #{pane_pid} #{pane_dead} #{q:@hq_provider}",
        ],
    )
    .await
    .map_err(|error| error.to_string())?;
    let output = std::str::from_utf8(&output).map_err(|error| error.to_string())?;
    let parts: Vec<_> = output.split_ascii_whitespace().collect();
    let [current, created, server, pane, pane_pid, "0", "claude"] = parts.as_slice() else {
        return Err("No verified live Claude pane".into());
    };
    if *current != name
        || pane_pid.parse::<u32>().is_err()
        || !pane_pid.bytes().all(|byte| byte.is_ascii_digit())
        || !pane
            .strip_prefix('%')
            .is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return Err("Claude terminal target changed".into());
    }
    let started = created
        .parse::<i64>()
        .ok()
        .and_then(|time| time.checked_mul(1000))
        .ok_or("Invalid session start")?;
    let process = match route {
        Route::Local => pane_process(pane_pid),
        Route::Ssh { .. } => {
            let path = format!("/proc/{pane_pid}/stat");
            terminal::run_host_command(route, home, &["cat", "--", &path])
                .await
                .ok()
                .and_then(|stat| process_generation(pane_pid, &stat))
        }
    };
    Ok(InterruptTarget {
        generation: format!("{server}/{session_id}/{created}"),
        pane: (*pane).to_owned(),
        process: process.ok_or("Claude pane process generation cannot be verified")?,
        started,
    })
}

// A persisted attempted/unknown result never authorizes a resend. The explicit
// interrupt action must first revalidate the fault and exact pane.
fn check_action(action: &str) -> Result<(), String> {
    match action {
        "review" | "poll" | "reset" | "interrupt" => Ok(()),
        _ => Err("Unknown Loop Breaker action".into()),
    }
}

fn record_interrupt(state: &mut Value, status: &str, result: String) {
    state["fault"]["status"] = json!(status);
    state["fault"]["result"] = json!(result.chars().take(300).collect::<String>());
}

fn prepare_interrupt(
    state: &mut Value,
    id: Option<&str>,
    target: &InterruptTarget,
) -> Result<(), String> {
    if id.is_none() || state["fault"]["id"].as_str() != id {
        return Err("Fault changed; refresh before acting".into());
    }
    if !matches!(state["fault"]["status"].as_str(), Some("review" | "failed")) {
        return Err("Inspect the terminal; an uncertain interrupt cannot be rearmed".into());
    }
    if !target.matches_fault(&state["fault"]) {
        return Err("Claude terminal changed; refresh before interrupting".into());
    }
    record_interrupt(
        state,
        "attempted",
        "A scoped interrupt was requested; awaiting remote acceptance".into(),
    );
    Ok(())
}

fn prepare_auto_interrupt(
    state: &mut Value,
    new_fault: bool,
    policy: &Value,
    target: &InterruptTarget,
) -> Result<bool, String> {
    if !new_fault || policy["autoInterrupt"] != true {
        return Ok(false);
    }
    let id = state["fault"]["id"].as_str().map(str::to_owned);
    prepare_interrupt(state, id.as_deref(), target)?;
    Ok(true)
}

fn reset_fault(
    state: &mut Value,
    id: Option<&str>,
    target: &InterruptTarget,
) -> Result<(), String> {
    if id.is_none() || state["fault"]["id"].as_str() != id {
        return Err("Fault changed; refresh before acting".into());
    }
    if matches!(
        state["fault"]["status"].as_str(),
        Some("pending" | "attempted" | "unknown")
    ) {
        return Err("Inspect the terminal; an uncertain interrupt cannot be rearmed".into());
    }
    if !target.matches_fault(&state["fault"]) {
        return Err("Claude terminal changed; refresh before resetting".into());
    }
    state["fault"] = Value::Null;
    clear_streak(state);
    Ok(())
}

/// A caller may bind a review to the configured host and the original live
/// generation. The desktop uses its attachment guard to bind its selection.
pub struct Scope<'a> {
    pub home: &'a Path,
    pub name: &'a str,
    pub route: Route<'a>,
    pub host_id: Option<&'a str>,
    pub generation: Option<&'a str>,
}

pub(crate) fn configured_policy<'a>(
    settings: &'a Value,
    preset: &str,
    host: &str,
) -> Option<&'a Value> {
    settings["presets"]
        .as_array()?
        .iter()
        .find(|item| {
            !preset.is_empty()
                && item["id"] == preset
                && item["provider"] == "claude"
                && item["attentionHooks"] == true
                && item["loopBreaker"]["enabled"] == true
                && (item["hostId"].as_str().unwrap_or_default().is_empty()
                    || item["hostId"] == host)
        })
        .map(|item| &item["loopBreaker"])
}

pub async fn act(
    store: &WorkspaceStore,
    scope: Scope<'_>,
    action: &str,
    fault_id: Option<&str>,
    authorize: impl Fn() -> Result<(), String> + Send + Sync,
) -> Result<Value, String> {
    check_action(action)?;
    if matches!(scope.route, Route::Local) && !cfg!(target_os = "linux") {
        return Err("Loop Breaker requires a Linux session host".into());
    }
    let _flight = store.loop_action_lock.lock().await;
    authorize()?;
    let Scope {
        home,
        name,
        route,
        host_id,
        generation,
    } = scope;
    if !crate::chat_protocol::prefixed_hex(name, "hq-", 12) {
        return Err("Loop Breaker requires a managed Claude session".into());
    }
    let document = store
        .current_document()
        .map_err(|error| error.to_string())?;
    let host = ConfiguredRoute::enabled(
        document["settings"]["hosts"]
            .as_array()
            .map_or(&[], Vec::as_slice),
    )
    .into_iter()
    .find(|configured| {
        host_id.is_none_or(|expected| configured.id == expected)
            && match (route, configured.route()) {
                (Route::Local, Route::Local) => true,
                (
                    Route::Ssh { target, port },
                    Route::Ssh {
                        target: actual,
                        port: actual_port,
                    },
                ) => target == actual && port == actual_port,
                _ => false,
            }
    })
    .ok_or("The selected Claude session host is no longer configured")?
    .id;
    let inventory = terminal::list_live_terminals(route, home)
        .await
        .map_err(|error| error.to_string())?;
    let session = inventory
        .into_iter()
        .find(|session| {
            session.row.id == name
                && session.row.kind == "managed"
                && session.row.provider == "claude"
                && session.row.state == "live"
                && session.chat_session_id.is_none()
                && generation.is_none_or(|expected| session.identity.generation() == expected)
        })
        .ok_or("Loop Breaker is available for verified live Claude terminals only")?;
    let session_id = session.identity.target();
    let unit = session.row;
    let option = |key| terminal::session_option_checked(route, home, session_id, key);
    if option("@hq_preset_id")
        .await
        .map_err(|error| error.to_string())?
        .as_deref()
        != Some(&unit.preset_id)
    {
        return Err("Loop Breaker target or provider changed".into());
    }
    let target = interrupt_target(route, home, session_id, name).await?;
    if target.generation != session.identity.generation() {
        return Err("Claude terminal changed; refresh before acting".into());
    }
    let policy = configured_policy(&document["settings"], &unit.preset_id, &host)
        .ok_or("Enable Loop Breaker and attention hooks on this Claude preset")?;
    let key = format!("{host}/tmux:{name}");
    let previous = document["loopState"][&key].clone();
    let mut state = if previous.is_object() {
        previous.clone()
    } else {
        json!({ "fault":null })
    };
    let mut saved = previous.clone();
    let save = |old: &Value, state: &Value| {
        store
            .save_loop_unit(&key, old, state.clone(), Some(&document["settings"]))
            .map_err(|error| error.to_string())
    };
    let mut dispatch = false;
    match action {
        "review" | "poll" => {
            recover_attempt(&mut state);
            if !state["fault"].is_null()
                && state["fault"]["status"] == "review"
                && (state["fault"]["generation"] != target.generation
                    || !state["fault"]["paneProcess"].is_string())
            {
                state["fault"]["status"] = json!("unknown");
                state["fault"]["result"] = json!(
                    "The original Claude terminal could not be verified, so whether an interrupt was sent cannot be determined. Inspect the terminal manually."
                );
            }
            let mut head = None;
            if !unit.worktree_operation.is_empty() {
                head = terminal::run_host_command(
                    route,
                    home,
                    &["git", "-C", &unit.cwd, "rev-parse", "HEAD"],
                )
                .await
                .ok()
                .map(|head| head.trim().to_owned());
            }
            if unit.worktree_operation.is_empty() || head.is_some() {
                let events: Vec<_> = loop_events(route, home, name)
                    .await?
                    .into_iter()
                    .filter(|event| target.matches_event(event))
                    .collect();
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_millis() as i64;
                let new_fault = state["fault"].is_null();
                observe(&mut state, &events, head.as_deref(), policy, now);
                if new_fault && !state["fault"].is_null() {
                    state["fault"]["generation"] = json!(target.generation);
                    state["fault"]["pane"] = json!(target.pane);
                    state["fault"]["paneProcess"] = json!(target.process);
                    dispatch = prepare_auto_interrupt(&mut state, new_fault, policy, &target)?;
                }
            }
        }
        "reset" => reset_fault(&mut state, fault_id, &target)?,
        "interrupt" => {
            prepare_interrupt(&mut state, fault_id, &target)?;
            dispatch = true;
        }
        _ => unreachable!("action validated before reading the terminal"),
    }
    if dispatch {
        let still_current = interrupt_target(route, home, session_id, name).await?;
        if still_current != target {
            return Err("Claude terminal changed; refresh before interrupting".into());
        }
        authorize()?;
        // The original fault and settings are checked under the store lock.
        // Once intent is recorded, even a lost outcome cannot rearm it.
        save(&saved, &state)?;
        saved = state.clone();
        let mut guarded = session.identity.guard_managed(
            name,
            "claude",
            &["send-keys", "-t", &target.pane, "C-c"],
        );
        let process_id = target.process.split_once('/').map_or("", |(id, _)| id);
        guarded[4] = format!(
            "#{{&&:{},#{{&&:#{{==:#{{pane_id}},{}}},#{{==:#{{pane_pid}},{process_id}}}}}}}",
            guarded[4], target.pane,
        );
        if let Err(error) = authorize() {
            record_interrupt(&mut state, "failed", error);
        } else {
            match terminal::run_tmux_output(route, home, &guarded.each_ref().map(String::as_str))
                .await
            {
                Ok(output) if output.is_empty() => record_interrupt(
                    &mut state,
                    "interrupted",
                    "Tmux accepted one scoped Ctrl+C".into(),
                ),
                Ok(_) => record_interrupt(
                    &mut state,
                    "unknown",
                    "The original Claude pane changed. Inspect the terminal.".into(),
                ),
                Err(error) => record_interrupt(
                    &mut state,
                    "unknown",
                    format!(
                        "Interrupt acknowledgement could not be read: {error}. Inspect the terminal."
                    ),
                ),
            }
        }
        save(&saved, &state)?;
        saved = state.clone();
    }
    if state != saved {
        authorize()?;
        save(&saved, &state)?;
    }
    let mut fault = state["fault"].clone();
    if !fault.is_null() {
        fault["targetVerified"] = json!(target.matches_fault(&fault));
    }
    Ok(fault)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn deployed_hook_records_confirmed_failures_without_the_command() {
        use std::{
            io::Write,
            process::{Command, Stdio},
        };
        let home = tempfile::tempdir().unwrap();
        let name = "hq-012345abcdef";
        install_hook(home.path(), name).unwrap();
        install_hook(home.path(), name).unwrap();
        for _ in 0..2 {
            let mut child = Command::new("python3")
                .arg(hook_path(home.path(), name))
                .args(["claude", "hook"])
                .env("HOME", home.path())
                .env("TMUX_PANE", "%17")
                .stdin(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(br#"{"hook_event_name":"PostToolUseFailure","tool_name":"Bash","tool_input":{"command":"printf private-input"},"error":"Exit code 1\nprivate-output"}"#).unwrap();
            assert!(child.wait().unwrap().success());
        }
        let mut state = json!({"fault":null});
        let events = read_events(home.path(), name);
        assert!(
            events
                .iter()
                .all(|event| event.pane.as_deref() == Some("%17"))
        );
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        observe(&mut state, &events, None, &json!({"threshold":2}), now);
        assert_eq!(state["fault"]["status"], "review");
        let log =
            std::fs::read_to_string(hook_path(home.path(), name).with_file_name("events.jsonl"))
                .unwrap();
        assert!(!log.contains("private-input") && !log.contains("private-output"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tmux_respawn_before_first_poll_drops_prior_hook_evidence() {
        use std::process::Command;
        struct Socket(std::path::PathBuf);
        impl Socket {
            fn tmux(&self, args: &[&str]) -> String {
                let out = Command::new("tmux")
                    .arg("-S")
                    .arg(&self.0)
                    .args(args)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                String::from_utf8(out.stdout).unwrap().trim().to_owned()
            }
        }
        impl Drop for Socket {
            fn drop(&mut self) {
                let _ = Command::new("tmux")
                    .arg("-S")
                    .arg(&self.0)
                    .arg("kill-server")
                    .output();
            }
        }
        let home = tempfile::tempdir().unwrap();
        let socket = Socket(home.path().join("socket"));
        let name = "hq-012345abcdef";
        install_hook(home.path(), name).unwrap();
        let script = home.path().join("emit.sh");
        std::fs::write(&script, format!(r#"for i in 1 2; do
python3 '{}' claude hook <<'JSON'
{{"hook_event_name":"PostToolUseFailure","tool_name":"Bash","tool_input":{{"command":"printf fixture"}},"error":"Exit code 1"}}
JSON
done
exec sleep 30
"#, hook_path(home.path(), name).display())).unwrap();
        let pane = socket.tmux(&[
            "-f",
            "/dev/null",
            "new-session",
            "-dP",
            "-F",
            "#{pane_id}",
            "-s",
            name,
            "/bin/sh",
            script.to_str().unwrap(),
        ]);
        let target = || {
            let pane_pid = socket.tmux(&["display-message", "-p", "-t", &pane, "#{pane_pid}"]);
            InterruptTarget {
                process: pane_process(&pane_pid).unwrap(),
                pane: pane.clone(),
                started: 0,
                generation: "fixture".into(),
            }
        };
        let original = target();
        let events = (0..100)
            .find_map(|_| {
                let events = read_events(home.path(), name);
                if events.len() == 2 {
                    return Some(events);
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
                None
            })
            .expect("hook should emit two failures from inside tmux");
        assert!(events.iter().all(|event| original.matches_event(event)));
        let mut legacy = events[0].clone();
        legacy.pane_process = None;
        assert!(
            !original.matches_event(&legacy),
            "legacy evidence is not interruptible"
        );
        socket.tmux(&["respawn-pane", "-k", "-t", &pane, "/bin/sleep", "30"]);
        let replacement = target();
        assert_ne!(replacement.process, original.process);
        let scoped: Vec<_> = events
            .into_iter()
            .filter(|event| replacement.matches_event(event))
            .collect();
        let mut state = json!({"fault":null});
        observe(
            &mut state,
            &scoped,
            None,
            &json!({"threshold":2,"autoInterrupt":true}),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64,
        );
        assert!(
            state["fault"].is_null(),
            "the old streak cannot create a review or auto-interrupt"
        );
    }

    #[test]
    fn split_pane_and_respawn_cannot_inherit_claude_approval() {
        let fault = json!({"generation":"100/$0/123", "pane":"%0", "paneProcess":"1000/12"});
        let mut target = InterruptTarget {
            generation: "100/$0/123".into(),
            pane: "%0".into(),
            process: "1000/12".into(),
            started: 123,
        };
        assert!(target.matches_fault(&fault));
        target.pane = "%1".into();
        assert!(
            !target.matches_fault(&fault),
            "same session, shell in another pane"
        );
        target.pane = "%0".into();
        target.process = "1000/13".into(); // Same PID can be recycled.
        assert!(!target.matches_fault(&fault), "same pane, new process");
        let mut reviewed = fault.clone();
        reviewed["id"] = json!("fault");
        reviewed["status"] = json!("review");
        let mut state = json!({"fault": reviewed});
        let before = state.clone();
        assert!(reset_fault(&mut state, Some("fault"), &target).is_err());
        assert_eq!(
            state, before,
            "a replacement pane cannot clear the old fault"
        );
        target.process = "1000/12".into();
        reset_fault(&mut state, Some("fault"), &target).unwrap();
        assert!(state["fault"].is_null());
    }

    #[test]
    fn interrupt_requires_a_reviewed_matching_pane_and_records_uncertainty() {
        let target = InterruptTarget {
            generation: "100/$0/123".into(),
            pane: "%0".into(),
            process: "1000/12".into(),
            started: 123,
        };
        let mut state = json!({"fault":{
            "id":"fault","status":"review","generation":target.generation.clone(),
            "pane":target.pane.clone(),"paneProcess":target.process.clone()
        }});
        let mut automatic = state.clone();
        assert!(
            !prepare_auto_interrupt(
                &mut automatic,
                false,
                &json!({"autoInterrupt":true}),
                &target
            )
            .unwrap()
        );
        assert!(
            !prepare_auto_interrupt(
                &mut automatic,
                true,
                &json!({"autoInterrupt":false}),
                &target
            )
            .unwrap()
        );
        assert_eq!(automatic["fault"]["status"], "review");
        assert!(
            prepare_auto_interrupt(
                &mut automatic,
                true,
                &json!({"autoInterrupt":true}),
                &target
            )
            .unwrap()
        );
        assert_eq!(automatic["fault"]["status"], "attempted");
        assert!(prepare_interrupt(&mut state, None, &target).is_err());
        prepare_interrupt(&mut state, Some("fault"), &target).unwrap();
        assert_eq!(state["fault"]["status"], "attempted");
        for status in ["pending", "attempted", "unknown"] {
            let mut uncertain = state.clone();
            uncertain["fault"]["status"] = json!(status);
            let before = uncertain.clone();
            assert!(prepare_interrupt(&mut uncertain, Some("fault"), &target).is_err());
            assert_eq!(uncertain, before);
        }
        let mut replaced = state.clone();
        replaced["fault"]["status"] = json!("review");
        replaced["fault"]["pane"] = json!("%1");
        assert!(prepare_interrupt(&mut replaced, Some("fault"), &target).is_err());
        record_interrupt(&mut state, "interrupted", "accepted".into());
        assert_eq!(state["fault"]["status"], "interrupted");
        record_interrupt(&mut state, "unknown", "x".repeat(400));
        assert_eq!(state["fault"]["status"], "unknown");
        assert_eq!(state["fault"]["result"].as_str().unwrap().len(), 300);
    }

    #[test]
    fn lost_interrupt_ack_and_backup_recovery_do_not_authorize_dispatch() {
        use crate::workspace_store::WorkspaceStore;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("workspace.json");
        let key = "local/tmux:plain-terminal";
        std::fs::write(
            &path,
            include_bytes!("../../../tests/fixtures/workspace-v1.json"),
        )
        .unwrap();
        let store = WorkspaceStore::open(&path).unwrap();
        let review = json!({"fault":{"id":"fixture", "status":"review"}});
        store
            .save_loop_unit(key, &Value::Null, review.clone(), None)
            .unwrap();
        // Model the previous build crashing after delivery and before its receipt write.
        let mut attempted = review.clone();
        attempted["fault"]["status"] = json!("attempted");
        store.save_loop_unit(key, &review, attempted, None).unwrap();
        drop(store);
        std::fs::write(&path, b"corrupt primary").unwrap();
        let recovered = WorkspaceStore::open(&path)
            .unwrap()
            .current_document()
            .unwrap();
        assert_eq!(recovered["loopState"][key], review);
        let mut restored = recovered["loopState"][key].clone();
        assert!(check_action("poll").is_ok());
        observe(
            &mut restored,
            &[],
            None,
            &json!({"autoInterrupt":true,"threshold":2}),
            0,
        );
        assert_eq!(restored["fault"]["status"], "review");
        assert_eq!(restored["fault"]["id"], "fixture");
        assert!(check_action("interrupt").is_ok());
    }

    #[test]
    fn confirmed_streak_trips_and_an_uncertain_attempt_is_not_rearmed() {
        let event = |id: u8, kind: &str| {
            serde_json::from_value::<HookEvent>(json!({"id":format!("{id:032x}"), "source":"claude","kind":kind,"at":"2026-09-01T12:00:00Z","failureSignature":"api:rate_limit"})).unwrap()
        };
        let now = parse_time_ms("2026-09-01T12:00:00Z").unwrap();
        let policy =
            json!({"threshold":2,"windowMinutes":10,"cooldownMinutes":15,"autoInterrupt":true});
        let mut state = json!({"fault":null});
        let events = [
            event(1, "failed"),
            event(2, "tool_ok"),
            event(3, "failed"),
            event(4, "failed"),
        ];
        observe(&mut state, &events[..3], Some("a"), &policy, now);
        assert!(state["fault"].is_null());
        observe(&mut state, &events, Some("a"), &policy, now);
        assert_eq!(state["fault"]["status"], "review");
        assert_eq!(state["fault"]["autoInterrupt"], true);
        state["fault"]["status"] = json!("attempted");
        recover_attempt(&mut state);
        observe(&mut state, &events, Some("b"), &policy, now);
        assert_eq!(state["fault"]["status"], "unknown");
        let before = state.clone();
        let id = before["fault"]["id"].as_str();
        let target = InterruptTarget {
            generation: String::new(),
            pane: String::new(),
            process: String::new(),
            started: 0,
        };
        assert!(
            reset_fault(&mut state, id, &target)
                .unwrap_err()
                .contains("cannot be rearmed")
        );
        assert_eq!(state, before);
        assert_eq!(state["count"], 0);
    }
}
