use serde::Deserialize;
use tokio::sync::broadcast;

use super::{
    Arc, ConfiguredRoute, DeviceAuthority, Duration, Instant, PhoneLaunchRequest, Request,
    TerminalTool, Terminals, TmuxIdentity, Value, json, list_live_terminals,
};
use crate::{
    chat_protocol::prefixed_hex,
    companion_gateway::{RequestLedger, chat_hosts::ChatGateway},
    launch::new_command_id,
    worktree,
};

pub(in crate::companion_gateway) const RPCS: [&str; 3] =
    ["sitrep:preview", "sitrep:launch", "sitrep:cancel"];
const REVIEW_AGE: Duration = Duration::from_secs(15 * 60);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Source {
    source_host_id: String,
    target_host_id: String,
    name: String,
    operation_id: String,
    repository: String,
    test_command: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Recipient {
    id: String,
    operation_id: String,
    objective: String,
    summary: String,
    next_steps: String,
    title: String,
    slug: String,
    provider: String,
    preset_id: Option<String>,
    roe_profile: Option<String>,
}

impl Recipient {
    fn validate(&self) -> Result<(), String> {
        let text = |value: &str, max| value.encode_utf16().count() <= max && !value.contains('\0');
        if !worktree::valid_operation_id(&self.id)
            || !worktree::valid_operation_id(&self.operation_id)
            || !worktree::valid_slug(&self.slug)
            || !worktree::isolated_launch_allowed(&self.provider, None, None)
            || self.preset_id.as_ref().is_some_and(|id| !text(id, 80))
            || self
                .roe_profile
                .as_deref()
                .is_some_and(|profile| !matches!(profile, "full" | "gated" | "provider-default"))
            || self.objective.trim().is_empty()
            || self.summary.trim().is_empty()
            || !text(&self.objective, 2000)
            || !text(&self.summary, 4000)
            || !text(&self.next_steps, 2000)
            || !text(&self.title, 100)
        {
            return Err("Invalid SitRep recipient".into());
        }
        Ok(())
    }
}

pub(super) struct Review {
    id: String,
    source_route: ConfiguredRoute,
    target_route: ConfiguredRoute,
    source: Source,
    terminal: TmuxIdentity,
    repository: String,
    revision: String,
    expires: Instant,
}

impl Terminals {
    async fn sitrep_terminal(
        &self,
        route: &ConfiguredRoute,
        source: &Source,
    ) -> Result<TmuxIdentity, String> {
        let rows = list_live_terminals(route.route(), &self.home)
            .await
            .map_err(|_| "Could not verify the SitRep source session")?;
        rows.into_iter()
            .find(|session| {
                session.row.id == source.name
                    && session.row.worktree_operation == source.operation_id
                    && session.row.state == "live"
                    && session.row.kind == "managed"
                    && worktree::isolated_launch_allowed(session.row.provider, None, None)
            })
            .map(|session| session.identity)
            .ok_or("SitRep requires an active owned source worktree".into())
    }

    async fn sitrep_source(
        self: &Arc<Self>,
        route: &ConfiguredRoute,
        source: &Source,
        authority: &DeviceAuthority,
    ) -> Result<Value, String> {
        let evidence = self
            .host_tool(
                route,
                TerminalTool::SitRepSource {
                    name: source.name.clone(),
                    operation: source.operation_id.clone(),
                },
                authority,
                None,
            )
            .await?;
        if evidence["source"]["name"] != source.name
            || evidence["source"]["operationId"] != source.operation_id
            || !evidence["revision"]
                .as_str()
                .is_some_and(worktree::valid_sha256_hex)
            || !evidence["warnings"].is_array()
        {
            return Err("Invalid SitRep source evidence".into());
        }
        Ok(evidence)
    }

    async fn sitrep_target(
        self: &Arc<Self>,
        route: &ConfiguredRoute,
        repository: &str,
        evidence: &Value,
        authority: &DeviceAuthority,
    ) -> Result<Value, String> {
        let patch = evidence["patchBase64"]
            .as_str()
            .ok_or("Missing SitRep patch")?;
        self.host_tool(
            route,
            TerminalTool::SitRepTarget {
                repository: repository.to_owned(),
                source: evidence["source"].clone(),
                patch: patch.to_owned(),
            },
            authority,
            None,
        )
        .await
    }

    async fn preview_sitrep(
        self: &Arc<Self>,
        source: Source,
        authority: DeviceAuthority,
    ) -> Result<Value, String> {
        if !prefixed_hex(&source.name, "hq-", 12)
            || !worktree::valid_operation_id(&source.operation_id)
            || source.repository.encode_utf16().count() > 4096
            || source.repository.contains('\0')
            || (!source.repository.is_empty() && !source.repository.starts_with('/'))
        {
            return Err("Invalid SitRep preview request".into());
        }
        if !source.test_command.is_empty() {
            return Err("Run verification commands from the desktop SitRep tool".into());
        }
        let hosts = self
            .workspace
            .configured_hosts()
            .map_err(|error| error.to_string())?;
        let routes = ConfiguredRoute::enabled(&hosts);
        let route = |id: &str| {
            routes
                .iter()
                .find(|route| route.id == id && (cfg!(target_os = "linux") || route.ssh.is_some()))
                .cloned()
                .ok_or("SitRep requires enabled Linux execution hosts")
        };
        let source_route = route(&source.source_host_id)?;
        let target_route = route(&source.target_host_id)?;
        if source_route != target_route && source.repository.is_empty() {
            return Err("Choose the primary Git checkout on the recipient host".into());
        }

        // Serialize replacement and cancellation of a device's approval with
        // the preview. A revoked connection cannot install a new approval.
        let mut reviews = self.sitrep_reviews.lock().await;
        let now = Instant::now();
        reviews.retain(|device, review| device != &authority.device_id && review.expires > now);
        let terminal = self.sitrep_terminal(&source_route, &source).await?;
        let mut evidence = self
            .sitrep_source(&source_route, &source, &authority)
            .await?;
        let repository = if source.repository.is_empty() {
            evidence["source"]["repository"]
                .as_str()
                .ok_or("Missing source repository")?
        } else {
            &source.repository
        }
        .to_owned();
        let target = self
            .sitrep_target(&target_route, &repository, &evidence, &authority)
            .await?;
        let ready =
            target["ready"] == true && evidence["warnings"].as_array().is_some_and(Vec::is_empty);
        let id = new_command_id().replace('-', "");
        if ready {
            if terminal != self.sitrep_terminal(&source_route, &source).await?
                || !self.current(&source_route)
                || !self.current(&target_route)
            {
                return Err(
                    "Source or recipient host changed during SitRep preview; review again".into(),
                );
            }
            drop(authority.check()?);
            reviews.insert(
                authority.device_id,
                Review {
                    id: id.clone(),
                    source_route,
                    target_route,
                    source,
                    terminal,
                    repository,
                    revision: evidence["revision"].as_str().unwrap_or_default().to_owned(),
                    expires: Instant::now() + REVIEW_AGE,
                },
            );
        }
        evidence["id"] = json!(id);
        evidence["ready"] = json!(ready);
        evidence["target"] = target;
        evidence
            .as_object_mut()
            .ok_or("Invalid SitRep evidence")?
            .remove("patchBase64");
        Ok(evidence)
    }

    async fn launch_sitrep(
        self: &Arc<Self>,
        recipient: Recipient,
        authority: DeviceAuthority,
        chats: Option<&ChatGateway>,
    ) -> Result<Option<Value>, String> {
        let review = self
            .sitrep_reviews
            .lock()
            .await
            .remove(&authority.device_id)
            .filter(|review| review.id == recipient.id && review.expires > Instant::now())
            .ok_or("SitRep approval expired or changed; preview again")?;
        drop(authority.check()?);
        let source_route = review.source_route;
        let target_route = review.target_route;
        if !self.current(&source_route)
            || self.sitrep_terminal(&source_route, &review.source).await? != review.terminal
        {
            return Err("SitRep source session changed; preview again".into());
        }
        let current = self
            .sitrep_source(&source_route, &review.source, &authority)
            .await?;
        if current["revision"] != review.revision
            || !current["warnings"].as_array().is_some_and(Vec::is_empty)
        {
            return Err("Source changed after SitRep preview; review again".into());
        }
        let target = self
            .sitrep_target(&target_route, &review.repository, &current, &authority)
            .await?;
        if target["ready"] != true {
            return Err("Target is no longer compatible; preview again".into());
        }
        if !self.current(&source_route)
            || self.sitrep_terminal(&source_route, &review.source).await? != review.terminal
        {
            return Err("SitRep source session changed; preview again".into());
        }
        let patch = current["patchBase64"]
            .as_str()
            .ok_or("Missing reviewed patch")?;
        let digest = worktree::sha256_hex(&worktree::decode_sitrep_patch(patch)?);
        let source = &current["source"];
        let instructions = format!(
            "SitRep handoff\nObjective: {}\nSummary: {}\nNext steps: {}\nSource: {}/{} · {} · {}\nSource base: {}\nSource HEAD: {}\nReviewed patch: {} bytes\nNo test command was run for this handoff.",
            recipient.objective,
            recipient.summary,
            recipient.next_steps,
            source_route.id,
            review.source.name,
            source["repository"],
            source["branch"],
            source["baseCommit"],
            source["headCommit"],
            current["patchBytes"]
        );
        if instructions.encode_utf16().count() > 20_000 {
            return Err("SitRep exceeds provider instruction limit".into());
        }
        let worktree = json!({
            "operationId": recipient.operation_id,
            "repository": review.repository,
            "baseRef": source["baseCommit"],
            "slug": recipient.slug,
            "expectedWorktreeRevision": "absent",
            "sitrep": {
                "patchBase64": patch,
                "digest": digest,
                "source": {
                    "version": 1,
                    "hostId": source_route.id,
                    "operationId": review.source.operation_id,
                    "name": review.source.name,
                    "repository": source["repository"],
                    "revision": review.revision,
                },
            },
        });
        let host = target_route.id.clone();
        let chat_available = chats
            .and_then(|chats| chats.host(Some(&host)).ok())
            .is_some_and(|registry| registry.available());
        let mut launched = self
            .create_on_route(
                target_route,
                PhoneLaunchRequest {
                    host_id: host.clone(),
                    provider: recipient.provider,
                    cwd: String::new(),
                    title: Some(recipient.title),
                    preset_id: recipient.preset_id,
                    instructions: Some(instructions),
                    conversation_id: None,
                    agent_id: None,
                    transport: None,
                    roe_profile: recipient.roe_profile,
                    launch_id: Some(recipient.operation_id),
                    model: None,
                    worktree: Some(worktree),
                    recover_sitrep: false,
                },
                authority,
                chat_available,
            )
            .await?;
        if let Some(value) = launched.as_mut() {
            value["hostId"] = json!(host);
        }
        Ok(launched)
    }
}

pub(in crate::companion_gateway) async fn outcome(
    request: &Request,
    terminals: &Arc<Terminals>,
    ledger: &Arc<RequestLedger>,
    events: &broadcast::Sender<(String, Value)>,
    authority: DeviceAuthority,
    chats: Option<&ChatGateway>,
) -> Result<Option<Value>, String> {
    drop(authority.check()?);
    match (request.method.as_str(), request.args.as_slice()) {
        ("sitrep:preview", [input @ Value::Object(_)]) => {
            let source = serde_json::from_value(input.clone())
                .map_err(|_| "Invalid SitRep preview request")?;
            terminals.preview_sitrep(source, authority).await.map(Some)
        }
        ("sitrep:cancel", []) => {
            let mut reviews = terminals.sitrep_reviews.lock().await;
            drop(authority.check()?);
            reviews.remove(&authority.device_id);
            Ok(None)
        }
        ("sitrep:launch", [input @ Value::Object(_)]) => {
            let recipient: Recipient =
                serde_json::from_value(input.clone()).map_err(|_| "Invalid SitRep recipient")?;
            recipient.validate()?;
            let (request, ledger, events, terminals) = (
                request.clone(),
                Arc::clone(ledger),
                events.clone(),
                Arc::clone(terminals),
            );
            let device = authority.device_id.clone();
            let chats = chats.cloned();
            // Record the dispatch before contacting the host and complete the
            // receipt even if the socket disappears during launch.
            tokio::spawn(async move {
                ledger
                    .once(&device, &request, || async {
                        let result = terminals
                            .launch_sitrep(recipient, authority, chats.as_ref())
                            .await?;
                        let _ = events.send(("state:updated".into(), Value::Null));
                        Ok(result)
                    })
                    .await
            })
            .await
            .map_err(|_| "SitRep launch outcome could not be confirmed".to_owned())?
        }
        _ => Err("Invalid SitRep request".into()),
    }
}
