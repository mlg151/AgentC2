use std::{future::Future, pin::Pin};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::launch::{self, Preset};

/// The deployed phone create payload. The host and preset are workspace IDs;
/// the phone never supplies executable commands, arguments, or SSH options.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PhoneLaunchRequest {
    #[serde(default)]
    pub host_id: String,
    pub provider: String,
    #[serde(default)]
    pub cwd: String,
    pub title: Option<String>,
    pub preset_id: Option<String>,
    pub instructions: Option<String>,
    pub conversation_id: Option<String>,
    pub agent_id: Option<String>,
    pub transport: Option<String>,
    pub roe_profile: Option<String>,
    pub launch_id: Option<String>,
    pub model: Option<String>,
    pub worktree: Option<Value>,
    #[serde(default)]
    pub recover_sitrep: bool,
}

impl PhoneLaunchRequest {
    pub(super) fn parse(args: &[Value]) -> Result<Self, String> {
        let [Value::Object(value)] = args else {
            return Err("Invalid session launch".into());
        };
        let mut launch: Self = serde_json::from_value(Value::Object(value.clone()))
            .map_err(|_| "Invalid session launch")?;
        if !launch::PROVIDERS.contains(&launch.provider.as_str()) {
            return Err("Invalid provider".into());
        }
        if launch.host_id.is_empty() {
            launch.host_id = "default".into();
        }
        if launch.recover_sitrep {
            return Err("Recover this SitRep from the desktop".into());
        }
        if let Some(worktree) = &launch.worktree
            && !worktree.as_object().is_some_and(|task| {
                task.keys().all(|key| {
                    matches!(
                        key.as_str(),
                        "operationId" | "repository" | "baseRef" | "slug"
                    )
                })
            })
        {
            return Err("Invalid isolated task".into());
        }
        if launch.cwd.contains('\0')
            || launch.cwd.len() > 4096
            || launch
                .title
                .as_ref()
                .is_some_and(|title| title.encode_utf16().count() > 100 || title.contains('\0'))
            || launch
                .instructions
                .as_ref()
                .is_some_and(|text| text.encode_utf16().count() > 20_000 || text.contains('\0'))
        {
            return Err("Invalid session launch text".into());
        }
        if launch.model.as_ref().is_some_and(|model| {
            model.is_empty()
                || model.encode_utf16().count() > 200
                || model
                    .chars()
                    .any(|ch| ch.is_whitespace() || ch.is_control())
        }) {
            return Err("Invalid launch model".into());
        }
        Ok(launch)
    }
}

/// Checked again on the launch path after host reads and before dispatch.
pub struct LaunchAuthorization {
    pub(super) current: Box<dyn Fn() -> Result<(), String> + Send + Sync>,
    pub chat_available: bool,
}

impl LaunchAuthorization {
    pub fn check(&self) -> Result<(), String> {
        (self.current)()
    }
}

pub(super) type LaunchFuture = Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
pub(super) type LaunchSession = dyn Fn(Option<(String, u16)>, PhoneLaunchRequest, LaunchAuthorization) -> LaunchFuture
    + Send
    + Sync;

pub(super) fn preset_summary(value: &Value) -> Option<Value> {
    let preset: Preset = serde_json::from_value(value.clone()).ok()?;
    let binary = launch::provider_binary(&preset.provider)?;
    let requires_terminal = preset.command != binary || !preset.args.trim().is_empty();
    let transport = if requires_terminal {
        "terminal"
    } else {
        "chat"
    };
    let gated_unavailable =
        launch::validate_roe_launch(&preset.provider, transport, Some(&preset), "gated").is_err();
    Some(json!({
        "id": preset.id, "provider": preset.provider, "name": preset.name,
        "hostId": preset.host_id, "cwd": preset.cwd, "roeProfile": preset.roe_profile,
        "fullPermissions": preset.full_permissions, "attentionHooks": preset.attention_hooks,
        "command": binary, "args": "", "instructions": "",
        "requiresTerminal": requires_terminal, "gatedUnavailable": gated_unavailable,
    }))
}
