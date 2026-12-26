//! Desktop attention inbox: the reducer's candidates, with acknowledgements
//! that survive restarts. Signals are identifiers and classifications only.

use leptos::prelude::*;
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) struct AttentionItem {
    #[serde(default)]
    pub id: Option<String>,
    pub session: String,
    pub signature: String,
    pub kind: String,
    pub detail: String,
    /// `confirmed` for exit codes and structured states, `inferred` for term
    /// output that merely looks like a prompt.
    pub confidence: String,
    pub at: String,
    #[serde(default)]
    pub acknowledged: bool,
    #[serde(default)]
    pub request_id: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub(super) struct Inbox {
    #[serde(default)]
    pub items: Vec<AttentionItem>,
    /// Reading the hook log or the acknowledgement store failed.
    #[serde(default)]
    pub error: bool,
}

pub(super) fn attention_panel(
    inbox: RwSignal<Inbox>,
    acknowledge: Callback<(String, String)>,
) -> impl IntoView {
    let unread =
        move || inbox.with(|inbox| inbox.items.iter().filter(|item| !item.acknowledged).count());
    view! {
        <section aria-labelledby="attention-heading">
            <h2 id="attention-heading">"Attention"</h2>
            <p role="status">{move || match unread() {
                0 => "Nothing needs attention.".to_owned(),
                1 => "1 session needs attention.".to_owned(),
                n => format!("{n} sessions need attention."),
            }}</p>
            <p role="alert" hidden=move || !inbox.with(|inbox| inbox.error)>
                "Could not read the session attention log."
            </p>
            <ul>
                {move || inbox.with(|inbox| inbox.items.iter().map(|item| {
                    let (session, signature) = (item.session.clone(), item.signature.clone());
                    let confidence = item.confidence.clone();
                    let detail = item.detail.clone();
                    let at = item.at.clone();
                    let kind = item.kind.clone();
                    let acknowledged = item.acknowledged;
                    // Inferred signals must never look as certain as an exit code.
                    let label = format!("{} · {kind} · {confidence} · {at}", item.session);
                    view! {
                        <li>
                            <small>{label}</small>
                            <p class="attention-detail">{detail}</p>
                            <button type="button" disabled=acknowledged
                                on:click=move |_| acknowledge.run((session.clone(), signature.clone()))>
                                {if acknowledged { "Acknowledged" } else { "Acknowledge" }}
                            </button>
                        </li>
                    }
                }).collect_view())}
            </ul>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_confirmations_and_defaults_missing_fields() {
        let inbox: Inbox = serde_json::from_str(
            r#"{"items":[{"session":"primary/tmux:hq-012345abcdef","signature":"hook:abc",
                "kind":"completed","detail":"Turn finished.","confidence":"confirmed",
                "at":"2026-01-01T00:00:00.000Z","requestId":"req-1"}]}"#,
        )
        .unwrap();
        assert_eq!(inbox.items.len(), 1);
        let item = &inbox.items[0];
        assert_eq!(item.kind, "completed");
        assert_eq!(item.request_id.as_deref(), Some("req-1"));
        assert!(!item.acknowledged, "acknowledged defaults to false");
        assert!(!inbox.error);
        // An empty object is a valid, empty inbox rather than a parse failure.
        assert_eq!(
            Inbox::default(),
            serde_json::from_str::<Inbox>("{}").unwrap()
        );
    }

    #[test]
    fn distinguishes_inferred_from_confirmed_items() {
        let inbox: Inbox = serde_json::from_str(
            r#"{"items":[
                {"session":"s","signature":"hook:a","kind":"input","detail":"d","confidence":"inferred","at":"t"},
                {"session":"s","signature":"api:rate_limit","kind":"failed","detail":"d","confidence":"confirmed","at":"t","acknowledged":true}
            ]}"#,
        )
        .unwrap();
        let unread = inbox.items.iter().filter(|item| !item.acknowledged).count();
        assert_eq!(unread, 1);
        assert_eq!(inbox.items[0].confidence, "inferred");
        assert_eq!(inbox.items[1].signature, "api:rate_limit");
    }
}
