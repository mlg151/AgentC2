//! Pure command-system logic, mirroring the deployed `src/commands.ts` and
//! the `useCommandKeys` state machine. WASM-free so `crates/ui/tests` runs it
//! on the host.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CommandDef {
    pub id: &'static str,
    pub label: &'static str,
    pub binding: &'static str,
    pub chord: &'static str,
}

/// The deployed command table. The preview wires the actions it serves;
/// the rest stay listed (with their availability reason) exactly like the
/// deployed keyboard help does.
pub const COMMANDS: &[CommandDef] = &[
    CommandDef {
        id: "commandMode",
        label: "Command mode / two-digit callsign",
        binding: "Ctrl+Space",
        chord: "",
    },
    CommandDef {
        id: "search",
        label: "Search units and retained history",
        binding: "Primary+K",
        chord: "",
    },
    CommandDef {
        id: "overwatch",
        label: "Overwatch snapshots",
        binding: "Ctrl+G",
        chord: "g",
    },
    CommandDef {
        id: "cycleNext",
        label: "Cycle Pane B forward",
        binding: "Alt+J",
        chord: "",
    },
    CommandDef {
        id: "cyclePrevious",
        label: "Cycle Pane B backward",
        binding: "Alt+K",
        chord: "",
    },
    CommandDef {
        id: "focusAnchor",
        label: "Focus Pane A",
        binding: "Alt+H",
        chord: "",
    },
    CommandDef {
        id: "focusTarget",
        label: "Focus Pane B",
        binding: "Alt+L",
        chord: "",
    },
    CommandDef {
        id: "promote",
        label: "Swap target into pinned anchor",
        binding: "",
        chord: "p",
    },
    CommandDef {
        id: "zen",
        label: "Toggle Zen focus",
        binding: "",
        chord: "z",
    },
    CommandDef {
        id: "newUnit",
        label: "Task a new unit",
        binding: "",
        chord: "n",
    },
    CommandDef {
        id: "urgent",
        label: "Inspect next confirmed urgent unit",
        binding: "Alt+Shift+Space",
        chord: "",
    },
    CommandDef {
        id: "approve",
        label: "Approve current Flash Traffic request",
        binding: "Alt+Y",
        chord: "",
    },
    CommandDef {
        id: "deny",
        label: "Deny current Flash Traffic request",
        binding: "Alt+N",
        chord: "",
    },
    CommandDef {
        id: "jumpRequest",
        label: "Jump to the current permission request",
        binding: "Alt+G",
        chord: "",
    },
    CommandDef {
        id: "diff",
        label: "Toggle worktree diff",
        binding: "Alt+D",
        chord: "d",
    },
    CommandDef {
        id: "centcom",
        label: "CENTCOM Fleet Command",
        binding: "",
        chord: "c",
    },
    CommandDef {
        id: "exercise",
        label: "Joint Exercise",
        binding: "",
        chord: "b",
    },
    CommandDef {
        id: "handoff",
        label: "SitRep handoff",
        binding: "",
        chord: "r",
    },
    CommandDef {
        id: "faultStop",
        label: "Interrupt faulted managed units",
        binding: "",
        chord: "x",
    },
    CommandDef {
        id: "help",
        label: "Keyboard help and remapping",
        binding: "F1",
        chord: "?",
    },
];

pub fn command_def(id: &str) -> Option<&'static CommandDef> {
    COMMANDS.iter().find(|command| command.id == id)
}

/// The deployed `normalizeBinding`: one key with Ctrl/Alt/Shift/Meta/Primary
/// modifiers (or a bare F1–F12); blank disables.
pub fn normalize_binding(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Ok(String::new());
    }
    let parts: Vec<&str> = value.split('+').map(str::trim).collect();
    let key = parts.last().copied().unwrap_or_default();
    let modifiers: Vec<&str> = parts[..parts.len().saturating_sub(1)].to_vec();
    let alias = |part: &str| match part.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some("Ctrl"),
        "alt" | "option" => Some("Alt"),
        "shift" => Some("Shift"),
        "meta" | "cmd" | "command" => Some("Meta"),
        "primary" => Some("Primary"),
        _ => None,
    };
    let mapped: Vec<&str> = modifiers.iter().filter_map(|part| alias(part)).collect();
    if mapped.len() != modifiers.len() {
        return Err(String::from(
            "Use one key with Ctrl, Alt, Shift, Meta, or Primary modifiers",
        ));
    }
    let unique: Vec<&str> = {
        let mut seen = Vec::new();
        for part in &mapped {
            if !seen.contains(part) {
                seen.push(part);
            }
        }
        seen
    };
    if unique.len() != mapped.len() {
        return Err(String::from(
            "Use one key with Ctrl, Alt, Shift, Meta, or Primary modifiers",
        ));
    }
    if mapped.contains(&"Primary") && (mapped.contains(&"Ctrl") || mapped.contains(&"Meta")) {
        return Err(String::from(
            "Use one key with Ctrl, Alt, Shift, Meta, or Primary modifiers",
        ));
    }
    let named = |name: &str| match name {
        "space" => "Space",
        "enter" => "Enter",
        "escape" => "Escape",
        "tab" => "Tab",
        "arrowleft" => "ArrowLeft",
        "arrowright" => "ArrowRight",
        "arrowup" => "ArrowUp",
        "arrowdown" => "ArrowDown",
        "home" => "Home",
        "end" => "End",
        _ => "",
    };
    let normalized_key = if key.chars().count() == 1
        && key
            .chars()
            .next()
            .is_some_and(|ch| ch.is_ascii_alphanumeric() || ch == '/' || ch == '?')
    {
        key.to_ascii_uppercase()
    } else {
        let lower = key.to_ascii_lowercase();
        let mapped = named(&lower);
        if !mapped.is_empty() {
            mapped.to_owned()
        } else if lower.len() >= 2
            && lower.starts_with('f')
            && lower[1..].chars().all(|ch| ch.is_ascii_digit())
            && matches!(lower[1..].parse::<u32>(), Ok(1..=12))
        {
            key.to_ascii_uppercase()
        } else {
            String::new()
        }
    };
    if normalized_key.is_empty() || (mapped.is_empty() && !normalized_key.starts_with('F')) {
        return Err(String::from(
            "Choose a modified key or F1–F12; leave blank to disable",
        ));
    }
    let mut ordered = Vec::new();
    for part in ["Ctrl", "Alt", "Shift", "Meta", "Primary"] {
        if mapped.contains(&part) {
            ordered.push(part);
        }
    }
    ordered.push(&normalized_key);
    Ok(ordered.join("+"))
}

/// The deployed `resolvedBinding`: Primary means Meta on macOS, Ctrl
/// everywhere else.
pub fn resolved_binding(value: &str, mac: bool) -> String {
    let normalized = normalize_binding(value).unwrap_or_default();
    if normalized.is_empty() {
        return String::new();
    }
    normalized.replace("Primary", if mac { "Meta" } else { "Ctrl" })
}

/// A keyboard event reduced to the fields `bindingMatches` needs, so the
/// matcher stays testable off the DOM.
#[derive(Debug, Clone, Default)]
pub struct KeyEvent {
    /// `event.code` when present (KeyA, Digit1, Slash, Space, F1…).
    pub code: Option<String>,
    /// `event.key`.
    pub key: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
    /// Key auto-repeat; the wasm key hook reads this, host code does not.
    #[allow(dead_code)]
    pub repeat: bool,
    pub composing: bool,
    pub alt_graph: bool,
}

/// The deployed `bindingMatches`: physical-key aware, strict modifier
/// matching (extra modifiers do not match), IME composition and AltGraph
/// never match.
pub fn binding_matches(event: &KeyEvent, value: &str, mac: bool) -> bool {
    if value.is_empty() || event.composing || event.alt_graph {
        return false;
    }
    let resolved = resolved_binding(value, mac);
    if resolved.is_empty() {
        return false;
    }
    let parts: Vec<&str> = resolved.split('+').collect();
    let expected = parts.last().copied().unwrap_or_default();
    let physical = match event.code.as_deref() {
        Some(code)
            if code.len() == 4
                && code.starts_with("Key")
                && code[3..].chars().all(|ch| ch.is_ascii_uppercase()) =>
        {
            code[3..].to_owned()
        }
        Some(code)
            if code.len() == 6
                && code.starts_with("Digit")
                && code[5..].chars().all(|ch| ch.is_ascii_digit()) =>
        {
            code[5..].to_owned()
        }
        Some("Slash") => String::from("/"),
        _ if event.key == " " => String::from("Space"),
        _ => event.key.to_ascii_uppercase(),
    };
    let expected_key = if expected == "?" {
        String::from("?")
    } else {
        expected.to_ascii_uppercase()
    };
    let key_match = physical.to_ascii_uppercase() == expected_key
        || event.key.to_ascii_uppercase() == expected_key;
    key_match
        && event.ctrl == parts.contains(&"Ctrl")
        && event.alt == parts.contains(&"Alt")
        && event.shift == parts.contains(&"Shift")
        && event.meta == parts.contains(&"Meta")
}

pub fn command_binding(id: &str, overrides: &BTreeMap<String, String>) -> String {
    overrides
        .get(id)
        .cloned()
        .or_else(|| command_def(id).map(|command| command.binding.to_owned()))
        .unwrap_or_default()
}

/// The deployed `validateShortcuts`: every override normalizes, no two
/// resolved bindings collide. Returns the overrides to persist (only the
/// keys the caller actually edited).
pub fn validate_shortcuts(
    overrides: &BTreeMap<String, String>,
    mac: bool,
) -> Result<BTreeMap<String, String>, String> {
    let mut result = BTreeMap::new();
    let mut used: BTreeMap<String, &str> = BTreeMap::new();
    for command in COMMANDS {
        let value = overrides
            .get(command.id)
            .map(String::as_str)
            .unwrap_or(command.binding);
        let normalized = normalize_binding(value).map_err(|error| error.to_string())?;
        let resolved = resolved_binding(&normalized, mac);
        if !resolved.is_empty() {
            if let Some(other) = used.get(&resolved) {
                return Err(format!("{} conflicts with {}", command.label, other));
            }
            used.insert(resolved, command.label);
        }
        if overrides.contains_key(command.id) {
            result.insert(command.id.to_owned(), value.to_owned());
        }
    }
    Ok(result)
}

/// What the deployed command-mode buffer does with one key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModeEvent {
    /// The 1.5-second timeout fired: cancel with a status message.
    TimedOut,
    /// Escape (or a chord that resolved to nothing) cancels the buffer.
    Cancelled,
    /// Two digits formed a callsign: focus that unit.
    Callsign(String),
    /// A chord letter matched a command.
    Command(&'static str),
    /// A chord letter matched no command.
    Unknown,
    /// A modifier or a repeat key: consumed, no action.
    Ignored,
}

/// The deployed command-mode buffer (useCommandKeys `mode`): armed with a
/// prefix, digits accumulate to a two-digit callsign, a letter runs the
/// matching chord, Escape cancels. The caller owns the 1.5-second timer and
/// calls [`CommandMode::expire`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandMode {
    prefix: Option<String>,
}

impl CommandMode {
    pub fn idle() -> Self {
        Self::default()
    }

    pub fn armed(&self) -> bool {
        self.prefix.is_some()
    }

    pub fn prefix(&self) -> Option<&str> {
        self.prefix.as_deref()
    }

    /// The deployed `arm`: any previous buffer is cancelled first.
    pub fn arm(&mut self) {
        self.prefix = Some(String::new());
    }

    pub fn cancel(&mut self) {
        self.prefix = None;
    }

    /// The 1.5-second timeout the deployed buffer sets on arm.
    pub fn expire(&mut self) -> Option<ModeEvent> {
        self.prefix.take()?;
        Some(ModeEvent::TimedOut)
    }

    /// One key while armed. `key` is the lowercased `event.key`; modifier
    /// keys and repeats are consumed without action, exactly as the deployed
    /// handler skips them.
    pub fn feed(&mut self, key: &str, repeat: bool, modifier: bool) -> Option<ModeEvent> {
        let prefix = self.prefix.as_mut()?;
        if repeat || modifier || matches!(key, "control" | "shift" | "alt" | "meta") {
            return Some(ModeEvent::Ignored);
        }
        if key == "escape" {
            self.cancel();
            return Some(ModeEvent::Cancelled);
        }
        let ch = key.chars().next()?;
        if ch.is_ascii_digit() {
            prefix.push(ch);
            if prefix.len() == 2 {
                let callsign = prefix.clone();
                self.cancel();
                return Some(ModeEvent::Callsign(callsign));
            }
            return None;
        }
        let command = COMMANDS
            .iter()
            .find(|command| command.chord.starts_with(ch.to_ascii_lowercase()));
        self.cancel();
        Some(match command {
            Some(command) => ModeEvent::Command(command.id),
            None => ModeEvent::Unknown,
        })
    }
}
