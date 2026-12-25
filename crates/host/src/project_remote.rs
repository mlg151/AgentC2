//! Fixed, versioned inspector RPC. Only the saved host route reaches ssh.
//! The project, file name and contents travel exclusively on stdin.
use crate::chat_remote::{Invocation, run, ssh_args};
use agentc2_core::project_inspector::{
    PROJECT_MAX_BYTES, ProjectInspectRequest, ProjectInspectResult, ProjectSaveRequest,
    ProjectSaveResult, redact_project_content, validate_project_dir, validate_project_edit,
    validate_project_file,
};
use serde_json::Value;
use std::time::Duration;

pub const MODE: &str = "project-ssh";
pub const PROTOCOL: &str = "v2";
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
            PROTOCOL,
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

fn request(target: &str, port: u16, action: &str, input: &Value) -> Result<Value, String> {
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

fn sanitize_inspection(
    expected: &ProjectInspectRequest,
    mut result: ProjectInspectResult,
) -> Result<ProjectInspectResult, String> {
    if result.host_id != expected.host_id
        || result.project != expected.project
        || expected
            .path
            .as_ref()
            .is_some_and(|path| !matches!(result.files.as_slice(), [entry] if entry.path == *path))
    {
        return Err("Project response no longer matches selection".into());
    }
    // Apply the renderer's redaction policy even if the SSH reply omitted it.
    for entry in &mut result.files {
        if entry.kind != validate_project_file(&entry.path)? {
            return Err("Unexpected project file in inspector response".into());
        }
        if let Some(content) = &entry.content {
            if content.len() > PROJECT_MAX_BYTES || (!entry.exists && !content.is_empty()) {
                return Err("Invalid inspector response".into());
            }
            if entry.exists {
                let (display, redacted) = redact_project_content(&entry.path, content)?;
                entry.content = Some(display);
                entry.redacted |= redacted;
            }
        }
    }
    Ok(result)
}

pub fn inspect(
    target: &str,
    port: u16,
    input: &ProjectInspectRequest,
) -> Result<ProjectInspectResult, String> {
    validate_project_dir(&input.project)?;
    if let Some(path) = &input.path {
        validate_project_file(path)?;
    }
    let result = request(target, port, "inspect", &serde_json::json!(input))?;
    let result = serde_json::from_value(result).map_err(|_| "Invalid inspector response")?;
    sanitize_inspection(input, result)
}

pub fn save(
    target: &str,
    port: u16,
    input: &ProjectSaveRequest,
    authorize: impl Fn() -> Result<(), String>,
) -> Result<ProjectSaveResult, String> {
    validate_project_edit(input)?;
    authorize()?;
    let result = request(target, port, "save", &serde_json::json!(input))?;
    serde_json::from_value(result).map_err(|_| "Invalid inspector response".to_owned())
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
    assert!(
        cmd.args
            .ends_with(&["agentc2-host", "project-ssh", "v2", "save"].map(str::to_owned))
    );
    assert!(cmd.args.contains(&"StrictHostKeyChecking=yes".to_string()));
    assert_eq!(serde_json::from_slice::<Value>(&cmd.stdin).unwrap(), input);
    assert!(invocation("-bad", 22, "save", &input).is_err());
}

#[test]
fn desktop_redacts_structured_credentials_from_inspector_replies() {
    use serde_json::json;
    let req = ProjectInspectRequest {
        host_id: "remote".into(),
        project: "/fixture/repository".into(),
        path: Some(".mcp.json".into()),
    };
    let legacy_reply = serde_json::from_value(json!({
        "hostId": "remote", "project": "/fixture/repository", "files": [{
            "path": ".mcp.json", "kind": "mcp", "exists": true, "revision": "a".repeat(64),
            "content": r#"{"credentials":{"entries":["fixture-private", "${TOKEN}"]}}"#,
            "redacted": false,
        }],
    }))
    .unwrap();
    let result = sanitize_inspection(&req, legacy_reply).unwrap();
    assert!(result.files[0].redacted);
    let display = result.files[0].content.as_deref().unwrap();
    assert!(!display.contains("fixture-private"));
    assert!(display.contains("${TOKEN}"));
}
