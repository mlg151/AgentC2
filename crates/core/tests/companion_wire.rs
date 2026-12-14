use agentc2_core::companion_wire::{
    MAX_MESSAGE_BYTES, Message, Request, TerminalData, TerminalSnapshot,
};
use serde_json::{Value, from_slice, from_value, json, to_value, to_vec};

#[test]
fn matches_deployed_companion_terminal_frames() {
    type EmptyMessage = Message<'static, ()>;
    let frames: Value = from_slice(include_bytes!(
        "../../../tests/fixtures/companion-terminal-v1.json"
    ))
    .unwrap();
    let request = Request::parse(&to_vec(&frames["readyRequest"]).unwrap()).unwrap();
    assert_eq!(request.method, "terminal:ready");
    assert_eq!(request.args, vec![json!("fixture-handle")]);
    let snapshot: TerminalSnapshot = from_value(frames["readyReply"]["result"].clone()).unwrap();
    assert_eq!(
        to_value(Message::Reply {
            id: &request.id,
            result: Some(snapshot)
        })
        .unwrap(),
        frames["readyReply"]
    );

    let data: TerminalData = from_value(frames["liveData"]["value"].clone()).unwrap();
    assert_eq!(
        to_value(Message::Event {
            event: "terminal:data",
            value: data
        })
        .unwrap(),
        frames["liveData"]
    );
    assert_eq!(
        to_value(EmptyMessage::Reply {
            id: "phone-write",
            result: None
        })
        .unwrap(),
        frames["voidReply"]
    );
    assert_eq!(
        to_value(Message::Reply {
            id: "phone-write",
            result: Some(Value::Null)
        })
        .unwrap(),
        json!({"id":"phone-write", "result":null})
    );
    assert_eq!(
        to_value(EmptyMessage::Error {
            id: Some("phone-unsupported"),
            error: "Unsupported companion operation"
        })
        .unwrap(),
        frames["unsupported"]
    );
    assert_eq!(
        to_value(EmptyMessage::Error {
            id: None,
            error: "Invalid request"
        })
        .unwrap(),
        frames["uncorrelated"]
    );
}

#[test]
fn rejects_malformed_requests_and_correlates_only_safe_ids() {
    for invalid in [
        json!(null),
        json!([]),
        json!({}),
        json!({"id":1,"method":"state","args":[]}),
    ] {
        assert!(
            Request::parse(&to_vec(&invalid).unwrap())
                .unwrap_err()
                .id
                .is_none()
        );
    }
    assert!(Request::parse(b"{").unwrap_err().id.is_none());
    let too_long = "x".repeat(101);
    for id in ["", "line\n", "with/slash", "界", too_long.as_str()] {
        let bytes = to_vec(&json!({"id":id,"method":"state","args":[]})).unwrap();
        assert!(
            Request::parse(&bytes).unwrap_err().id.is_none(),
            "accepted {id:?}"
        );
    }
    for invalid in [
        json!({"id":"ok","method":1,"args":[]}),
        json!({"id":"ok","method":"state","args":{}}),
        json!({"id":"ok","method":"state","args":[0,1,2,3,4,5,6]}),
    ] {
        assert_eq!(
            Request::parse(&to_vec(&invalid).unwrap())
                .unwrap_err()
                .id
                .as_deref(),
            Some("ok")
        );
    }
    let mut bytes =
        to_vec(&json!({"id":"x".repeat(100),"method":"unknown","args":[0,1,2,3,4,5]})).unwrap();
    bytes.resize(MAX_MESSAGE_BYTES, b' ');
    assert_eq!(Request::parse(&bytes).unwrap().method, "unknown");
    bytes.push(b' ');
    assert!(Request::parse(&bytes).unwrap_err().id.is_none());
}
