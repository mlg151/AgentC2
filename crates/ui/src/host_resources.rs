use js_sys::{Function, Promise};
use leptos::{html, prelude::*};
use serde::Deserialize;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{JsFuture, spawn_local};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Resources {
    cpu_percent: Option<f64>,
    memory_total: u64,
    memory_used: u64,
    root_total: u64,
    root_free: u64,
}

pub(super) fn resources_dialog(load: Function) -> impl IntoView {
    let dialog = NodeRef::<html::Dialog>::new();
    let loading = RwSignal::new(false);
    let result = RwSignal::new(None::<Result<Option<Resources>, ()>>);
    let refresh = move || {
        if loading.get_untracked() {
            return;
        }
        result.set(None);
        let Ok(promise) = load.call0(&JsValue::UNDEFINED) else {
            result.set(Some(Err(())));
            return;
        };
        loading.set(true);
        spawn_local(async move {
            let sample = JsFuture::from(Promise::resolve(&promise))
                .await
                .ok()
                .and_then(|value| serde_json::from_str(&value.as_string()?).ok());
            result.set(Some(sample.ok_or(())));
            loading.set(false);
        });
    };
    let reload = refresh.clone();
    let open = move |_| {
        if !loading.get_untracked()
            && dialog
                .get_untracked()
                .is_some_and(|element| element.show_modal().is_ok())
        {
            refresh();
        }
    };
    let gib = |bytes| bytes as f64 / (1024.0_f64.powi(3));
    view! {
        <button type="button" disabled=move || loading.get() on:click=open>"Local resources"</button>
        <dialog id="local-resources" aria-labelledby="local-resources-heading" node_ref=dialog>
            <h2 id="local-resources-heading">"Local host resources"</h2>
            <p>"This computer only, not the selected terminal host."</p>
            <form method="dialog"><button type="submit" autofocus>"Close resources"</button></form>
            <button type="button" disabled=move || loading.get() on:click=move |_| reload()>"Refresh resources"</button>
            <div role="status">{move || result.with(|sample| match sample {
                None => view! { <p>"Reading local resources…"</p> }.into_any(),
                Some(Ok(None)) => view! { <p>"Local sampling is available on Linux only."</p> }.into_any(),
                Some(Err(())) => view! { <p>"Could not read local resources."</p> }.into_any(),
                Some(Ok(Some(sample))) => view! {
                    <p>{sample.cpu_percent.map_or_else(|| "Waiting for another CPU sample".into(), |cpu| format!("CPU usage: {cpu:.0}%"))}</p>
                    <p>{format!("Memory used: {:.1} / {:.1} GiB", gib(sample.memory_used), gib(sample.memory_total))}</p>
                    <p>{format!("Root filesystem free: {:.1} / {:.1} GiB", gib(sample.root_free), gib(sample.root_total))}</p>
                }.into_any(),
            })}</div>
        </dialog>
    }
}
