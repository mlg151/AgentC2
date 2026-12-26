//! The same commander is shared by all devices and the desktop. Admission
//! runs again after the commander lock is acquired. Only an acknowledgement
//! goes in the request ledger, never a transcript or configuration.
use super::*;

pub const RPCS: [&str; 10] = [
    "centcom:state",
    "centcom:configure",
    "centcom:start",
    "centcom:submit",
    "centcom:interrupt",
    "centcom:pause",
    "centcom:reset",
    "centcom:decide-directive",
    "centcom:decide-all-directives",
    "centcom:apply-automation",
];

pub trait Commander: Send + Sync {
    fn invoke(
        &self,
        method: &str,
        args: &[Value],
        authorize: &dyn Fn() -> Result<(), String>,
    ) -> Result<Value, String>;

    fn invoke_with_updates(
        &self,
        method: &str,
        args: &[Value],
        authorize: &dyn Fn() -> Result<(), String>,
        publish: &dyn Fn(Value),
    ) -> Result<Value, String> {
        let state = self.invoke(method, args, authorize)?;
        if method != "centcom:state" {
            publish(state.clone());
        }
        Ok(state)
    }
}

async fn run(
    service: Arc<dyn Commander>,
    authority: DeviceAuthority,
    request: Request,
    publish: Option<Arc<RemoteControl>>,
) -> Result<Value, String> {
    tokio::task::spawn_blocking(move || {
        service.invoke_with_updates(
            &request.method,
            &request.args,
            &|| authority.check().map(drop),
            &|state| {
                if let Some(control) = &publish {
                    control.publish_commander(state);
                }
            },
        )
    })
    .await
    .map_err(|_| "Commander unavailable".to_owned())?
}

pub(super) async fn outcome(
    request: &Request,
    ledger: &Arc<RequestLedger>,
    authority: DeviceAuthority,
) -> Result<Option<Value>, String> {
    let control = authority
        .production
        .clone()
        .ok_or("Live commander unavailable")?;
    let service = control
        .commander
        .get()
        .cloned()
        .ok_or("Live commander unavailable")?;
    let mut state = request.clone();
    if request.method != "centcom:state" {
        let request = request.clone();
        let sender = control.clone();
        let caller = authority.clone();
        let ledger = Arc::clone(ledger);
        let executor = service.clone();
        let device = authority.device_id.clone();
        tokio::spawn(async move {
            ledger
                .once(&device, &request, || async {
                    run(executor, caller, request.clone(), Some(sender)).await?;
                    Ok(None)
                })
                .await
        })
        .await
        .map_err(|_| "Commander operation interrupted".to_owned())??;
        state.method = "centcom:state".into();
        state.args.clear();
    }
    run(service, authority, state, None).await.map(Some)
}

impl RemoteControl {
    pub fn attach_commander(&self, service: Arc<dyn Commander>, initial: Value) -> io::Result<()> {
        self.commander
            .set(service)
            .map_err(|_| io::Error::other("Commander already attached"))?;
        self.publish_commander(initial);
        Ok(())
    }

    pub fn publish_commander(&self, state: Value) {
        let mut pending = Vec::new();
        for (field, stage) in [("directives", "pending"), ("automations", "proposed")] {
            for item in state[field]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|row| row["state"] == stage)
                .take(100)
            {
                pending.push(json!({"kind":"review","id":item["id"],"target":item["id"],"generation":item["generation"],"time":item["createdAt"],"confidence":"confirmed"}));
            }
        }
        if let Ok(mut cached) = self.reviews.lock() {
            *cached = pending;
        }
        let _ = self.events().send(("centcom:updated".into(), state));
    }
}
