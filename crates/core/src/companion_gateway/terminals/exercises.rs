use super::{
    Arc, ConfiguredRoute, DeviceAuthority, LaunchAuthorization, Request, Terminals, Value,
};
use crate::companion_gateway::{RequestLedger, chat_hosts::ChatGateway};
use std::{future::Future, pin::Pin};
use tokio::sync::broadcast;

pub(in crate::companion_gateway) const RPC: &str = "exercise:tool";

pub struct PhoneExerciseRequest {
    pub device_id: String,
    pub ssh: Option<(String, u16)>,
    pub action: String,
    pub input: Value,
}

type ExerciseFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
pub(super) type RunExercise =
    dyn Fn(PhoneExerciseRequest, LaunchAuthorization) -> ExerciseFuture + Send + Sync;

impl Terminals {
    pub fn set_exercise_handler(
        &self,
        handler: impl Fn(PhoneExerciseRequest, LaunchAuthorization) -> ExerciseFuture
        + Send
        + Sync
        + 'static,
    ) -> bool {
        self.exercise.set(Box::new(handler)).is_ok()
    }

    pub(in crate::companion_gateway) fn supports_exercises(&self) -> bool {
        self.exercise.get().is_some()
    }

    async fn exercise_action(
        self: &Arc<Self>,
        host: String,
        action: String,
        input: Value,
        authority: DeviceAuthority,
        chats: Option<&ChatGateway>,
    ) -> Result<Option<Value>, String> {
        drop(authority.check()?);
        let handler = self
            .exercise
            .get()
            .ok_or("Joint Exercises are unavailable")?;
        let hosts = self
            .workspace
            .configured_hosts()
            .map_err(|error| error.to_string())?;
        let route = ConfiguredRoute::enabled(&hosts)
            .into_iter()
            .find(|route| route.id == host && (cfg!(target_os = "linux") || route.ssh.is_some()))
            .ok_or("Joint Exercises need an enabled Linux session host")?;
        let chat_available = chats
            .and_then(|chats| chats.host(Some(&host)).ok())
            .is_some_and(|registry| registry.available());
        let terminals = Arc::clone(self);
        let device_id = authority.device_id.clone();
        let ssh = route.ssh.clone();
        let access = LaunchAuthorization {
            current: Box::new(move || {
                let _authorized = authority.check()?;
                if !terminals.current(&route) {
                    return Err("Exercise host changed; review again".into());
                }
                Ok(())
            }),
            chat_available,
        };
        let result = handler(
            PhoneExerciseRequest {
                device_id,
                ssh,
                action,
                input,
            },
            access,
        )
        .await?;
        self.roster.lock().await.take();
        Ok(Some(result))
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
    let [
        Value::String(host),
        Value::String(action),
        input @ Value::Object(_),
    ] = request.args.as_slice()
    else {
        return Err("Invalid Joint Exercise request".into());
    };
    let (host, action, input) = (host.clone(), action.clone(), input.clone());
    if matches!(
        action.as_str(),
        "list" | "inspect" | "preview" | "cancelReview"
    ) {
        return terminals
            .exercise_action(host, action, input, authority, chats)
            .await;
    }
    if !matches!(
        action.as_str(),
        "archive"
            | "cancel"
            | "complete"
            | "create"
            | "launch"
            | "promote"
            | "reconcile"
            | "verify"
    ) {
        return Err("Unknown Joint Exercise action".into());
    }
    let (terminals, ledger, events, chats) = (
        Arc::clone(terminals),
        Arc::clone(ledger),
        events.clone(),
        chats.cloned(),
    );
    let device = authority.device_id.clone();
    let request = request.clone();
    tokio::spawn(async move {
        ledger
            .once(&device, &request, || async {
                let result = terminals
                    .exercise_action(host, action, input, authority, chats.as_ref())
                    .await;
                let _ = events.send(("state:updated".into(), Value::Null));
                result
            })
            .await
    })
    .await
    .map_err(|_| "Joint Exercise outcome could not be confirmed".to_owned())?
}
