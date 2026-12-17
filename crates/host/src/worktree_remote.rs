//! One exchange with a manually installed, matching Linux worktree helper.
//! The caller supplies the explicit execution route, never a payload field.

use std::{sync::OnceLock, time::Duration};

use serde_json::{Value, json};

use crate::chat_remote::{Invocation, run_output, ssh_args};

pub const MODE: &str = "worktree-ssh";
const INPUT_LIMIT: usize = 16 * 1024;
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
    Artifact,
}

impl Action {
    fn wire(self) -> &'static str {
        match self {
            Self::List => "list",
            Self::Archive => "archive",
            Self::Files => "files",
            Self::Detail => "detail",
            Self::Hunk => "hunk",
            Self::Artifact => "artifact",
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
        binary: "ssh".to_owned(),
        args,
        stdin,
    })
}

/// One bounded exchange; no install, fallback, or automatic retry. Mutating
/// callers must present a freshly reviewed revision and refresh on failure.
pub fn request(target: &str, port: u16, action: Action, payload: &Value) -> Result<Value, String> {
    let invocation = invocation(target, port, action, payload)?;
    let unavailable = |detail: &str| {
        let advice = if action.mutates() {
            "; outcome is unconfirmed. Inspect host state before any further action."
        } else {
            ""
        };
        format!("{UNAVAILABLE}: {detail}{advice}")
    };
    let output = run_output(&invocation, Duration::from_secs(75), UNAVAILABLE, |_| {})
        .map_err(|error| unavailable(&error.to_string().chars().take(500).collect::<String>()))?;
    let response: Value =
        serde_json::from_slice(&output).map_err(|_| unavailable("invalid response"))?;
    if response["protocol"] != protocol() {
        return Err(unavailable("helper build or protocol mismatch"));
    }
    if let Some(error) = response["error"].as_str() {
        return Err(if action.mutates() {
            format!("{error}. Refresh worktree state before acting again.")
        } else {
            error.to_owned()
        });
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
        let root = crate::worktree::default_root().ok_or("Worktree storage is unavailable")?;
        let service = crate::worktree::Service::open(root);
        match action {
            "list" => Ok(Value::Array(service.list()?)),
            "files" => service.files(&payload),
            "detail" => service.detail(&payload),
            "artifact" => service.artifact_read(&payload),
            "archive" | "hunk" => {
                if action == "archive"
                    && !payload["expectedHeadCommit"]
                        .as_str()
                        .is_some_and(valid_commit)
                {
                    return Err(
                        "A reviewed worktree HEAD is required before SSH archive".to_owned()
                    );
                }
                let home = std::env::var_os("HOME").ok_or("Worktree storage is unavailable")?;
                let _lock = crate::history_lock::acquire_local(std::path::Path::new(&home))
                    .map_err(|error| error.to_string())?;
                if action == "archive" {
                    service.archive(&payload)
                } else {
                    service.hunk_action(&payload)
                }
            }
            _ => Err("Unsupported SSH worktree action".to_owned()),
        }
    };
    match run() {
        Ok(result) => json!({"protocol": protocol(), "result": result}),
        Err(error) => json!({"protocol": protocol(), "error": error}),
    }
}

#[cfg(target_os = "linux")]
fn valid_commit(commit: &str) -> bool {
    matches!(commit.len(), 40 | 64)
        && commit
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_has_one_strict_destination_and_payload_is_not_a_command() {
        let payload = json!({"hostId":"foreign", "path":"$(not a command)"});
        let invocation = invocation("fixture-ci", 2222, Action::Artifact, &payload).unwrap();
        assert!(
            invocation
                .args
                .iter()
                .any(|s| s == "StrictHostKeyChecking=yes")
        );
        assert!(invocation.args.iter().any(|s| s == "ControlPath=none"));
        assert_eq!(
            &invocation.args[invocation.args.len() - 6..],
            [
                "--",
                "fixture-ci",
                "agentc2-host",
                MODE,
                protocol(),
                "artifact"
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
