use js_sys::{Function, Promise};
use leptos::prelude::*;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::{JsFuture, spawn_local};

/// A per-terminal embedded preview. The terminal snapshot supplies the native
/// mapping callback; this component never opens a browser or a second webview.
#[derive(Clone, Copy)]
pub(super) struct PreviewPane {
    api: RwSignal<Option<Function>, LocalStorage>,
    open: RwSignal<bool>,
    url: RwSignal<String>,
    port: RwSignal<String>,
    urls: RwSignal<Vec<String>>,
    src: RwSignal<String>,
    reload: RwSignal<u64>,
    busy: RwSignal<bool>,
    generation: RwSignal<u64>,
    error: RwSignal<String>,
}

impl PreviewPane {
    pub(super) fn new(api: RwSignal<Option<Function>, LocalStorage>) -> Self {
        Self {
            api,
            open: RwSignal::new(false),
            url: RwSignal::new(String::new()),
            port: RwSignal::new(String::from("3000")),
            urls: RwSignal::new(Vec::new()),
            src: RwSignal::new(String::new()),
            reload: RwSignal::new(0),
            busy: RwSignal::new(false),
            generation: RwSignal::new(0),
            error: RwSignal::new(String::new()),
        }
    }

    pub(super) fn callback(&self) -> Closure<dyn FnMut(JsValue)> {
        let this = *self;
        Closure::new(move |value: JsValue| {
            this.api.set(value.dyn_into::<Function>().ok());
            this.invalidate();
        })
    }

    pub(super) fn urls_callback(&self) -> Closure<dyn FnMut(String)> {
        let this = *self;
        Closure::new(move |value: String| {
            if let Ok(urls) = serde_json::from_str::<Vec<String>>(&value) {
                this.urls.set(urls);
            }
        })
    }

    pub(super) fn is_open(&self) -> bool {
        self.open.get()
    }

    pub(super) fn detach(&self) {
        self.api.set(None);
        self.urls.set(Vec::new());
        self.invalidate();
    }

    pub(super) fn reset(&self) {
        self.open.set(false);
        self.url.set(String::new());
        self.port.set(String::from("3000"));
        self.detach();
    }

    fn invalidate(&self) {
        self.generation
            .update(|generation| *generation = generation.wrapping_add(1));
        self.busy.set(false);
        self.src.set(String::new());
        self.error.set(String::new());
    }

    fn toggle(&self) {
        self.open.update(|open| *open = !*open);
        self.invalidate();
    }

    fn current(&self, request: u64, raw: &str) -> bool {
        self.generation.get_untracked() == request
            && self.open.get_untracked()
            && self.api.get_untracked().is_some()
            && self.url.get_untracked() == raw
    }

    fn edit_url(&self, value: String) {
        self.url.set(value.clone());
        if let Some(port) = port_from_url(&value) {
            self.port.set(port);
        }
        self.invalidate();
    }

    fn edit_port(&self, value: String) {
        self.port.set(value.clone());
        self.url.set(if value.is_empty() {
            String::new()
        } else {
            format!("http://localhost:{value}")
        });
        self.invalidate();
    }

    fn select(&self, url: String) {
        self.url.set(url.clone());
        self.port.set(port_from_url(&url).unwrap_or_default());
        self.load();
    }

    fn load(&self) {
        if !self.open.get_untracked() {
            return;
        }
        let Some(api) = self.api.get_untracked() else {
            return;
        };
        let raw = self.url.get_untracked();
        if raw.is_empty() {
            return;
        }
        // The native command performs the authoritative DevUrl validation;
        // this check keeps malformed input out of the iframe and IPC path.
        if port_from_url(&raw).is_none() {
            self.invalidate();
            self.error.set(String::from(
                "Use an HTTP(S) loopback URL with an explicit port from 1 to 65535.",
            ));
            return;
        }
        // Every load, edit, toggle, and attachment change invalidates the
        // previous request. A late promise can never recreate an old iframe.
        let request = self.generation.get_untracked().wrapping_add(1);
        self.generation.set(request);
        self.busy.set(true);
        self.src.set(String::new());
        self.error.set(String::new());
        let reply = match api.call1(&JsValue::UNDEFINED, &JsValue::from_str(&raw)) {
            Ok(reply) => reply,
            Err(error) => {
                self.error.set(js_error(error));
                self.busy.set(false);
                return;
            }
        };
        let this = *self;
        spawn_local(async move {
            let result = JsFuture::from(Promise::resolve(&reply)).await;
            if this.current(request, &raw) {
                match result {
                    Ok(value) => match value.as_string() {
                        Some(mapped) if port_from_url(&mapped).is_some() => {
                            this.src.set(mapped);
                            this.reload
                                .update(|reload| *reload = reload.wrapping_add(1));
                        }
                        Some(_) => this.error.set(String::from(
                            "The native preview returned an invalid development URL.",
                        )),
                        None => this
                            .error
                            .set(String::from("The native preview returned no URL.")),
                    },
                    Err(error) => this.error.set(js_error(error)),
                }
            }
            if this.generation.get_untracked() == request && this.busy.get_untracked() {
                this.busy.set(false);
            }
        });
    }

    pub(super) fn toggle_button(self) -> impl IntoView {
        view! {
            <button type="button" aria-pressed=move || self.open.get().to_string()
                disabled=move || self.api.get().is_none() && !self.open.get()
                on:click=move |_| self.toggle()>
                {move || if self.open.get() { "Hide preview" } else { "Preview" }}
            </button>
        }
    }

    pub(super) fn view(self) -> impl IntoView {
        view! {
            {move || self.open.get().then(|| {
                let this = self;
                view! {
                    <section class="dev-preview" aria-label="Development preview"
                        aria-busy=move || this.busy.get().to_string()>
                        <div class="dev-preview-heading">
                            <strong>"Live preview"</strong>
                            <span>"Forwarded from this session"</span>
                        </div>
                        <form class="dev-preview-controls" on:submit=move |event| {
                            event.prevent_default();
                            this.load();
                        }>
                            <label>"Port"
                                <input aria-label="Remote development port" type="number" min="1" max="65535"
                                    prop:value=move || this.port.get()
                                    on:input=move |event| this.edit_port(event_target_value(&event)) />
                            </label>
                            <label>"Preview URL"
                                <input aria-label="Preview URL" type="url" placeholder="http://localhost:3000"
                                    prop:value=move || this.url.get()
                                    on:input=move |event| this.edit_url(event_target_value(&event)) />
                            </label>
                            <button type="submit" disabled=move || this.url.get().is_empty() || this.api.get().is_none()>"Load"</button>
                            <button type="button" aria-label="Reload preview" disabled=move || this.src.get().is_empty() || this.api.get().is_none()
                                on:click=move |_| this.load()>"Reload"</button>
                        </form>
                        <div class="dev-preview-detected" aria-label="Detected development URLs">
                            {move || {
                                let urls = this.urls.get();
                                if urls.is_empty() {
                                    return view! { <p class="dev-preview-empty">"No development URLs detected. Enter a remote loopback port or URL."</p> }.into_any();
                                }
                                urls.into_iter().map(|url| {
                                    view! {
                                        <button type="button" on:click=move |_| this.select(url.clone())>{url.clone()}</button>
                                    }
                                }).collect_view().into_any()
                            }}
                        </div>
                        <p role="alert">{move || this.error.get()}</p>
                        {move || {
                            let src = this.src.get();
                            if src.is_empty() {
                                view! { <div class="dev-preview-placeholder">"Choose a detected URL or load a remote development port."</div> }.into_any()
                            } else {
                                view! {
                                    <For
                                        each=move || [(this.reload.get(), src.clone())]
                                        key=|(reload, _)| *reload
                                        children=move |(_, src)| view! {
                                            <iframe src=src title="Remote development preview"
                                                sandbox="allow-scripts allow-forms allow-popups" referrerpolicy="no-referrer"></iframe>
                                        }
                                    />
                                }.into_any()
                            }
                        }}
                    </section>
                }
            })}
        }
    }
}

/// Extract only the explicit loopback port used by the URL and port controls.
/// The native `DevUrl` parser remains the security boundary for the actual IPC.
fn port_from_url(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.len() > 2048
        || raw
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || ch == '\\')
    {
        return None;
    }
    let (scheme, rest) = raw.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (host, port) = rest[..end].rsplit_once(':')?;
    if !matches!(
        host.to_ascii_lowercase().as_str(),
        "localhost" | "127.0.0.1" | "[::1]"
    ) || port.is_empty()
        || port.len() > 5
        || !port.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    port.parse::<u16>().ok().filter(|port| *port > 0)?;
    Some(port.to_owned())
}

fn js_error(error: JsValue) -> String {
    error.as_string().unwrap_or_else(|| format!("{error:?}"))
}
