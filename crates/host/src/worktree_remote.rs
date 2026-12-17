//! One exchange with a manually installed, matching Linux worktree helper.
//! The caller supplies the explicit execution route, never a payload field.

use std::{sync::OnceLock, time::Duration};

use serde_json::Value;
#[cfg(any(target_os = "linux", test))]
use serde_json::json;

use crate::chat_remote::{Invocation, run_output, ssh_args};

pub const MODE: &str = "worktree-ssh";
const INPUT_LIMIT: usize = 16 * 1024;
#[cfg(target_os = "linux")]
const OUTPUT_LIMIT: usize = 8 * 1024 * 1024;
#[cfg(target_os = "linux")]
pub const HOST_DEADLINE: Duration = Duration::from_secs(45);
// ponytail: Git review is paused until an execution policy can prevent
// configured programs and supervise the entire subprocess scope.
const SSH_GIT_REVIEW_ENABLED: bool = false;
const GIT_REVIEW_DISABLED: &str =
    "SSH worktree review is disabled until Git subprocesses can be isolated";
const UNAVAILABLE: &str = "SSH worktree helper unavailable; install the matching agentc2-host on the configured host's PATH";

/// The private route protocol and the source fingerprint for its worktree implementation.
/// Pass this as part of the same invocation as the action, not a separate preflight.
pub fn protocol() -> &'static str {
    static PROTOCOL: OnceLock<String> = OnceLock::new();
    PROTOCOL.get_or_init(|| {
        let source = concat!(
            include_str!("worktree_remote.rs"),
            include_str!("worktree.rs"),
            include_str!("history_lock.rs"),
            include_str!("../../core/src/worktree.rs"),
            include_str!("../../../Cargo.lock"),
        );
        format!(
            "v1-{}",
            agentc2_core::worktree::sha256_hex(source.as_bytes())
        )
    })
}

#[derive(Clone, Copy, Debug)]
pub enum Action {
    List,
    Archive,
    Files,
    Detail,
    Hunk,
    Inspect,
}

impl Action {
    fn wire(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Archive => "archive",
            Self::Files => "files",
            Self::Detail => "detail",
            Self::Hunk => "hunk",
            Self::Inspect => "inspect",
        }
    }

    fn mutates(self) -> bool {
        matches!(self, Self::Archive | Self::Hunk)
    }
}

fn invocation(
    target: &str,
    port: u16,
    action: Action,
    payload: &Value,
) -> Result<Invocation, String> {
    if target.len() > 255
        || !target
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_')
        || !target
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.@:[]-".contains(&b))
    {
        return Err("Invalid SSH target or port".to_owned());
    }
    let mut args = ssh_args(target, port).map_err(|error| error.to_string())?;
    args.truncate(args.len() - 3); // Replace target and the Python helper command.
    args.extend(
        [
            "-T",
            "-a",
            "-x",
            "-o",
            "ControlPath=none",
            "-o",
            "ClearAllForwardings=yes",
            "--",
            target,
            "agentc2-host",
            MODE,
            protocol(),
            action.wire(),
        ]
        .map(str::to_owned),
    );
    let stdin = serde_json::to_vec(payload).map_err(|error| error.to_string())?;
    if stdin.len() > INPUT_LIMIT {
        return Err("SSH worktree request exceeds the size limit".to_owned());
    }
    Ok(Invocation {
        binary: agentc2_core::terminal::ssh_binary()
            .into_os_string()
            .into_string()
            .map_err(|_| "Invalid system SSH executable path".to_owned())?,
        args,
        stdin,
    })
}

/// One bounded exchange; no install, fallback, or automatic retry. Mutating
/// actions are refused before an SSH process starts.
pub fn request(target: &str, port: u16, action: Action, payload: &Value) -> Result<Value, String> {
    if action.mutates() {
        return Err("SSH worktree review is read-only".to_owned());
    }
    if !SSH_GIT_REVIEW_ENABLED {
        return Err(GIT_REVIEW_DISABLED.to_owned());
    }
    let invocation = invocation(target, port, action, payload)?;
    let unavailable = |detail: &str| format!("{UNAVAILABLE}: {detail}");
    let output = run_output(&invocation, Duration::from_secs(75), UNAVAILABLE, |_| {})
        .map_err(|error| unavailable(&error.to_string().chars().take(500).collect::<String>()))?;
    let response: Value =
        serde_json::from_slice(&output).map_err(|_| unavailable("invalid response"))?;
    if response["protocol"] != protocol() {
        return Err(unavailable("helper build or protocol mismatch"));
    }
    if let Some(error) = response["error"].as_str() {
        return Err(error.to_owned());
    }
    response
        .get("result")
        .cloned()
        .ok_or_else(|| unavailable("missing result"))
}

/// Linux host CLI entry: reject a mismatched build before opening the worktree
/// root, and accept only the bounded action set. Legacy CLI and records are unchanged.
#[cfg(target_os = "linux")]
pub fn serve(version: &str, action: &str, input: impl std::io::Read) -> Value {
    if version != protocol() {
        return json!({"protocol": protocol(), "error": UNAVAILABLE});
    }
    let run = || -> Result<Value, String> {
        use std::io::Read;
        let mut bytes = Vec::new();
        input
            .take(INPUT_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() > INPUT_LIMIT {
            return Err("SSH worktree request exceeds the size limit".to_owned());
        }
        let payload: Value =
            serde_json::from_slice(&bytes).map_err(|_| "Invalid worktree request".to_owned())?;
        match action {
            "archive" | "hunk" => return Err("SSH worktree review is read-only".to_owned()),
            "list" | "files" | "detail" | "inspect" if !SSH_GIT_REVIEW_ENABLED => {
                return Err(GIT_REVIEW_DISABLED.to_owned());
            }
            "list" | "files" | "detail" | "inspect" => {}
            _ => return Err("Unsupported SSH worktree action".to_owned()),
        }
        let root = crate::worktree::default_root().ok_or("Worktree storage is unavailable")?;
        let service = crate::worktree::Service::open(root);
        match action {
            "list" => Ok(Value::Array(service.list_bounded(OUTPUT_LIMIT / 2)?)),
            "files" => service.files(&payload),
            "detail" => service.detail(&payload),
            "inspect" => service.inspect(&payload),
            _ => Err("Unsupported SSH worktree action".to_owned()),
        }
    };
    match run() {
        Ok(result) => json!({"protocol": protocol(), "result": result}),
        Err(error) => json!({"protocol": protocol(), "error": error}),
    }
}

#[cfg(target_os = "linux")]
pub fn write_response(response: &Value, mut output: impl std::io::Write) -> std::io::Result<()> {
    let bytes = serde_json::to_vec(response)?;
    if bytes.len() > OUTPUT_LIMIT {
        return serde_json::to_writer(output, &json!({"protocol": protocol(), "error": "SSH worktree response exceeds the size limit"})).map_err(Into::into);
    }
    output.write_all(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn host_input_and_wire_response_have_independent_size_limits() {
        let oversized = vec![b' '; INPUT_LIMIT + 1];
        let result = serve(protocol(), "list", oversized.as_slice());
        assert_eq!(
            result["error"],
            "SSH worktree request exceeds the size limit"
        );

        let response = json!({"protocol": protocol(), "result": "x".repeat(OUTPUT_LIMIT)});
        let mut output = Vec::new();
        write_response(&response, &mut output).unwrap();
        let wire: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(
            wire["error"],
            "SSH worktree response exceeds the size limit"
        );
        assert!(!output.is_empty() && output.len() < 1024);
    }

    #[test]
    fn route_has_one_strict_destination_and_payload_is_not_a_command() {
        let payload = json!({"hostId":"foreign", "path":"$(not a command)"});
        let invocation = invocation("fixture-ci", 2222, Action::Inspect, &payload).unwrap();
        assert!(
            invocation
                .args
                .iter()
                .any(|s| s == "StrictHostKeyChecking=yes")
        );
        assert!(invocation.args.iter().any(|s| s == "ControlPath=none"));
        assert_eq!(
            std::path::Path::new(&invocation.binary),
            agentc2_core::terminal::ssh_binary()
        );
        assert_eq!(
            &invocation.args[invocation.args.len() - 6..],
            [
                "--",
                "fixture-ci",
                "agentc2-host",
                MODE,
                protocol(),
                "inspect"
            ]
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&invocation.stdin).unwrap(),
            payload
        );
        for (target, port) in [
            ("", 22),
            ("-oProxyCommand", 22),
            ("host with spaces", 22),
            ("fixture-ci", 0),
        ] {
            assert!(super::invocation(target, port, Action::Archive, &payload).is_err());
        }
    }
}
