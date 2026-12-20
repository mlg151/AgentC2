use super::{DeviceAuthority, Request, RequestLedger, WorkspaceStore, phone_settings};
use serde_json::Value;
use std::sync::Arc;
use tokio::sync::broadcast;

pub(super) const RPCS: [&str; 5] = [
    "oporder:list",
    "oporder:preview",
    "oporder:enroll",
    "oporder:save",
    "oporder:cancel",
];

pub enum OpOrderRequest {
    List,
    Preview(Value),
    Enroll { order: Value, revision: String },
    Save { previous: Value, remove: bool },
    Cancel,
}

pub(super) type Handler = dyn Fn(&str, OpOrderRequest, &dyn Fn() -> Result<(), String>) -> Result<Value, String>
    + Send
    + Sync;

impl OpOrderRequest {
    fn parse(request: &Request) -> Result<Self, String> {
        match (request.method.as_str(), request.args.as_slice()) {
            ("oporder:list", []) => Ok(Self::List),
            ("oporder:preview", [order @ Value::Object(_)]) => Ok(Self::Preview(order.clone())),
            ("oporder:enroll", [order @ Value::Object(_), Value::String(revision)]) => {
                Ok(Self::Enroll {
                    order: order.clone(),
                    revision: revision.clone(),
                })
            }
            ("oporder:save", [previous @ Value::Object(_), Value::Bool(remove)]) => {
                Ok(Self::Save {
                    previous: previous.clone(),
                    remove: *remove,
                })
            }
            ("oporder:cancel", []) => Ok(Self::Cancel),
            _ => Err("Invalid OpOrder request".into()),
        }
    }

    fn mutates_workspace(&self) -> bool {
        matches!(self, Self::Enroll { .. } | Self::Save { .. })
    }
}

async fn run(
    handler: Arc<Handler>,
    authority: DeviceAuthority,
    action: OpOrderRequest,
) -> Result<Value, String> {
    tokio::task::spawn_blocking(move || {
        handler(&authority.device_id, action, &|| {
            drop(authority.check()?);
            Ok(())
        })
    })
    .await
    .map_err(|_| "OpOrder request failed".to_owned())?
}

pub(super) async fn outcome(
    request: &Request,
    workspace: Option<&Arc<WorkspaceStore>>,
    ledger: &Arc<RequestLedger>,
    events: &broadcast::Sender<(String, Value)>,
    authority: DeviceAuthority,
    supports_launch: bool,
) -> Result<Option<Value>, String> {
    let handler = authority
        .production
        .as_ref()
        .and_then(|control| control.oporders.get())
        .cloned()
        .ok_or("OpOrders require a writable production workspace")?;
    drop(authority.check()?);
    let action = OpOrderRequest::parse(request)?;
    if !action.mutates_workspace() {
        return run(handler, authority, action).await.map(Some);
    }

    let workspace = workspace.ok_or("OpOrders require a writable workspace")?;
    let request = request.clone();
    let ledger = Arc::clone(ledger);
    let worker = Arc::clone(&handler);
    let caller = authority.clone();
    let device = caller.device_id.clone();
    let events = events.clone();
    // Once admitted, finish recording the result even if this socket closes.
    // Store only the acknowledgement in the ledger, since the settings can
    // include private project instructions.
    tokio::spawn(async move {
        ledger
            .once(&device, &request, || async {
                run(worker, caller, action).await?;
                let _ = events.send(("state:updated".into(), Value::Null));
                Ok(None)
            })
            .await
    })
    .await
    .map_err(|_| "OpOrder request failed".to_owned())??;

    let orders = run(handler, authority, OpOrderRequest::List).await?;
    let document = workspace.document().map_err(|error| error.to_string())?;
    let mut settings = phone_settings(&document["settings"], supports_launch);
    settings["opOrders"] = orders;
    Ok(Some(settings))
}
