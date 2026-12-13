use js_sys::{Function, Promise};
use leptos::{html, prelude::*};
use serde::Deserialize;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::{JsFuture, spawn_local};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct ChatSnapshot {
    sessions: Vec<ChatSession>,
    next_offset: Option<i64>,
    previous_offset: Option<i64>,
    offset: i64,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ChatSession {
    id: String,
    title: String,
    provider: String,
    state: String,
    #[serde(default)]
    managed_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    events: Vec<Event>,
    cursor: i64,
    has_more: bool,
    truncated: bool,
}

#[derive(Deserialize)]
struct Event {
    label: String,
    sequence: i64,
    text: Option<String>,
}

#[derive(Default)]
struct Reader {
    active: Option<Transcript>,
    loading: bool,
    failed: bool,
}

/// Rename precheck for one session: the deployed answer once it arrives and
/// the session it belongs to. Nothing is written.
#[derive(Default)]
struct Rename {
    outcome: Option<Result<String, String>>,
    checked: Option<String>,
}

struct Transcript {
    id: String,
    managed: String,
    title: String,
    // Page starts are opaque v1 cursors; byte limits and pruning make subtraction incorrect.
    cursors: Vec<i64>,
    page: Page,
}
fn load(
    state: RwSignal<Reader>,
    fetch: &Function,
    id: String,
    managed: String,
    title: String,
    cursors: Vec<i64>,
) {
    if state.with_untracked(|reader| reader.loading) {
        return;
    }
    state.update(|reader| {
        reader.loading = true;
        reader.failed = false;
    });
    let reply = fetch.call2(
        &JsValue::UNDEFINED,
        &JsValue::from_str(&id),
        &JsValue::from_f64(cursors.last().copied().unwrap_or(0) as f64),
    );
    spawn_local(async move {
        let result = if let Ok(reply) = reply {
            JsFuture::from(Promise::resolve(&reply))
                .await
                .ok()
                .and_then(|reply| serde_json::from_str(&reply.as_string()?).ok())
        } else {
            None
        };
        state.update(|reader| {
            reader.loading = false;
            if let Some(page) = result {
                reader.active = Some(Transcript {
                    id,
                    managed,
                    title,
                    cursors,
                    page,
                });
            } else {
                reader.failed = true;
            }
        });
    });
}

const UNKNOWN: &str = "Could not check that rename.";

/// Ask the native process whether the deployed worker would accept this title.
/// Nothing is written; the worker still owns the rename.
fn plan_rename(
    proposed: RwSignal<String>,
    answer: RwSignal<Rename>,
    plan: Function,
    id: String,
    managed: String,
) -> Callback<()> {
    Callback::new(move |()| {
        let title = proposed.get_untracked().trim().to_string();
        if title.is_empty() {
            return;
        }
        let (checked, reply) = (
            id.clone(),
            plan.call3(
                &JsValue::UNDEFINED,
                &JsValue::from_str(&id),
                &JsValue::from_str(&managed),
                &JsValue::from_str(&title),
            ),
        );
        spawn_local(async move {
            let outcome = match reply {
                Ok(reply) => match JsFuture::from(Promise::resolve(&reply)).await {
                    Ok(reply) => Ok(reply.as_string().unwrap_or_default()),
                    Err(reason) => Err(reason.as_string().unwrap_or_else(|| UNKNOWN.into())),
                },
                Err(_) => Err(UNKNOWN.into()),
            };
            answer.set(Rename {
                outcome: Some(outcome),
                checked: Some(checked),
            });
        });
    })
}

pub(super) fn chat_panel(
    chat: ChatSnapshot,
    fetch: Function,
    fetch_listing: Function,
    plan: Function,
) -> impl IntoView {
    let state = RwSignal::new(Reader::default());
    let chat = RwSignal::new(chat);
    let paging = RwSignal::new(false);
    let page_failed = RwSignal::new(false);
    let busy = move || paging.get() || state.with(|reader| reader.loading);
    let navigate = Callback::new(move |offset: i64| {
        if paging.get_untracked() || state.with_untracked(|reader| reader.loading) {
            return;
        }
        paging.set(true);
        page_failed.set(false);
        let reply = fetch_listing.call1(&JsValue::UNDEFINED, &JsValue::from_f64(offset as f64));
        spawn_local(async move {
            let page = if let Ok(reply) = reply {
                JsFuture::from(Promise::resolve(&reply))
                    .await
                    .ok()
                    .and_then(|reply| {
                        serde_json::from_str::<ChatSnapshot>(&reply.as_string()?).ok()
                    })
            } else {
                None
            };
            if let Some(page) = page {
                chat.set(page);
            } else {
                page_failed.set(true);
            }
            paging.set(false);
        });
    });
    let proposed = RwSignal::new(String::new());
    let input = NodeRef::<html::Input>::new();
    let answer = RwSignal::new(Rename::default());
    // Opening another transcript must not carry an answer across sessions. Track
    // only the active id: reading `answer` here would make this effect re-run on
    // its own write and discard the answer the worker just produced.
    let active_id =
        Memo::new(move |_| state.with(|reader| reader.active.as_ref().map(|open| open.id.clone())));
    Effect::new(move |_| {
        let current = active_id.get();
        if let Some(current) = current {
            let stale = answer.with_untracked(|answer| {
                answer
                    .checked
                    .as_ref()
                    .is_some_and(|checked| checked != &current)
            });
            if stale {
                proposed.set(String::new());
                answer.set(Rename::default());
            }
        }
    });
    let list_history = fetch.clone();
    view! {
        <section aria-labelledby="chat-heading">
            <h2 id="chat-heading">"Offline chat sessions"</h2>
            <p>"Saved states from a read-only backup."</p>
            // Rendered at the component root: inside the transcript's reactive
            // subtree the answer is written but that subtree is rebuilt without it.
            {move || answer.with(|answer| answer.outcome.as_ref().map(|outcome| match outcome {
                Ok(title) => view! { <p role="status">{format!("Worker would store: {title}")}</p> }.into_any(),
                Err(reason) => view! { <p role="alert">{reason.clone()}</p> }.into_any(),
            }))}
            <p role="status" hidden=move || !paging.get()>"Reading saved chat sessions…"</p>
            <p role="alert" hidden=move || !page_failed.get()>"Could not read that page of saved chat sessions."</p>
            {move || chat.with(|page| {
                let (previous, next) = (page.previous_offset, page.next_offset);
                let start = page.offset + 1;
                let sessions = page.sessions.iter().map(|session| {
                    let id = session.id.clone();
                    let managed = session.managed_name.clone().unwrap_or_default();
                    let title = if session.title.is_empty() { id.clone() } else { session.title.clone() };
                    let label = title.clone();
                    let fetch = list_history.clone();
                    view! {
                        <li>
                            <button type="button" disabled=busy on:click=move |_| load(state, &fetch, id.clone(), managed.clone(), title.clone(), vec![0])>{label}</button>
                            <small>{format!("{} · {}", session.provider, session.state)}</small>
                        </li>
                    }
                }).collect_view();
                view! {
                    {(previous.is_some() || next.is_some()).then(|| view! {
                        <p role="status">{format!("Sessions {start}–{}", start + page.sessions.len() as i64 - 1)}</p>
                        <button type="button" disabled=move || busy() || previous.is_none()
                            on:click=move |_| { if let Some(offset) = previous { navigate.run(offset); } }>"Previous sessions"</button>
                        <button type="button" disabled=move || busy() || next.is_none()
                            on:click=move |_| { if let Some(offset) = next { navigate.run(offset); } }>"Next sessions"</button>
                    })}
                    {page.sessions.is_empty().then(|| view! { <p>"No chat sessions in the backup."</p> })}
                    <ul>{sessions}</ul>
                }
            })}
            <p role="status" hidden=move || !state.with(|reader| reader.loading)>"Reading saved transcript…"</p>
            <p role="alert" hidden=move || !state.with(|reader| reader.failed)>"Could not read saved transcript."</p>
            {move || state.with(|reader| reader.active.as_ref().map(|Transcript { id, managed, title, cursors, page }| {
                let events = page.events.iter().map(|event| {
                    let label = format!("#{} {}", event.sequence, event.label);
                    let text = event.text.clone().filter(|text| !text.is_empty());
                    view! { <li><small>{label}</small>{text.map(|text| view! { <p class="chat-event-text">{text}</p> })}</li> }
                }).collect_view();
                let (id, managed, title, after) =
                    (id.clone(), managed.clone(), title.clone(), page.cursor);
                let (fetch, cursors) = (fetch.clone(), cursors.clone());
                // Only a session the deployed worker still owns can be renamed.
                let check = plan_rename(proposed, answer, plan.clone(), id.clone(), managed.clone());
                let renamed = RwSignal::new(!managed.is_empty());
                let previous = cursors.len() > 1;
                let has_more = page.has_more;
                let heading = format!("Transcript: {title}");
                let page_number = cursors.len();
                let navigate = move |forward: bool| {
                    if paging.get_untracked() { return; }
                    let mut cursors = cursors.clone();
                    if forward { cursors.push(after); } else { cursors.pop(); }
                    load(state, &fetch, id.clone(), managed.clone(), title.clone(), cursors);
                };
                let next = navigate.clone();
                view! {
                    <section aria-label="Saved transcript">
                        <h3>{heading}</h3>
                        {(previous || has_more).then(|| view! {
                            <p role="status">{format!("Transcript page {page_number}")}</p>
                            <button type="button" disabled=move || busy() || !previous on:click=move |_| navigate(false)>"Previous transcript page"</button>
                            <button type="button" disabled=move || busy() || !has_more on:click=move |_| next(true)>"Next transcript page"</button>
                        })}
                        {page.truncated.then(|| view! { <p>"Earlier history was pruned."</p> })}
                        {page.events.is_empty().then(|| view! { <p>"No retained events on this page."</p> })}

                        <ul>{events}</ul>
                        {move || renamed.get().then(|| {
                            // Submit through a form, the pattern the rest of the
                            // preview uses, so Enter and the button agree.
                            view! {
                                <form on:submit=move |event| {
                                    event.prevent_default();
                                    proposed.set(input.get_untracked().map(|field| field.value()).unwrap_or_default());
                                    check.run(());
                                }>
                                    <label>"Check a new title"<input type="text" maxlength="100"
                                        node_ref=input /></label>
                                    <button type="button" on:click=move |_| {
                                        proposed.set(input.get_untracked().map(|field| field.value()).unwrap_or_default());
                                        check.run(());
                                    }>"Check rename"</button>
                                </form>
                                <p>"This only checks the deployed rename rules; it never writes the backup."</p>
                            }
                        })}
                    </section>
                }
            }))}
        </section>
    }
}
