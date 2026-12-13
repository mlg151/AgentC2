use js_sys::{Function, Promise};
use leptos::{html, prelude::*};
use serde::Deserialize;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{JsFuture, spawn_local};

use crate::history_search::matches;

#[derive(Deserialize)]
struct History {
    text: String,
    truncated: bool,
}

pub(super) fn history_dialog(load: Function) -> impl IntoView {
    let dialog = NodeRef::<html::Dialog>::new();
    let loading = RwSignal::new(false);
    let result = RwSignal::new(None::<Result<History, ()>>);
    let query = RwSignal::new(String::new());
    let index = RwSignal::new(0_usize);
    let found = Memo::new(move |_| {
        result.with(|value| match value {
            Some(Ok(history)) => query.with(|query| matches(&history.text, query)),
            _ => Vec::new(),
        })
    });
    let count = move || found.with(Vec::len);
    let move_match = move |backward| {
        let n = count();
        if n != 0 {
            index.update(|i| *i = (*i + if backward { n - 1 } else { 1 }) % n);
        }
    };
    let refresh = move || {
        let Some(dialog) = dialog.get_untracked() else {
            return;
        };
        if loading.get_untracked() {
            return;
        }
        result.set(None);
        index.set(0);
        let Ok(promise) = load.call0(&JsValue::UNDEFINED) else {
            result.set(Some(Err(())));
            return;
        };
        loading.set(true);
        spawn_local(async move {
            let reply = JsFuture::from(Promise::resolve(&promise))
                .await
                .ok()
                .and_then(|reply| serde_json::from_str(&reply.as_string()?).ok());
            if dialog.open() {
                result.set(Some(reply.ok_or(())));
            }
            loading.set(false);
        });
    };
    let reload = refresh.clone();
    let open = move |_| {
        let Some(dialog) = dialog.get_untracked() else {
            return;
        };
        if loading.get_untracked() || dialog.show_modal().is_err() {
            return;
        }
        query.set(String::new());
        refresh();
    };
    let mark = NodeRef::<html::Mark>::new();
    Effect::new(move |_| {
        // Also scroll when the markup is reused to show the next match.
        index.track();
        found.track();
        if let Some(mark) = mark.get() {
            request_animation_frame(move || mark.scroll_into_view());
        }
    });
    view! {
        <button type="button" disabled=move || loading.get() on:click=open>"Terminal history"</button>
        <dialog id="terminal-history" aria-labelledby="terminal-history-heading" node_ref=dialog
            on:close=move |_| { result.set(None); query.set(String::new()); }>
            <h2 id="terminal-history-heading">"Terminal history"</h2>
            <form method="dialog"><button type="submit" autofocus>"Close history"</button></form>
            <div class="history-actions">
                <input type="search" aria-label="Find in history" placeholder="Find text…"
                    maxlength="512" prop:value=move || query.get()
                    on:input=move |event| { index.set(0); query.set(event_target_value(&event)); }
                    on:keydown=move |event| {
                        if event.key() == "Enter" { event.prevent_default(); move_match(event.shift_key()); }
                    } />
                <button type="button" disabled=move || count() == 0 on:click=move |_| move_match(true)>"Previous"</button>
                <button type="button" disabled=move || count() == 0 on:click=move |_| move_match(false)>"Next"</button>
                <button type="button" disabled=move || loading.get() on:click=move |_| reload()>"Reload"</button>
            </div>
            <p role="status">{move || {
                if !result.with(|value| matches!(value, Some(Ok(_)))) || query.with(String::is_empty) { return String::new(); }
                let n = count();
                if n == 0 { return "No matches".into(); }
                format!("{} of {n} matches", index.get() + 1)
            }}</p>
            {move || result.with(|value| match value {
                None => view! { <p role="status">"Reading retained tmux history…"</p> }.into_any(),
                Some(Err(())) => view! { <p role="alert">"Could not read history for the selected terminal."</p> }.into_any(),
                Some(Ok(history)) if history.text.is_empty() => view! { <p>"No retained terminal output."</p> }.into_any(),
                Some(Ok(history)) => {
                    let text = &history.text;
                    let selected = found.with(|items| items.get(index.get()).cloned());
                    let content = match selected {
                        Some(range) => {
                            let start = text.ceil_char_boundary(range.start.saturating_sub(3000));
                            let end = text.floor_char_boundary((range.end + 3000).min(text.len()));
                            view! { {text[start..range.start].to_owned()}
                                <mark node_ref=mark>{text[range.clone()].to_owned()}</mark>
                                {text[range.end..end].to_owned()} }.into_any()
                        }
                        None => text.clone().into_any(),
                    };
                    view! {
                        {history.truncated.then(|| view! { <p>"Showing the retained tail; older text was omitted."</p> })}
                        <pre tabindex="0" aria-label="Retained terminal output">{content}</pre>
                    }.into_any()
                }
            })}
        </dialog>
    }
}
