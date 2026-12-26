//! Notifications have their own connection budget. This path deliberately
//! never constructs a terminal view, chat client, or request dispatcher.
use super::*;

const SNAPSHOT_LIMIT: usize = 100;

fn pending(items: &Value) -> Vec<Value> {
    items.as_array().into_iter().flatten().rev().filter_map(|item| {
        if item["acknowledged"] == true { return None; }
        let target = item["sessionKey"].as_str()?;
        let (host, session) = target.split_once('/')?;
        let id = item["id"].as_str()?;
        if id.is_empty() || id.len()>128 || host.is_empty() || session.is_empty() || target.len()>320 ||
            !matches!(item["confidence"].as_str(),Some("confirmed"|"inferred")) { return None; }
        let kind = match item["kind"].as_str()? {
            "failed" | "failure" | "error" => "failure",
            "completed" | "complete" | "completion" => "completion",
            "input" | "input_required" | "input-required" | "permission" | "question" | "waiting" | "approval" => "input",
            _ => return None
        };
        let generation=crate::centcom::fingerprint(&json!([id,target,item["signature"],item["createdAt"]]));
        Some(json!({"id":id,"kind":kind,"target":target,"generation":generation,"time":item["createdAt"],"confidence":item["confidence"]}))
    }).take(SNAPSHOT_LIMIT + 1).collect()
}

pub(super) async fn upgrade(
    State(gateway): State<Arc<Gateway>>,
    uri: Uri,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> Response {
    let Ok((_, _, expires_at, revocation)) = gateway.authorize(&headers, true) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    if uri.query().is_some() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Ok(permit) = Arc::clone(&gateway.alert_connections).try_acquire_owned() else {
        return StatusCode::TOO_MANY_REQUESTS.into_response();
    };
    let mut revoked = revocation.subscribe();
    let mut stopped = gateway.stopped.clone();
    ws.max_message_size(512).max_frame_size(512).on_upgrade(move |mut socket| async move {
        let _permit=permit;
        let mut previous=None;
        let mut clock=tokio::time::interval(Duration::from_millis(800));
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let deadline=wait_for_expiry(expires_at);
        tokio::pin!(deadline);
        loop {
            if *revoked.borrow() { close_revoked(&mut socket).await; break; }
            if *stopped.borrow() { close_disabled(&mut socket).await; break; }
            tokio::select! {
                biased;
                _ = revoked.changed() => { close_revoked(&mut socket).await; break; }
                _ = stopped.changed() => { close_disabled(&mut socket).await; break; }
                _ = &mut deadline => { close_expired(&mut socket).await; break; }
                frame = socket.recv() => match frame {
                    Some(Ok(Frame::Ping(_) | Frame::Pong(_))) => continue,
                    _ => { let _ = send(&mut socket,Frame::Close(None)).await; break; }
                },
                _ = clock.tick() => {
                    let items = if let Some(store)=gateway.attention.clone() {
                        let Ok(Ok(state))=tokio::task::spawn_blocking(move ||store.load()).await else {continue;};
                        let fallback=if gateway.production.is_some(){String::new()}else{attention_host_id(gateway.terminal.as_ref(),&gateway.bootstrap)};
                        let current=seed_attention(&state.items,&fallback);
                        if let Ok(mut live)=gateway.attention_list.lock(){*live=current.clone();}
                        current
                    } else {current_attention(&gateway.attention_list)};
                    let mut alerts=gateway.production.as_ref().and_then(|control|control.reviews.lock().ok().map(|rows|rows.clone())).unwrap_or_default();
                    let attention = pending(&items);
                    let truncated = alerts.len() + attention.len() > SNAPSHOT_LIMIT;
                    // Keep room for both types of alert. Either can use the
                    // other's spare slots when its queue is shorter.
                    let attention_slots = attention.len().min(SNAPSHOT_LIMIT - alerts.len().min(SNAPSHOT_LIMIT / 2));
                    alerts.truncate(SNAPSHOT_LIMIT - attention_slots);
                    alerts.extend(attention.into_iter().take(attention_slots));
                    let mut snapshot = json!({"event":"alerts:snapshot","items":alerts});
                    if truncated { snapshot["truncated"] = json!(true); }
                    let snapshot = snapshot.to_string();
                    if previous.as_ref()==Some(&snapshot) {continue;}
                    if *stopped.borrow() || *revoked.borrow() || now_ms()>=expires_at {continue;}
                    if !send(&mut socket,Frame::Text(snapshot.clone().into())).await {break;}
                    previous=Some(snapshot);
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn alerts_are_host_scoped_and_omit_content() {
        let items = ["one","two"].iter().map(|host| json!({"id":host,"sessionKey":format!("{host}/tmux:same"),"confidence":"confirmed","kind":"completed","createdAt":"2026-01-01T00:00:00Z","detail":"private", "signature":"private","sessionIdentity":{"transport":"chat","chatSessionId":"private-chat"}})).collect();
        let snapshot = pending(&Value::Array(items));
        assert_eq!(snapshot.len(), 2);
        assert_ne!(snapshot[0]["target"], snapshot[1]["target"]);
        assert_ne!(snapshot[0]["generation"], snapshot[1]["generation"]);
        assert!(
            snapshot
                .iter()
                .all(|item| item.get("sessionIdentity").is_none())
        );
        assert!(!json!(snapshot).to_string().contains("private"));
    }
}
