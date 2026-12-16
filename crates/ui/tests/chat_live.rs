//! Host-side checks for the pure live-chat logic: the journal reduction,
//! capability gating, and the v1 command builders the live panel submits.
//! The module is included directly, the way `tests/commands.rs` does, because
//! the UI crate is wasm-only.

#[path = "../src/chat_live.rs"]
mod chat_live;

