use js_sys::{Function, Promise};
use leptos::prelude::*;
use wasm_bindgen::{JsCast, JsValue, closure::Closure};
use wasm_bindgen_futures::{JsFuture, spawn_local};

/// Embedded development preview state. The JS terminal owns the native
/// name/attachment pair; this component only receives its mapping function.
#[derive(Clone, Copy)]
pub(super) struct PreviewPane {
    api: RwSignal<Option<Function>, LocalStorage>,
    open: RwSignal<bool>,
    url: RwSignal<String>,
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
            this.src.set(String::new());
            this.invalidate();
        })
    }

    fn invalidate(&self) {
        self.generation.update(|generation| *generation = generation.wrapping_add(1));
        self.busy.set(false);
    }

    fn toggle(&self) {
        self.open.update(|open| *open = !*open);
        self.invalidate();
    }

    fn current(&self, request: u64) -> bool {
        self.generation.get_untracked() == request
            && self.open.get_untracked()
            && self.api.get_untracked().is_some()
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
        // A new load supersedes the previous one. The generation check, not
        // render state, decides which settlement may update the iframe.
        let request = self.generation.get_untracked().wrapping_add(1);
        self.generation.set(request);
        self.busy.set(true);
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
            match JsFuture::from(Promise::resolve(&reply)).await {
                Ok(value) if this.current(request) => {
                    if let Some(mapped) = value.as_string() {
                        this.src.set(mapped);
                        this.reload.update(|reload| *reload = reload.wrapping_add(1));
                    }
                }
                Ok(_) => {}
                Err(error) if this.current(request) => this.error.set(js_error(error)),
                Err(_) => {}
            }
            if this.generation.get_untracked() == request && this.busy.get_untracked() {
                this.busy.set(false);
            }
        });
    }

    pub(super) fn view(self) -> impl IntoView {
        let this = self;
        view! {
            <section class="dev-preview" aria-label="Development preview" aria-busy=move || this.busy.get().to_string()>
                <button type="button" aria-pressed=move || this.open.get().to_string()
                    on:click=move |_| this.toggle()>
                    {move || if this.open.get() { "Hide preview" } else { "Preview" }}
                </button>
                {move || this.open.get().then(|| {
                    let this = this;
                    view! {
                        <form class="dev-preview-controls" on:submit=move |event| {
                            event.prevent_default();
                            this.load();
                        }>
                            <label>"Preview URL"
                                <input aria-label="Preview URL" type="url" placeholder="http://localhost:3000"
                                    prop:value=move || this.url.get()
                                    on:input=move |event| this.url.set(event_target_value(&event)) />
                            </label>
                            <button type="submit" disabled=move || this.url.get().is_empty() || this.api.get_untracked().is_none()>"Load"</button>
                            <button type="button" disabled=move || this.src.get().is_empty()
                                on:click=move |_| this.load()>"Reload"</button>
                        </form>
                        <p role="alert">{move || this.error.get()}</p>
                        {move || {
                            let src = this.src.get();
                            if src.is_empty() {
                                view! { <div class="dev-preview-placeholder">"Choose a development URL and load it."</div> }.into_any()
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
                    }
                })}
            </section>
        }
    }
}

fn js_error(error: JsValue) -> String {
    error.as_string().unwrap_or_else(|| format!("{error:?}"))
}
