//! Host-side checks for the pure command system: the deployed binding
//! normalization, resolution, matching, shortcut validation, and the
//! command-mode buffer.
#![allow(clippy::field_reassign_with_default)]

#[path = "../src/commands.rs"]
mod commands;

use commands::*;
use std::collections::BTreeMap;

fn overrides(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(key, value)| (key.to_string(), value.to_string()))
        .collect()
}

#[test]
fn binding_normalization_matches_the_deployed_rules() {
    assert_eq!(normalize_binding("Ctrl+K").unwrap(), "Ctrl+K");
    assert_eq!(normalize_binding("primary+k").unwrap(), "Primary+K");
    assert_eq!(
        normalize_binding("alt+shift+space").unwrap(),
        "Alt+Shift+Space"
    );
    assert_eq!(normalize_binding("meta+enter").unwrap(), "Meta+Enter");
    assert_eq!(normalize_binding("f1").unwrap(), "F1");
    assert_eq!(normalize_binding("F12").unwrap(), "F12");
    // Blank disables.
    assert_eq!(normalize_binding("  ").unwrap(), "");
    // Modifiers come out in canonical order.
    assert_eq!(normalize_binding("shift+alt+j").unwrap(), "Alt+Shift+J");
    // One key with modifiers, or a bare F key; nothing else.
    assert!(normalize_binding("Ctrl+Ctrl+K").is_err());
    assert!(normalize_binding("Primary+Ctrl+K").is_err());
    assert!(normalize_binding("Ctrl+Primary+K").is_err());
    assert!(normalize_binding("Shift+Q").is_ok());
    assert!(normalize_binding("Ctrl+Bogus").is_err());
    assert!(normalize_binding("F13").is_err());
    assert!(normalize_binding("Enter").is_err());
    assert!(normalize_binding("Ctrl").is_err());
    // Single printable keys and ? are accepted; named keys come from the
    // deployed alias table, so "slash" is not one of them.
    assert_eq!(normalize_binding("ctrl+?").unwrap(), "Ctrl+?");
    assert_eq!(normalize_binding("ctrl+/").unwrap(), "Ctrl+/");
    assert!(normalize_binding("ctrl+slash").is_err());
}

#[test]
fn primary_resolves_to_the_platform_modifier() {
    assert_eq!(resolved_binding("Primary+K", false), "Ctrl+K");
    assert_eq!(resolved_binding("Primary+K", true), "Meta+K");
    assert_eq!(resolved_binding("", false), "");
}

#[test]
fn matching_is_physical_key_aware_and_modifier_strict() {
    let plain = KeyEvent {
        code: Some(String::from("KeyK")),
        key: String::from("k"),
        ..Default::default()
    };
    assert!(!binding_matches(&plain, "Ctrl+K", false));
    let ctrl_k = KeyEvent {
        ctrl: true,
        code: Some(String::from("KeyK")),
        key: String::from("k"),
        ..Default::default()
    };
    assert!(binding_matches(&ctrl_k, "Ctrl+K", false));
    // Primary follows the platform.
    assert!(binding_matches(&ctrl_k, "Primary+K", false));
    assert!(!binding_matches(&ctrl_k, "Primary+K", true));
    // Extra modifiers do not match (the deployed check is strict equality).
    let ctrl_shift_k = KeyEvent {
        ctrl: true,
        shift: true,
        code: Some(String::from("KeyK")),
        key: String::from("k"),
        ..Default::default()
    };
    assert!(!binding_matches(&ctrl_shift_k, "Ctrl+K", false));
    // Space and digits derive from their codes; a missing code falls back
    // to event.key.
    let space = KeyEvent {
        ctrl: true,
        code: Some(String::from("Space")),
        key: String::from(" "),
        ..Default::default()
    };
    assert!(binding_matches(&space, "Ctrl+Space", false));
    let digit = KeyEvent {
        alt: true,
        shift: true,
        code: Some(String::from("Digit1")),
        key: String::from("1"),
        ..Default::default()
    };
    assert!(binding_matches(&digit, "Alt+Shift+1", false));
    // IME composition and AltGraph never match.
    let composing = KeyEvent {
        ctrl: true,
        composing: true,
        code: Some(String::from("KeyK")),
        key: String::from("k"),
        ..Default::default()
    };
    assert!(!binding_matches(&composing, "Ctrl+K", false));
    let alt_graph = KeyEvent {
        alt_graph: true,
        code: Some(String::from("KeyK")),
        key: String::from("k"),
        ..Default::default()
    };
    assert!(!binding_matches(&alt_graph, "Ctrl+K", false));
    // A blank binding never matches.
    assert!(!binding_matches(&plain, "", false));
    // The help command binds F1; a bare "?" is not a valid binding, so it
    // never matches (the deployed normalizeBinding rejects it too).
    let f1 = KeyEvent {
        code: Some(String::from("F1")),
        key: String::from("F1"),
        ..Default::default()
    };
    assert!(binding_matches(&f1, "F1", false));
    assert!(!binding_matches(&f1, "?", false));
}

#[test]
fn shortcut_validation_rejects_conflicts_and_keeps_only_edits() {
    // Defaults never conflict.
    let validated = validate_shortcuts(&BTreeMap::new(), false).unwrap();
    assert!(validated.is_empty());
    // A duplicate resolved binding is refused with both labels.
    let clash = overrides(&[("cycleNext", "Ctrl+G")]);
    let error = validate_shortcuts(&clash, false).unwrap_err();
    assert!(error.contains("Cycle Pane B forward"), "{error}");
    assert!(error.contains("Overwatch snapshots"), "{error}");
    // Primary+K and Ctrl+K collide on non-mac but not on mac.
    let primary = overrides(&[("search", "Primary+K"), ("overwatch", "Ctrl+K")]);
    assert!(validate_shortcuts(&primary, false).is_err());
    assert!(validate_shortcuts(&primary, true).is_ok());
    // Blank disables a command without conflicting.
    let disabled = overrides(&[("cycleNext", "")]);
    let validated = validate_shortcuts(&disabled, false).unwrap();
    assert_eq!(validated.get("cycleNext").map(String::as_str), Some(""));
    // Only edited keys come back.
    let validated = validate_shortcuts(&overrides(&[("focusAnchor", "Alt+F2")]), false).unwrap();
    assert_eq!(validated.len(), 1);
    assert_eq!(validated["focusAnchor"], "Alt+F2");
}

#[test]
fn command_mode_buffer_arms_digits_chords_and_timeout() {
    let mut mode = CommandMode::idle();
    assert!(!mode.armed());
    assert_eq!(mode.feed("g", false, false), None);
    mode.arm();
    assert!(mode.armed());
    assert_eq!(mode.prefix(), Some(""));
    // Modifier keys and repeats are consumed without action.
    assert_eq!(mode.feed("control", false, true), Some(ModeEvent::Ignored));
    assert_eq!(mode.feed("a", true, false), Some(ModeEvent::Ignored));
    // One digit waits for the second.
    assert_eq!(mode.feed("0", false, false), None);
    assert_eq!(mode.prefix(), Some("0"));
    // Two digits form the callsign.
    assert_eq!(
        mode.feed("5", false, false),
        Some(ModeEvent::Callsign(String::from("05")))
    );
    assert!(!mode.armed());
    // A chord letter runs its command and cancels the buffer.
    mode.arm();
    assert_eq!(
        mode.feed("g", false, false),
        Some(ModeEvent::Command("overwatch"))
    );
    assert!(!mode.armed());
    // An unknown chord cancels with a distinct outcome.
    mode.arm();
    assert_eq!(mode.feed("q", false, false), Some(ModeEvent::Unknown));
    // Escape cancels.
    mode.arm();
    assert_eq!(
        mode.feed("escape", false, false),
        Some(ModeEvent::Cancelled)
    );
    assert!(!mode.armed());
    // The 1.5-second timeout fires once.
    mode.arm();
    assert_eq!(mode.expire(), Some(ModeEvent::TimedOut));
    assert!(!mode.armed());
    assert_eq!(mode.expire(), None);
    // Re-arming starts a fresh buffer.
    mode.arm();
    mode.feed("1", false, false);
    mode.arm();
    assert_eq!(mode.prefix(), Some(""));
}

#[test]
fn command_lookup_and_overrides_follow_the_deployed_helpers() {
    assert_eq!(
        command_def("overwatch").map(|command| command.binding),
        Some("Ctrl+G")
    );
    assert_eq!(command_def("nope"), None);
    let edited = overrides(&[("overwatch", "Ctrl+Shift+G")]);
    assert_eq!(command_binding("overwatch", &edited), "Ctrl+Shift+G");
    assert_eq!(command_binding("help", &edited), "F1");
}

#[test]
fn ctrl_g_matches_overwatch_binding() {
    let event = crate::commands::KeyEvent {
        code: Some(std::string::String::from("KeyG")),
        key: std::string::String::from("g"),
        ctrl: true,
        alt: false,
        shift: false,
        meta: false,
        repeat: false,
        composing: false,
        alt_graph: false,
    };
    assert!(crate::commands::binding_matches(&event, "Ctrl+G", false));
}
