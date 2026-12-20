use super::{
    Arc, ConfiguredRoute, DeviceAuthority, Duration, HashMap, Instant, LOOP_RPCS, LiveTerminal,
    Request, StreamExt, Terminals, Value, json, list_live_terminals, stream,
};
use crate::companion_gateway::observer::{decode_companion_png, valid_session_name};
use crate::worktree::valid_operation_id;

pub enum TerminalTool {
    ListFlash,
    DecideFlash(Value),
    UploadImage(String),
    SitRepSource {
        name: String,
        operation: String,
    },
    SitRepTarget {
        repository: String,
        source: Value,
        patch: String,
    },
}

pub(super) type RunTerminalTool =
    dyn Fn(Option<(String, u16)>, TerminalTool) -> Result<Value, String> + Send + Sync;

#[derive(Default)]
pub(super) struct FlashCache {
    sampled_at: Option<Instant>,
    hosts: HashMap<ConfiguredRoute, (bool, Vec<Value>)>,
}

impl Terminals {
    pub(in crate::companion_gateway) async fn flash_list(
        self: &Arc<Self>,
        request: &Request,
        authority: &DeviceAuthority,
    ) -> Result<Option<Value>, String> {
        drop(authority.check()?);
        if !request.args.is_empty() {
            return Err("Invalid Flash Traffic list request".into());
        }
        let hosts = self
            .workspace
            .configured_hosts()
            .map_err(|error| error.to_string())?;
        let routes = ConfiguredRoute::enabled(&hosts);
        let mut cache = self.flash.lock().await;
        if cache
            .sampled_at
            .is_none_or(|sample| sample.elapsed() >= Duration::from_secs(2))
            || routes.len() != cache.hosts.len()
            || routes.iter().any(|route| !cache.hosts.contains_key(route))
        {
            cache.hosts.retain(|route, _| routes.contains(route));
            let terminals = Arc::clone(self);
            let reader = authority.clone();
            let responses = stream::iter(routes.clone().into_iter().map(move |route| {
                let terminals = Arc::clone(&terminals);
                let reader = reader.clone();
                async move {
                    let result = terminals
                        .host_tool(&route, TerminalTool::ListFlash, &reader, None)
                        .await;
                    (route, result)
                }
            }))
            .buffer_unordered(4)
            .collect::<Vec<_>>()
            .await;
            drop(authority.check()?);
            for (route, response) in responses {
                let cached = cache.hosts.entry(route).or_default();
                match response {
                    Ok(Value::Array(mut rows)) => {
                        rows.retain(|row| {
                            row["provider"] == "claude"
                                && row["id"].as_str().is_some_and(valid_operation_id)
                                && row["name"].as_str().is_some_and(valid_session_name)
                        });
                        *cached = (true, rows);
                    }
                    _ => cached.0 = false,
                }
            }
            cache.sampled_at = Some(Instant::now());
            if cache.hosts.values().any(|(connected, rows)| {
                *connected && rows.iter().any(|row| row["state"] == "pending")
            }) {
                self.roster.lock().await.take();
            }
        }
        drop(authority.check()?);
        let current = ConfiguredRoute::enabled(
            &self
                .workspace
                .configured_hosts()
                .map_err(|error| error.to_string())?,
        );
        let mut result = Vec::new();
        for route in routes.iter().filter(|route| current.contains(route)) {
            let host_name = hosts
                .iter()
                .find(|host| host["id"] == route.id.as_str())
                .and_then(|host| host["name"].as_str())
                .unwrap_or(&route.id);
            if let Some((connected, rows)) = cache.hosts.get(route) {
                for mut row in rows.iter().cloned() {
                    row["hostId"] = json!(route.id);
                    row["hostName"] = json!(host_name);
                    row["connected"] = json!(connected);
                    result.push(row);
                }
            }
        }
        result.sort_by(|a, b| {
            a["createdAt"]
                .as_f64()
                .unwrap_or_default()
                .total_cmp(&b["createdAt"].as_f64().unwrap_or_default())
        });
        Ok(Some(Value::Array(result)))
    }

    pub(super) async fn tool_action(
        self: &Arc<Self>,
        source: &Arc<LiveTerminal>,
        client_id: &str,
        request: &Request,
        authority: &DeviceAuthority,
    ) -> Result<Option<Value>, String> {
        let _permit = {
            let _authorized = authority.check()?;
            let (_, _, ready, exit_code) = source.observer().status();
            if !ready || exit_code.is_some() || !self.available(source) {
                return Err("Terminal is disconnected or changed; refresh sessions".into());
            }
            source.action(client_id)?
        };
        match (request.method.as_str(), request.args.as_slice()) {
            ("flash:decide", [input]) => {
                if !source.source.managed || source.provider != "claude" {
                    return Err("Flash Traffic requires a managed Claude terminal".into());
                }
                let id = input["id"]
                    .as_str()
                    .filter(|id| valid_operation_id(id))
                    .ok_or("Invalid Flash Traffic request ID")?;
                let decision = input["decision"]
                    .as_str()
                    .filter(|decision| matches!(*decision, "allow" | "deny"))
                    .ok_or("Invalid Flash Traffic decision")?;
                let payload = json!({"action":"flash_decide", "name":source.source.name, "id":id,
                    "decision":decision, "expectedTerminal":source.identity});
                let result = self
                    .host_tool(
                        &source.route,
                        TerminalTool::DecideFlash(payload),
                        authority,
                        Some((source, client_id)),
                    )
                    .await;
                self.flash.lock().await.sampled_at = None;
                result.map(Some)
            }
            ("image:upload", [Value::String(_), Value::String(encoded)]) => {
                let png = decode_companion_png(encoded)?;
                self.verify_image_target(source).await?;
                let path = self
                    .host_tool(
                        &source.route,
                        TerminalTool::UploadImage(png),
                        authority,
                        Some((source, client_id)),
                    )
                    .await?;
                self.verify_image_target(source).await?;
                drop(authority.check()?);
                if !source.source.is_owned_by(client_id) {
                    return Err(
                        "Terminal control changed during image upload; no path was returned".into(),
                    );
                }
                Ok(Some(path))
            }
            (method, args) if LOOP_RPCS.contains(&method) => {
                if !source.source.managed || source.provider != "claude" {
                    return Err("Loop Breaker requires a managed Claude terminal".into());
                }
                let (action, fault) = match (method, args) {
                    ("loop:review", [_, _]) => ("review", None),
                    ("loop:interrupt" | "loop:reset", [_, _, Value::String(fault)])
                        if valid_operation_id(fault) =>
                    {
                        (method.trim_start_matches("loop:"), Some(fault.as_str()))
                    }
                    _ => return Err("Invalid Loop Breaker fault request".into()),
                };
                let generation = source.identity.generation();
                let result = crate::loop_breaker::act(
                    &self.workspace,
                    crate::loop_breaker::Scope {
                        home: &self.home,
                        name: &source.source.name,
                        route: source.route.route(),
                        host_id: Some(&source.route.id),
                        generation: Some(&generation),
                    },
                    action,
                    fault,
                    || {
                        let _authorized = authority.check()?;
                        if !self.available(source) || !source.source.is_owned_by(client_id) {
                            return Err(
                                "Terminal control changed; refresh sessions before acting".into()
                            );
                        }
                        Ok(())
                    },
                )
                .await?;
                self.roster.lock().await.take();
                Ok(Some(
                    super::super::phone_loop_fault(
                        &format!("{}/tmux:{}", source.route.id, source.source.name),
                        &generation,
                        &result,
                    )
                    .unwrap_or(Value::Null),
                ))
            }
            _ => Err("Invalid terminal tool request".into()),
        }
    }

    async fn verify_image_target(&self, source: &LiveTerminal) -> Result<(), String> {
        let rows = list_live_terminals(source.route.route(), &self.home)
            .await
            .map_err(|_| "Could not verify the terminal selected for image upload")?;
        if self.available(source)
            && rows.iter().any(|session| {
                session.identity == source.identity
                    && session.row.id == source.source.name
                    && session.row.state == "live"
                    && session.chat_session_id.is_none()
            })
        {
            Ok(())
        } else {
            Err("Terminal changed; no image path was returned".into())
        }
    }

    pub(super) async fn host_tool(
        self: &Arc<Self>,
        route: &ConfiguredRoute,
        tool: TerminalTool,
        authority: &DeviceAuthority,
        controller: Option<(&Arc<LiveTerminal>, &str)>,
    ) -> Result<Value, String> {
        let slot = Arc::clone(&self.tool_slots)
            .acquire_owned()
            .await
            .map_err(|_| "Terminal tools are unavailable")?;
        let terminals = Arc::clone(self);
        let route = route.clone();
        let authority = authority.clone();
        let controller = controller.map(|(source, client)| (Arc::clone(source), client.to_owned()));
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            drop(authority.check()?);
            if !terminals.current(&route) {
                return Err("Terminal host changed; refresh sessions".into());
            }
            if let Some((source, client)) = controller {
                let (_, _, ready, exit_code) = source.observer().status();
                if !ready || exit_code.is_some() || !source.source.is_owned_by(&client) {
                    return Err("Terminal disconnected or control changed before dispatch".into());
                }
            }
            (terminals.run_tool)(route.ssh, tool)
        })
        .await
        .map_err(|_| "Terminal tool outcome could not be confirmed".to_owned())?
    }
}
