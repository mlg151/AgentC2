use serde_json::{Value, json};

use crate::{
    chat_protocol::prefixed_hex,
    companion_wire::Request,
    worktree::{valid_operation_id, valid_sha256_hex},
};

pub(super) const RPCS: [&str; 4] = [
    "worktrees:list",
    "diff:files",
    "diff:detail",
    "diff:inspect",
];

#[derive(Clone, Copy)]
pub enum WorktreeRead {
    List,
    Files,
    Detail,
    Inspect,
}

impl WorktreeRead {
    pub(super) fn parse(request: &Request) -> Result<(&str, Self, Value), String> {
        let [input] = request.args.as_slice() else {
            return Err("Invalid worktree review request".into());
        };
        let host = if request.method == "worktrees:list" {
            input.as_str()
        } else {
            input["hostId"].as_str()
        }
        .filter(|host| !host.is_empty() && host.len() <= 80)
        .ok_or("Invalid worktree host")?;
        if request.method == "worktrees:list" {
            return Ok((host, Self::List, json!({})));
        }
        let name = input["name"]
            .as_str()
            .filter(|name| prefixed_hex(name, "hq-", 12))
            .ok_or("Invalid managed worktree session")?;
        let operation = input["operationId"]
            .as_str()
            .filter(|operation| valid_operation_id(operation))
            .ok_or("Invalid worktree operation ID")?;
        let action = match request.method.as_str() {
            "diff:files" => Self::Files,
            "diff:detail" => Self::Detail,
            "diff:inspect" => Self::Inspect,
            _ => return Err("Unsupported worktree review request".into()),
        };
        let mut payload = json!({"name": name, "operationId": operation});
        if matches!(action, Self::Detail | Self::Inspect) {
            payload["fileId"] = json!(
                input["fileId"]
                    .as_str()
                    .filter(|file| valid_sha256_hex(file))
                    .ok_or("Invalid changed file")?
            );
        }
        if matches!(action, Self::Inspect) {
            payload["revision"] = json!(
                input["revision"]
                    .as_str()
                    .filter(|revision| valid_sha256_hex(revision))
                    .ok_or("Invalid worktree diff revision")?
            );
        }
        Ok((host, action, payload))
    }
}
