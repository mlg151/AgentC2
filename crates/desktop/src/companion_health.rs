//! Explicitly shared local measurements; never derive telemetry from an SSH target.
use std::time::Duration;

use agentc2_host::health::LocalSampler;
use serde_json::{Value, json};
use tauri::async_runtime;
use tokio::{
    sync::watch,
    time::{MissedTickBehavior, interval},
};

pub(super) fn subscribe(host_id: String) -> watch::Receiver<Vec<Value>> {
    let (sender, receiver) = watch::channel(Vec::new());
    async_runtime::spawn(async move {
        let mut ticks = interval(Duration::from_secs(5));
        ticks.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut sampler = LocalSampler::default();
        loop {
            tokio::select! {
                biased;
                _ = sender.closed() => break,
                _ = ticks.tick() => (),
            }
            let sample = async_runtime::spawn_blocking(move || (sampler.sample(), sampler)).await;
            let resources = match sample {
                Ok((result, returned)) => {
                    sampler = returned;
                    result.ok()
                }
                Err(_) => {
                    sampler = LocalSampler::default();
                    None
                }
            };
            let reading = match resources {
                Some(resources) => {
                    json!({"hostId":host_id,"name":"Local preview host","connected":true,
                    "cpuPercent":resources["cpuPercent"],"memoryTotal":resources["memoryTotal"],
                    "memoryUsed":resources["memoryUsed"],"sampledAt":resources["sampledAt"],
                    "disks":[{"path":"/","total":resources["rootTotal"],"free":resources["rootFree"],"used":resources["rootUsed"]}]})
                }
                None => {
                    json!({"hostId":host_id,"name":"Local preview host","connected":false,"error":"Local resource sample unavailable"})
                }
            };
            if sender.send(vec![reading]).is_err() {
                break;
            }
        }
    });
    receiver
}
