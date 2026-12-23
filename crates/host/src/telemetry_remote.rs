//! Read-only Rust telemetry history over the configured SSH route.
//!
//! The remote side is the matching `agentc2-host` binary, not the legacy Python
//! inventory helper. Both sides validate the small request and response envelope.

use std::{io::Read, path::Path, time::Duration};

use serde_json::{Value, json};

use crate::chat_remote::{Invocation, run_output, ssh_args};

pub const MODE: &str = "telemetry-ssh";
pub const PROTOCOL: &str = "v1";

const INPUT_LIMIT: usize = 4 * 1024;
const UNAVAILABLE: &str = "SSH telemetry helper unavailable; install the matching agentc2-host on the configured host's PATH";
const LOCAL_UNAVAILABLE: &str = "Local telemetry helper unavailable; install the matching agentc2-host in the default WSL distribution";

fn invocation(target: &str, port: u16, payload: &Value) -> Result<Invocation, String> {
    if !agentc2_core::terminal::valid_ssh_target(target, port) {
        return Err("Invalid SSH target or port".to_owned());
    }
    let stdin = serde_json::to_vec(payload).map_err(|error| error.to_string())?;
    if stdin.len() > INPUT_LIMIT {
        return Err("SSH telemetry request exceeds the size limit".to_owned());
    }
    let mut args = ssh_args(target, port).map_err(|error| error.to_string())?;
    args.truncate(args.len() - 3); // Remove target and the Python helper command.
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
            PROTOCOL,
        ]
        .map(str::to_owned),
    );
    Ok(Invocation {
        binary: agentc2_core::terminal::ssh_binary()
            .into_os_string()
            .into_string()
            .map_err(|_| "Invalid system SSH executable path".to_owned())?,
        args,
        stdin,
    })
}

fn local_invocation(payload: &Value) -> Result<Invocation, String> {
    let stdin = serde_json::to_vec(payload).map_err(|error| error.to_string())?;
    if stdin.len() > INPUT_LIMIT {
        return Err("Local telemetry request exceeds the size limit".to_owned());
    }
    #[cfg(windows)]
    {
        let system = std::env::var_os("SystemRoot").unwrap_or_else(|| "C:\\Windows".into());
        Ok(Invocation {
            binary: std::path::Path::new(&system)
                .join("System32")
                .join("wsl.exe")
                .to_string_lossy()
                .into_owned(),
            args: ["--exec", "agentc2-host", MODE, PROTOCOL]
                .map(str::to_owned)
                .to_vec(),
            stdin,
        })
    }
    #[cfg(not(windows))]
    {
        Ok(Invocation {
            binary: "agentc2-host".to_owned(),
            args: [MODE, PROTOCOL].map(str::to_owned).to_vec(),
            stdin,
        })
    }
}

fn history_result_with_timeout(
    invocation: &Invocation,
    unavailable: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let output = run_output(invocation, timeout, unavailable, |_| {})
        .map_err(|error| format!("{unavailable}: {error}"))?;
    let response: Value =
        serde_json::from_slice(&output).map_err(|_| format!("{unavailable}: invalid response"))?;
    if response["protocol"] != PROTOCOL {
        return Err(format!("{unavailable}: helper build or protocol mismatch"));
    }
    if let Some(error) = response["error"].as_str() {
        return Err(error.to_owned());
    }
    response
        .get("result")
        .cloned()
        .ok_or_else(|| format!("{unavailable}: missing result"))
}

/// Fetch one provider's bounded usage history through the local host, using
/// WSL on Windows so Linux provider files are never read through a Windows path.
pub fn local_history(provider: &str, session_id: &str) -> Result<Value, String> {
    local_history_with_timeout(provider, session_id, Duration::from_secs(45))
}

pub fn local_history_with_timeout(
    provider: &str,
    session_id: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let payload = json!({"provider": provider, "sessionId": session_id});
    let invocation = local_invocation(&payload)?;
    history_result_with_timeout(&invocation, LOCAL_UNAVAILABLE, timeout)
}

/// Fetch a chat journal summary through the local host, reducing transcript
/// pages before they leave the execution host (or WSL).
pub fn local_chat_history(session_id: &str) -> Result<Value, String> {
    local_chat_history_with_timeout(session_id, Duration::from_secs(45))
}

pub fn local_chat_history_with_timeout(
    session_id: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let payload = json!({"chatSessionId": session_id});
    let invocation = local_invocation(&payload)?;
    history_result_with_timeout(&invocation, LOCAL_UNAVAILABLE, timeout)
}

/// Fetch a chat journal summary through a remote Rust host entrypoint. Full
/// worker pages stay on that host and never cross the SSH boundary.
pub fn chat_history(target: &str, port: u16, session_id: &str) -> Result<Value, String> {
    chat_history_with_timeout(target, port, session_id, Duration::from_secs(45))
}

pub fn chat_history_with_timeout(
    target: &str,
    port: u16,
    session_id: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let payload = json!({"chatSessionId": session_id});
    let invocation = invocation(target, port, &payload)?;
    history_result_with_timeout(&invocation, UNAVAILABLE, timeout)
}

/// Fetch one provider's bounded usage history from a remote Rust host entrypoint.
pub fn history(target: &str, port: u16, provider: &str, session_id: &str) -> Result<Value, String> {
    history_with_timeout(target, port, provider, session_id, Duration::from_secs(45))
}

pub fn history_with_timeout(
    target: &str,
    port: u16,
    provider: &str,
    session_id: &str,
    timeout: Duration,
) -> Result<Value, String> {
    let payload = json!({"provider": provider, "sessionId": session_id});
    let invocation = invocation(target, port, &payload)?;
    history_result_with_timeout(&invocation, UNAVAILABLE, timeout)
}

/// Linux host CLI entrypoint. The response contains metadata only; transcript
/// bodies and arbitrary provider fields never cross the SSH boundary.
pub fn serve(version: &str, input: impl Read, home: &Path) -> Value {
    let run = || -> Result<Value, String> {
        if version != PROTOCOL {
            return Err(UNAVAILABLE.to_owned());
        }
        let mut bytes = Vec::new();
        input
            .take(INPUT_LIMIT as u64 + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| error.to_string())?;
        if bytes.len() > INPUT_LIMIT {
            return Err("SSH telemetry request exceeds the size limit".to_owned());
        }
        let payload: Value =
            serde_json::from_slice(&bytes).map_err(|_| "Invalid telemetry request".to_owned())?;
        if payload.get("chatSessionId").is_some() {
            let session_id = payload
                .get("chatSessionId")
                .and_then(Value::as_str)
                .filter(|value| value.len() <= 200)
                .filter(|value| crate::chat_protocol::session_id(value))
                .ok_or("Invalid chat telemetry session ID")?;
            #[cfg(target_os = "linux")]
            {
                const FAILURE: &str = "Chat telemetry history unavailable";
                let root = home.join(".cache").join("agentc2").join("chat-v1");
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_io()
                    .enable_time()
                    .build()
                    .map_err(|_| FAILURE.to_owned())?;
                let first = runtime
                    .block_on(crate::worker::request(
                        &root,
                        crate::worker::Read::History {
                            session_id,
                            after: 0,
                            limit: 1,
                        },
                    ))
                    .map_err(|_| FAILURE.to_owned())?;
                return crate::telemetry::chat_usage_history(&first, |after, limit| {
                    runtime
                        .block_on(crate::worker::request(
                            &root,
                            crate::worker::Read::History {
                                session_id,
                                after,
                                limit,
                            },
                        ))
                        .map_err(|_| FAILURE.to_owned())
                });
            }
            #[cfg(not(target_os = "linux"))]
            return Err("Chat telemetry requires the Linux host helper".to_owned());
        }
        let provider = payload
            .get("provider")
            .and_then(Value::as_str)
            .filter(|value| value.len() <= 200)
            .ok_or("Invalid telemetry provider")?;
        let session_id = payload
            .get("sessionId")
            .and_then(Value::as_str)
            .filter(|value| value.len() <= 200)
            .ok_or("Invalid telemetry session ID")?;
        Ok(crate::telemetry::provider_telemetry(
            provider, session_id, home,
        ))
    };
    match run() {
        Ok(result) => json!({"protocol": PROTOCOL, "result": result}),
        Err(error) => json!({"protocol": PROTOCOL, "error": error}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_is_strict_and_payload_is_not_a_command() {
        let payload = json!({"provider":"codex", "sessionId":"fixture", "path":"$(not a command)"});
        let built = invocation("fixture-ci", 2222, &payload).unwrap();
        assert!(
            built
                .args
                .iter()
                .any(|arg| arg == "StrictHostKeyChecking=yes")
        );
        assert!(built.args.iter().any(|arg| arg == "ControlPath=none"));
        assert_eq!(
            &built.args[built.args.len() - 5..],
            ["--", "fixture-ci", "agentc2-host", MODE, PROTOCOL]
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&built.stdin).unwrap(),
            payload
        );
        assert!(invocation("-oProxyCommand", 22, &payload).is_err());
        assert!(invocation("fixture-ci", 0, &payload).is_err());
    }

    #[test]
    fn local_history_uses_the_platform_host_route() {
        let payload = json!({"provider":"codex", "sessionId":"fixture"});
        let built = local_invocation(&payload).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&built.stdin).unwrap(),
            payload
        );
        assert_eq!(&built.args[built.args.len() - 2..], [MODE, PROTOCOL]);
        #[cfg(windows)]
        assert!(built.binary.to_ascii_lowercase().ends_with("wsl.exe"));
        #[cfg(not(windows))]
        assert_eq!(built.binary, "agentc2-host");
    }

    #[test]
    fn host_entrypoint_reads_rust_history_without_transcript_text() {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join(".claude/projects/fixture");
        std::fs::create_dir_all(&project).unwrap();
        let session = "01234567-89ab-cdef-0123-456789abcdef";
        let item = json!({
            "type":"assistant", "timestamp":"2026-01-01T00:00:00Z", "model":"fixture-model",
            "message":{"id":"message-1", "usage":{"input_tokens":5,"output_tokens":7}}
        });
        std::fs::write(
            project.join(format!("{session}.jsonl")),
            format!("{item}\n"),
        )
        .unwrap();
        let request = json!({"provider":"claude", "sessionId":session});
        let response = serve(PROTOCOL, request.to_string().as_bytes(), home.path());
        assert_eq!(response["protocol"], PROTOCOL);
        assert_eq!(
            response["result"]["usageSamples"][0]["model"],
            "fixture-model"
        );
        assert_eq!(response["result"]["usageSamples"][0]["totalTokens"], 12.0);
        assert!(!response.to_string().contains("message-1"));
    }

    #[test]
    fn host_entrypoint_rejects_mismatched_protocol_and_oversized_input() {
        let home = tempfile::tempdir().unwrap();
        let response = serve("v0", [].as_slice(), home.path());
        assert!(response["error"].as_str().is_some());
        let response = serve(
            PROTOCOL,
            vec![b' '; INPUT_LIMIT + 1].as_slice(),
            home.path(),
        );
        assert!(response["error"].as_str().is_some());
    }
}
