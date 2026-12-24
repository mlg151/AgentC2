//! Fixed, versioned inspector RPC. Only the saved host route reaches ssh.
//! The project, file name and contents travel exclusively on stdin.
use crate::chat_remote::{Invocation, run, ssh_args};
use serde_json::Value;
use std::time::Duration;

pub const MODE: &str = "project-ssh";
pub const LIMIT: usize = 6_100_000;

fn invocation(target: &str, port: u16, action: &str, input: &Value) -> Result<Invocation, String> {
    if !agentc2_core::terminal::valid_ssh_target(target, port)
        || !matches!(action, "inspect" | "save")
    {
        return Err("Invalid inspector route".into());
    }
    let mut args = ssh_args(target, port).map_err(|e| e.to_string())?;
    args.truncate(args.len() - 3);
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
            "v1",
            action,
        ]
        .map(str::to_owned),
    );
    let stdin = serde_json::to_vec(input).map_err(|e| e.to_string())?;
    if stdin.len() > LIMIT {
        return Err("Project request too large".into());
    }
    Ok(Invocation {
        binary: agentc2_core::terminal::ssh_binary()
            .to_string_lossy()
            .into_owned(),
        args,
        stdin,
    })
}

pub fn request(target: &str, port: u16, action: &str, input: &Value) -> Result<Value, String> {
    let command = invocation(target, port, action, input)?;
    let result = run(
        &command,
        Duration::from_secs(25),
        "Check the SSH host and matching agentc2-host installation",
        |_| {},
    )
    .map_err(|e| format!("{e}. Reload before retrying."))?;
    if result["hostId"] != input["hostId"]
        || result["project"] != input["project"]
        || (action == "save" && result["path"] != input["path"])
    {
        return Err("Project response no longer matches selection".into());
    }
    Ok(result)
}

#[cfg(target_os = "linux")]
pub fn serve(action: &str, bytes: &[u8]) -> Result<Value, String> {
    use agentc2_core::project_inspector::{inspect_local_project, save_local_project_file};
    if bytes.len() > LIMIT {
        return Err("Project request too large".into());
    }
    match action {
        "inspect" => inspect_local_project(
            &serde_json::from_slice(bytes).map_err(|_| "Invalid project request")?,
        )
        .map(|r| serde_json::json!(r)),
        "save" => save_local_project_file(
            &serde_json::from_slice(bytes).map_err(|_| "Invalid project request")?,
        )
        .map(|r| serde_json::json!(r)),
        _ => Err("Unsupported inspector operation".into()),
    }
}

#[test]
fn inspector_ssh_never_exposes_paths_or_content_on_argv() {
    let input = serde_json::json!({"project":"/private/path","content":"private"});
    let cmd = invocation("fixture", 2222, "save", &input).unwrap();
    assert!(!cmd.args.join(" ").contains("private"));
    assert!(cmd.args.contains(&"StrictHostKeyChecking=yes".to_string()));
    assert_eq!(serde_json::from_slice::<Value>(&cmd.stdin).unwrap(), input);
    assert!(invocation("-bad", 22, "save", &input).is_err());
}
