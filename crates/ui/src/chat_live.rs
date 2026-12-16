//! Pure logic for the live chat panel: reducing the v1 journal into display
//! items, gating structured chat on the worker's capability verdict, and
//! building the v1 commands the panel submits. No wasm, no leptos — the host
//! test suite includes this file directly, the way `tests/commands.rs` does.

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
