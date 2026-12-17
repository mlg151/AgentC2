//! Pure logic for the live chat panel: reducing the v1 journal into display
//! items, gating structured chat on the worker's capability verdict, and
//! building the v1 commands the panel submits. No wasm, no leptos — the host
//! test suite includes this file directly, the way `tests/commands.rs` does.

use pulldown_cmark::{CowStr, Event, Parser, Tag, TagEnd, html};
use serde_json::{Value, json};
#[cfg(target_arch = "wasm32")]
use wasm_bindgen::{JsCast, JsValue};

/// Structured chat is offered only when the worker reports the provider as
/// supported; every other verdict falls back to the terminal flow, exactly as
/// the deployed launch gate does.
pub fn structured_chat_supported(report: &Value) -> bool {
    report["status"].as_str() == Some("supported")
}

/// The one line the fallback shows when structured chat is unavailable.
pub const TERMINAL_FALLBACK: &str =
    "Structured chat is unavailable for this session. Open it from Terminal.";

/// The deployed `chatLink()` policy: only an absolute `http:`/`https:`
/// destination survives as a link; every other destination (relative,
/// `javascript:`, `data:`, …) renders as plain text.
fn link_allowed(dest: &str) -> bool {
    let Some((scheme, rest)) = dest.trim().split_once(':') else {
        return false;
    };
    let scheme = scheme.to_ascii_lowercase();
    (scheme == "http" || scheme == "https") && !rest.trim().is_empty()
}

/// Render one message's Markdown the way the deployed ChatView does: raw HTML
/// never reaches the DOM (`skipHtml`), links keep their anchor only for
/// absolute `http(s)` destinations, and images become inert `[Image: …]`
/// references instead of remote requests. The result is safe to insert with
/// `inner_html`.
pub fn markdown_html(text: &str) -> String {
    let mut kept: Vec<Event> = Vec::new();
    // A disallowed link loses its anchor but keeps its children as plain
    // text; the counter drops exactly the matching `End(Link)` events.
    let mut dropped_links = 0usize;
    // Set while an image's alt text is pending: the deployed image component
    // renders `[Image: {alt || 'attachment'}]` as inert text.
    let mut image_alt = false;
    for event in Parser::new(text) {
        match event {
            // `skipHtml`: block HTML, inline HTML, and footnote references
            // never reach the DOM.
            Event::Html(_) | Event::InlineHtml(_) | Event::FootnoteReference(_) => {}
            Event::Start(Tag::HtmlBlock) | Event::End(TagEnd::HtmlBlock) => {}
            Event::Start(Tag::Image { .. }) => {
                kept.push(Event::Text(CowStr::from("[Image: ")));
                image_alt = true;
            }
            Event::End(TagEnd::Image) => {
                if image_alt {
                    kept.push(Event::Text(CowStr::from("attachment")));
                }
                kept.push(Event::Text(CowStr::from("]")));
                image_alt = false;
            }
            Event::Text(alt) if image_alt => {
                if alt.is_empty() {
                    // No alt text arrived: the `End` substitutes the default.
                } else {
                    kept.push(Event::Text(alt));
                    image_alt = false;
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) if !link_allowed(&dest_url) => {
                dropped_links += 1;
            }
            Event::End(TagEnd::Link) if dropped_links > 0 => dropped_links -= 1,
            other => kept.push(other),
        }
    }
    let mut out = String::new();
    html::push_html(&mut out, kept.into_iter());
    out
}

/// One display item reduced from the journal. The deployed ChatView reduces
/// events into message/tool items the same way; the status lines keep the
/// lifecycle events visible without pretending to render provider internals.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Message {
        role: String,
        text: String,
    },
    Tool {
        name: String,
        phase: ToolPhase,
        detail: String,
    },
    Status {
        text: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPhase {
    Started,
    Completed,
    Failed,
}

impl Item {
    pub fn label(&self) -> String {
        match self {
            Self::Message { role, .. } if role == "user" => "You".to_owned(),
            Self::Message { .. } => "Agent".to_owned(),
            Self::Tool { name, phase, .. } => match phase {
                ToolPhase::Started => format!("{name} — running"),
                ToolPhase::Completed => format!("{name} — done"),
                ToolPhase::Failed => format!("{name} — failed"),
            },
            Self::Status { text } => text.clone(),
        }
    }
}

/// Reduce one ordered run of events into display items. `message.delta`
/// streams into the open message; the lifecycle types that carry no display
/// value (`usage.updated`, `provider.event`) are skipped, as the deployed
/// view does not render them as transcript lines.
pub fn reduce(events: &[Value]) -> Vec<Item> {
    let mut items: Vec<Item> = Vec::new();
    for event in events {
        let data = &event["data"];
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        match event["type"].as_str().unwrap_or_default() {
            "message.completed" => {
                let role = text(&data["role"]);
                let text = text(&data["text"]);
                // The completed message is the final form of a streamed one:
                // it replaces the open message of the same role instead of
                // duplicating it, exactly as the deployed timeline does.
                match items.last_mut() {
                    Some(Item::Message {
                        role: open,
                        text: open_text,
                    }) if open == &role => *open_text = text,
                    _ => items.push(Item::Message { role, text }),
                }
            }
            "message.delta" => {
                let delta = text(&data["text"]);
                let role = text(&data["role"]);
                // A delta streams into the open message only while the roles
                // match; a role change starts a new one, as the deployed
                // timeline reducer does.
                match items.last_mut() {
                    Some(Item::Message {
                        role: open,
                        text: open_text,
                    }) if open == &role => open_text.push_str(&delta),
                    _ => items.push(Item::Message { role, text: delta }),
                }
            }
            "tool.started" => items.push(Item::Tool {
                name: text(&data["name"]),
                phase: ToolPhase::Started,
                detail: text(&data["input"]),
            }),
            "tool.completed" => items.push(Item::Tool {
                name: text(&data["name"]),
                phase: if data["isError"] == Value::Bool(true) {
                    ToolPhase::Failed
                } else {
                    ToolPhase::Completed
                },
                detail: text(&data["output"]),
            }),
            "approval.requested" => items.push(Item::Status {
                text: "An action needs your approval".to_owned(),
            }),
            "question.requested" => items.push(Item::Status {
                text: "The agent has a question".to_owned(),
            }),
            "request.resolved" => items.push(Item::Status {
                text: "A pending request was resolved".to_owned(),
            }),
            "turn.completed" => items.push(Item::Status {
                text: "Turn completed".to_owned(),
            }),
            "session.updated" => items.push(Item::Status {
                text: format!("Session state: {}", text(&data["state"])),
            }),
            "error" => items.push(Item::Status {
                text: format!("Error: {}", text(&data["message"])),
            }),
            // `usage.updated` and `provider.event` carry no transcript line.
            _ => {}
        }
    }
    items
}

/// A fresh v4 command ID. The gateway validates the UUID shape before
/// dispatch, so every action carries a protocol-shaped ID from birth.
pub fn new_command_id() -> String {
    let mut bytes = [0u8; 16];
    #[cfg(target_arch = "wasm32")]
    {
        let array = js_sys::Uint8Array::new_with_length(16);
        let key = |name: &str| JsValue::from_str(name);
        let crypto = js_sys::Reflect::get(&js_sys::global(), &key("crypto"))
            .ok()
            .and_then(|value| value.dyn_into::<js_sys::Object>().ok());
        let get_random = crypto.and_then(|crypto| {
            js_sys::Reflect::get(&crypto, &key("getRandomValues"))
                .ok()
                .and_then(|value| value.dyn_into::<js_sys::Function>().ok())
        });
        if let Some(get_random) = get_random
            && get_random.call1(&JsValue::UNDEFINED, &array).is_ok()
        {
            array.copy_to(&mut bytes);
        }
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if let Ok(mut source) = std::fs::File::open("/dev/urandom")
            && std::io::Read::read_exact(&mut source, &mut bytes).is_ok()
        {}
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut text = String::with_capacity(36);
    for (index, byte) in bytes.iter().enumerate() {
        if matches!(index, 4 | 6 | 8 | 10) {
            text.push('-');
        }
        text.push_str(&format!("{byte:02x}"));
    }
    text
}

fn command(command_id: &str, operation: &str, session_id: &str, payload: Value) -> Value {
    let command = json!({
        "protocolVersion": 1,
        "commandId": command_id,
        "operation": operation,
        "sessionId": session_id,
        "payload": payload,
    });
    command
}

/// One free-text turn, the deployed `send` shape.
pub fn send_command(command_id: &str, session_id: &str, text: &str) -> Value {
    command(command_id, "send", session_id, json!({"text": text}))
}

/// The next-turn model change, the deployed `model` shape.
pub fn model_command(command_id: &str, session_id: &str, model: &str) -> Value {
    command(command_id, "model", session_id, json!({"model": model}))
}

/// A steering message for the running turn, the deployed `steer` shape.
pub fn steer_command(
    command_id: &str,
    session_id: &str,
    text: &str,
    expected_turn_id: &str,
) -> Value {
    command(
        command_id,
        "steer",
        session_id,
        json!({"text": text, "expectedTurnId": expected_turn_id}),
    )
}

/// An approval decision for one pending request, the deployed `respond`
/// shape with `decision`.
pub fn approval_command(
    command_id: &str,
    session_id: &str,
    request: &Value,
    decision: &str,
) -> Value {
    command(
        command_id,
        "respond",
        session_id,
        json!({
            "requestId": request["requestId"],
            "turnId": request["turnId"],
            "itemId": request["itemId"],
            "decision": decision,
        }),
    )
}

/// Written or selected answers for one pending question request, the deployed
/// `respond` shape with `answers`.
pub fn answers_command(
    command_id: &str,
    session_id: &str,
    request: &Value,
    answers: &[(String, Vec<String>)],
) -> Value {
    command(
        command_id,
        "respond",
        session_id,
        json!({
            "requestId": request["requestId"],
            "turnId": request["turnId"],
            "itemId": request["itemId"],
            "answers": answers
                .iter()
                .map(|(question_id, items)| json!({"questionId": question_id, "answers": items}))
                .collect::<Vec<_>>(),
        }),
    )
}

/// A running-turn interrupt, the deployed `interrupt` shape.
pub fn interrupt_command(command_id: &str, session_id: &str) -> Value {
    command(command_id, "interrupt", session_id, json!({}))
}

/// Ending the managed remote process, the deployed `stop` shape.
pub fn stop_command(command_id: &str, session_id: &str) -> Value {
    command(command_id, "stop", session_id, json!({}))
}

/// The pending question/approval requests of one history page, oldest first.
pub fn pending_requests(page: &Value) -> Vec<Value> {
    page["pendingRequests"]
        .as_array()
        .map(|requests| {
            requests
                .iter()
                .filter(|request| {
                    matches!(
                        request["type"].as_str(),
                        Some("approval.requested") | Some("question.requested")
                    )
                })
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

/// The unsettled commands of one history page — an uncertain submit shows up
/// here, and the panel resolves it by receipt, never by resubmission.
pub fn pending_commands(page: &Value) -> Vec<Value> {
    page["pendingCommands"]
        .as_array()
        .cloned()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(event_type: &str, data: Value) -> Value {
        json!({"type": event_type, "data": data})
    }

    #[test]
    fn markdown_never_emits_raw_html() {
        // The whole first line is one HTML block (the deployed `skipHtml`
        // drops it entirely); the inline tags in the paragraph are dropped
        // too, but their surrounding text survives.
        let out = markdown_html("<script>alert(1)</script>\n\nplain <b>bold</b> text");
        assert!(!out.contains("script"), "{out}");
        assert!(!out.contains("<b>"), "{out}");
        assert!(out.contains("plain"), "{out}");
        assert!(out.contains("text"), "{out}");
    }

    #[test]
    fn markdown_keeps_only_http_and_https_links() {
        let out = markdown_html("[ok](https://example.com) [also](http://example.com)");
        assert!(out.contains("href=\"https://example.com\""), "{out}");
        assert!(out.contains("href=\"http://example.com\""), "{out}");
        for bad in [
            "[js](javascript:alert(1))",
            "[data](data:text/html,x)",
            "[rel](/local/path)",
            "[frag](#anchor)",
            "[proto-rel](//example.com)",
        ] {
            let out = markdown_html(bad);
            assert!(!out.contains("<a"), "{bad} => {out}");
            assert!(out.contains(']') || !out.is_empty(), "{out}");
        }
    }

    #[test]
    fn markdown_renders_images_as_inert_references() {
        let out = markdown_html("![alt text](https://example.com/i.png)");
        assert!(out.contains("[Image: alt text]"), "{out}");
        assert!(!out.contains("<img"), "{out}");
        let out = markdown_html("![](https://example.com/i.png)");
        assert!(out.contains("[Image: attachment]"), "{out}");
        assert!(!out.contains("<img"), "{out}");
    }

    #[test]
    fn markdown_still_renders_safe_markup() {
        let out = markdown_html("**bold** and `code`");
        assert!(out.contains("<strong>bold</strong>"), "{out}");
        assert!(out.contains("<code>code</code>"), "{out}");
    }

    #[test]
    fn only_a_supported_verdict_offers_structured_chat() {
        assert!(TERMINAL_FALLBACK.starts_with("Structured chat"));
        assert!(structured_chat_supported(&json!({"status": "supported"})));
        assert!(!structured_chat_supported(&json!({"status": "unverified"})));
        assert!(!structured_chat_supported(
            &json!({"status": "unsupported"})
        ));
        assert!(!structured_chat_supported(&json!({})));
    }

    #[test]
    fn the_journal_reduces_into_messages_tools_and_statuses() {
        let items = reduce(&[
            event("message.completed", json!({"role": "user", "text": "hi"})),
            event("message.delta", json!({"role": "assistant", "text": "Hel"})),
            event("message.delta", json!({"role": "assistant", "text": "lo"})),
            event(
                "message.completed",
                json!({"role": "assistant", "text": "Hello"}),
            ),
            event("tool.started", json!({"name": "shell", "input": "echo hi"})),
            event(
                "tool.completed",
                json!({"name": "shell", "output": "hi", "isError": false}),
            ),
            event(
                "tool.completed",
                json!({"name": "rm", "output": "no", "isError": true}),
            ),
            event("turn.completed", json!({})),
            event("usage.updated", json!({"tokens": 10})),
            event("provider.event", json!({"raw": true})),
        ]);
        assert_eq!(
            items,
            vec![
                Item::Message {
                    role: "user".into(),
                    text: "hi".into()
                },
                Item::Message {
                    role: "assistant".into(),
                    text: "Hello".into()
                },
                Item::Tool {
                    name: "shell".into(),
                    phase: ToolPhase::Started,
                    detail: "echo hi".into()
                },
                Item::Tool {
                    name: "shell".into(),
                    phase: ToolPhase::Completed,
                    detail: "hi".into()
                },
                Item::Tool {
                    name: "rm".into(),
                    phase: ToolPhase::Failed,
                    detail: "no".into()
                },
                Item::Status {
                    text: "Turn completed".into()
                },
            ]
        );
    }

    #[test]
    fn a_delta_without_an_open_message_starts_one() {
        let items = reduce(&[event(
            "message.delta",
            json!({"role": "assistant", "text": "streamed"}),
        )]);
        assert_eq!(
            items,
            vec![Item::Message {
                role: "assistant".into(),
                text: "streamed".into()
            }]
        );
    }

    #[test]
    fn the_labels_match_the_deployed_transcript() {
        let message = Item::Message {
            role: "assistant".into(),
            text: "**bold**".into(),
        };
        let tool = Item::Tool {
            name: "shell".into(),
            phase: ToolPhase::Completed,
            detail: "<b>".into(),
        };
        assert_eq!(tool.label(), "shell — done");
        assert_eq!(message.label(), "Agent");
        let user = Item::Message {
            role: "user".into(),
            text: "hi".into(),
        };
        assert_eq!(user.label(), "You");
        let started = Item::Tool {
            name: "shell".into(),
            phase: ToolPhase::Started,
            detail: String::new(),
        };
        assert_eq!(started.label(), "shell — running");
    }

    #[test]
    fn the_commands_carry_the_deployed_shapes() {
        let send = send_command("id-1", "chat-x", "hello");
        assert_eq!(send["operation"], "send");
        assert_eq!(send["payload"]["text"], "hello");
        assert_eq!(send["sessionId"], "chat-x");
        let model = model_command("id-2", "chat-x", "gpt-5");
        assert_eq!(model["payload"]["model"], "gpt-5");
        let steer = steer_command("id-3", "chat-x", "sooner", "turn-1");
        assert_eq!(steer["payload"]["expectedTurnId"], "turn-1");
        let request = json!({"requestId": "req-1", "turnId": "turn-1", "itemId": null});
        let approval = approval_command("id-4", "chat-x", &request, "allow");
        assert_eq!(approval["payload"]["decision"], "allow");
        assert_eq!(approval["payload"]["requestId"], "req-1");
        let answers = answers_command(
            "id-5",
            "chat-x",
            &request,
            &[("q-1".to_owned(), vec!["yes".to_owned()])],
        );
        assert_eq!(answers["payload"]["answers"][0]["questionId"], "q-1");
        assert_eq!(answers["payload"]["answers"][0]["answers"][0], "yes");
    }

    #[test]
    fn the_control_commands_carry_empty_payloads() {
        let interrupt = interrupt_command("id-6", "chat-x");
        assert_eq!(interrupt["operation"], "interrupt");
        assert_eq!(interrupt["payload"], json!({}));
        let stop = stop_command("id-7", "chat-x");
        assert_eq!(stop["operation"], "stop");
        assert_eq!(stop["payload"], json!({}));
    }

    #[test]
    fn pending_lists_separate_requests_from_settling_commands() {
        let page = json!({
            "pendingRequests": [
                {"requestId": "r1", "type": "approval.requested"},
                {"requestId": "r2", "type": "question.requested"},
                {"requestId": "r3", "type": "something.else"},
            ],
            "pendingCommands": [{"commandId": "c1", "state": "unknown"}],
        });
        let requests = pending_requests(&page);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["requestId"], "r1");
        let commands = pending_commands(&page);
        assert_eq!(commands.len(), 1);
        assert_eq!(pending_requests(&json!({})).len(), 0);
    }
}
