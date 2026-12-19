use super::{Arc, DeviceAuthority, Request, TerminalViews, Terminals, Value, json};
use crate::{
    companion_gateway::{
        chat_hosts::ChatViews,
        development::{Development, Lease},
        routes::ConfiguredRoute,
    },
    dev_url::{DevUrl, observed_urls, open_forward},
};

pub(in crate::companion_gateway) const RPCS: [&str; 2] = ["tunnel:list", "tunnel:open"];

pub(in crate::companion_gateway) async fn outcome(
    request: &Request,
    terminals: &Arc<Terminals>,
    views: &mut TerminalViews,
    chats: &ChatViews,
    preview: &Arc<Development>,
    authority: DeviceAuthority,
) -> Result<Option<Value>, String> {
    drop(authority.check()?);
    match (request.method.as_str(), request.args.as_slice()) {
        ("tunnel:list", [Value::String(key)]) => {
            if let Some(source) = views
                .find_session(key)
                .filter(|source| terminals.available(source))
            {
                let tail = source.observer().tail();
                return Ok(Some(hints(&source.route, observed_urls(&tail))));
            }
            if let Some(chat) = chats.preview(key).await? {
                return Ok(Some(hints(&chat.route, chat_urls(&chat.events))));
            }
            Ok(Some(json!([])))
        }
        ("tunnel:open", [Value::String(id), Value::String(raw)]) => {
            let url = DevUrl::parse(raw)?;
            let terminal = views.views.iter().find_map(|(source, view)| {
                (view.id() == Some(id.as_str()) && terminals.available(source))
                    .then(|| (Arc::clone(source), view.lifetime()))
            });
            if let Some((source, lifetime)) = terminal {
                if !observed_urls(&source.observer().tail()).contains(&raw.as_str()) {
                    return Err(
                        "This development URL is no longer visible in the selected terminal".into(),
                    );
                }
                let native = Arc::downgrade(&source);
                let terminals = Arc::clone(terminals);
                let active = move || {
                    lifetime.strong_count() > 0
                        && native.upgrade().is_some_and(|source| {
                            let (_, _, ready, exited) = source.observer().status();
                            terminals.available(&source) && ready && exited.is_none()
                        })
                };
                return issue(preview, authority, &source.route, url, active).await;
            }
            let chat = chats.preview(id).await?.ok_or(
                "Open the terminal or the connected chat before forwarding a development URL",
            )?;
            if !chat_urls(&chat.events).contains(&raw.as_str()) {
                return Err(
                    "This development URL is no longer visible in the selected chat".into(),
                );
            }
            let route = chat.route.clone();
            issue(preview, authority, &route, url, chat.active()).await
        }
        _ => Err("Invalid development preview request".into()),
    }
}

fn hints(route: &ConfiguredRoute, urls: Vec<&str>) -> Value {
    let hints: Vec<_> = urls.into_iter().filter_map(|hint| {
        let url = DevUrl::parse(hint).ok()?;
        Some(json!({"url":hint,"hostId":route.id,"port":url.destination().1,"local":route.ssh.is_none()}))
    }).collect();
    json!(hints)
}

fn chat_urls(events: &Value) -> Vec<&str> {
    let mut urls = Vec::new();
    for event in events.as_array().into_iter().flatten().rev() {
        let data = &event["data"];
        let text = match event["type"].as_str() {
            Some("message.completed") if data["role"] == "assistant" => data["text"].as_str(),
            Some("tool.completed") if data["isError"] == false => data["output"].as_str(),
            _ => None,
        };
        for url in text.into_iter().flat_map(observed_urls) {
            if !urls.contains(&url) {
                urls.push(url);
                if urls.len() == 8 {
                    return urls;
                }
            }
        }
    }
    urls
}

async fn issue(
    preview: &Arc<Development>,
    authority: DeviceAuthority,
    route: &ConfiguredRoute,
    url: DevUrl<'_>,
    active: impl Fn() -> bool + Send + Sync + 'static,
) -> Result<Option<Value>, String> {
    if !active() {
        return Err("The session view changed; open the preview again".into());
    }
    let (target, forward) = if let Some((host, port)) = route.ssh.clone() {
        let raw = url.local();
        let forward = tokio::task::spawn_blocking(move || {
            open_forward((&host, port), &DevUrl::parse(&raw)?).map_err(|error| error.to_string())
        })
        .await
        .map_err(|_| "Development tunnel could not be started")??;
        (url.mapped(forward.port), Some(forward))
    } else {
        (url.local(), None)
    };
    let target = url::Url::parse(&target).map_err(|_| "Invalid forwarded development URL")?;
    preview
        .issue(Lease {
            target,
            active: Box::new(move || active() && authority.check().is_ok()),
            _forward: forward,
        })
        .await
        .map(|link| Some(json!(link)))
}
