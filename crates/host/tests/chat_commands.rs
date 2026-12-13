use agentc2_host::chat_protocol::{InvalidCommand, validate_command};
use serde_json::{Value, json};

const SESSION: &str = "chat-00000000000040008000000000000001";
const RECEIPT: &str = "00000000-0000-4000-8000-000000000002";

fn command(operation: &str, payload: Value) -> Value {
    let mut value = json!({"protocolVersion": 1, "commandId": RECEIPT, "operation": operation, "payload": payload});
    if operation != "create" {
        value["sessionId"] = SESSION.into();
    }
    value
}

#[test]
fn matches_v1_command_shapes_and_wire_limits() {
    let contract: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/chat-protocol-v1.json"
    ))
    .unwrap();
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/chat-journal-v1/expected.json"
    ))
    .unwrap();
    let create = command(
        "create",
        json!({"provider":"codex", "cwd":"/tmp/fixture", "title":"", "roeProfile":"gated", "managedName":"hq-abcdef098765", "model":"candidate"}),
    );
    let decision = command(
        "respond",
        json!({"requestId":"approval-1", "turnId":null, "itemId":"item-1", "decision":"deny"}),
    );
    let answers = command(
        "respond",
        json!({"requestId":"question-1", "turnId":"turn-1", "itemId":null, "answers":[{"questionId":"one","answers":["A", ""]}]}),
    );
    let mut valid = vec![
        fixture["uncertainCommand"].clone(),
        decision.clone(),
        answers.clone(),
        command(
            "steer",
            json!({"text":"continue", "expectedTurnId":"turn-1"}),
        ),
        command("model", json!({"model":"fixture:v2"})),
        command("stop", json!({})),
        command("interrupt", json!({})),
        command("send", json!({"text":"🦀".repeat(100_000)})),
    ];
    for provider in contract["providers"].as_array().unwrap() {
        let mut c = create.clone();
        c["payload"]["provider"] = provider.clone();
        valid.push(c);
    }
    for op in contract["operations"].as_array().unwrap() {
        assert!(valid.iter().any(|value| &value["operation"] == op));
    }
    let mut invalid = vec![
        command("send", json!({"text":"🦀".repeat(100_001)})),
        command("send", json!({"text":"\u{1c}\u{a0}\t"})),
        command("send", json!({"text":"a\0b"})),
        command("send", json!({"text":"\u{1}".repeat(180_000)})),
        command("steer", json!({"text":"missing turn"})),
        command("model", json!({"model":"with space"})),
        command("stop", json!({"force":true})),
        command("resume", json!({})),
    ];
    for (base, pointer, invalid_value) in [
        (&create, "/payload/provider", json!("unsupported")),
        (&create, "/payload/cwd", json!("relative")),
        (&create, "/payload/managedName", json!("hq-ABCDEF098765")),
        (&create, "/payload/title", json!("🦀".repeat(51))),
        (&decision, "/protocolVersion", json!(1.0)),
        (
            &decision,
            "/commandId",
            json!("AAAAAAAA-0000-4000-8000-000000000002"),
        ),
        (&decision, "/sessionId", Value::Null),
        (&decision, "/payload/itemId", json!(false)),
        (&answers, "/payload/answers", json!([])),
    ] {
        let mut c = base.clone();
        *c.pointer_mut(pointer).unwrap() = invalid_value;
        invalid.push(c);
    }
    let mut both = decision;
    both["payload"]["answers"] = answers["payload"]["answers"].clone();
    invalid.push(both);
    // An extra top-level key must not be accepted and then dropped: the
    // deployed `fields` check rejects any key outside the operation's schema.
    let mut extra = command("send", json!({"text": "hello"}));
    extra["unexpected"] = json!(true);
    invalid.push(extra);
    // Extra keys inside the payload are rejected too, including one that a
    // different operation allows.
    invalid.push(command("send", json!({"text": "hello", "extra": 1})));
    let mut bound_create = create;
    bound_create["sessionId"] = SESSION.into();
    invalid.push(bound_create);
    assert_eq!(validate_command(&invalid[3]), Err(InvalidCommand::Size));
    // The text limit counts UTF-16 units while the wire limit counts UTF-8
    // bytes, as the deployed helper does. 200,000 ASCII units fit both; astral
    // characters double per unit there, so a full unit count overflows the wire.
    assert!(validate_command(&command("send", json!({"text": "a".repeat(200_000)}))).is_ok());
    assert_eq!(
        validate_command(&command("send", json!({"text": "🧪".repeat(200_000)}))),
        Err(InvalidCommand::Fields)
    );
    // 100,000 astral characters are within both limits.
    assert!(validate_command(&command("send", json!({"text": "🧪".repeat(100_000)}))).is_ok());
    for (should_accept, data) in [(true, &valid), (false, &invalid)] {
        for (index, item) in data.iter().enumerate() {
            assert_eq!(
                validate_command(item).is_ok(),
                should_accept,
                "command index {index}, operation {}",
                item["operation"]
            );
        }
    }

    #[cfg(target_os = "linux")]
    {
        use std::{
            io::Write,
            path::Path,
            process::{Command, Stdio},
        };
        let python = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../electron");
        let mut child = Command::new("python3")
            .current_dir(python)
            .args([
                "-c",
                r#"
import json, sys
from chat_protocol import validate_command
valid, invalid = json.load(sys.stdin)
for expected, cases in [(True, valid), (False, invalid)]:
    for index, candidate in enumerate(cases):
        try:
            validate_command(candidate)
            accepted = True
        except ValueError:
            accepted = False
        assert accepted == expected, (index, candidate['operation'], expected)
"#,
            ])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(&serde_json::to_vec(&(valid, invalid)).unwrap())
            .unwrap();
        assert!(child.wait().unwrap().success());
    }
}
