//! Host-side checks for the pure live-chat logic: the journal reduction,
//! capability gating, and the v1 command builders the live panel submits.
//! The module is included directly, the way `tests/commands.rs` does, because
//! the UI crate is wasm-only.

#[path = "../src/chat_live.rs"]
mod chat_live;

#[test]
fn command_ids_are_protocol_shaped_v4_uuids() {
    for _ in 0..32 {
        let id = chat_live::new_command_id();
        let hex = |part: &str, len: usize| {
            part.len() == len && part.chars().all(|c| c.is_ascii_hexdigit())
        };
        let groups: Vec<&str> = id.split('-').collect();
        assert_eq!(groups.len(), 5, "{id}");
        assert!(hex(groups[0], 8) && hex(groups[1], 4) && hex(groups[2], 4) && hex(groups[3], 4));
        assert!(hex(groups[4], 12), "{id}");
        assert_eq!(groups[2].as_bytes()[0], b'4', "{id}");
        assert!(
            matches!(groups[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b'),
            "{id}"
        );
    }
}
