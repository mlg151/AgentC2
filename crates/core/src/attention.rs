//! Terminal attention signals, ported from the deployed `attention.cjs`
//! classifier. Terminal text is evidence of a *possible* prompt, never proof
//! that a task finished, so inferred signals say so explicitly.

use serde::Serialize;

pub const INFERRED_DETAIL: &str =
    "Recent terminal output looks like an input or approval prompt. Open the terminal to verify.";
pub const RATE_LIMIT_INFERRED_DETAIL: &str = "Recent terminal output mentions a rate limit. Verify it in the terminal; a separate preset/account session is optional.";

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct Signal {
    pub kind: &'static str,
    pub confidence: &'static str,
    pub detail: &'static str,
}

/// One session's attention signal. A structured chat transport carries
/// authoritative lifecycle events, so it never produces an inferred signal.
pub fn classify(
    transport: &str,
    state: &str,
    exit_code: Option<i32>,
    output_tail: &str,
) -> Option<Signal> {
    if transport == "chat" {
        return None;
    }
    if let Some(code) = exit_code {
        return Some(Signal {
            kind: if code == 0 { "completed" } else { "failed" },
            confidence: "confirmed",
            detail: if code == 0 {
                "Process exited with code 0."
            } else {
                "Process exited with a non-zero code."
            },
        });
    }
    if matches!(state, "blocked" | "waiting_for_input" | "requires_action") {
        return Some(Signal {
            kind: "input",
            confidence: "confirmed",
            detail: "The provider reports that this agent needs attention.",
        });
    }
    if looks_like_prompt(output_tail) {
        return Some(Signal {
            kind: "input",
            confidence: "inferred",
            detail: INFERRED_DETAIL,
        });
    }
    if looks_like_rate_limit(output_tail) {
        return Some(Signal {
            kind: "failed",
            confidence: "inferred",
            detail: RATE_LIMIT_INFERRED_DETAIL,
        });
    }
    None
}

/// Inspect the last eight non-blank lines after stripping ANSI SGR sequences.
/// The marker set mirrors the deployed classifier's regular expression; it is a
/// heuristic, so the signal it produces is always labelled inferred.
fn looks_like_prompt(output_tail: &str) -> bool {
    let stripped = strip_sgr(output_tail);
    let lines: Vec<&str> = stripped
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let tail = lines[lines.len().saturating_sub(8)..]
        .join("\n")
        .to_lowercase();
    const MARKERS: [&str; 20] = [
        "[y/n]",
        "(y/n)",
        "allow this",
        "allow once",
        "approve this",
        "approve the",
        "permission required",
        "waiting for input",
        "waiting for approval",
        "waiting for your input",
        "waiting for your approval",
        "press enter to continue",
        "press enter to confirm",
        "no, and tell codex",
        "do you want to proceed",
        "do you want to continue",
        "do you want to run",
        "do you want to allow",
        "would you like to proceed",
        "would you like to continue",
    ];
    tail.contains("[y/n]")
        || tail.contains("(y/n)")
        || MARKERS[2..].iter().any(|marker| tail.contains(marker))
}

fn looks_like_rate_limit(output_tail: &str) -> bool {
    let stripped = strip_sgr(output_tail);
    let lines: Vec<&str> = stripped
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let tail = lines[lines.len().saturating_sub(8)..]
        .join("\n")
        .to_lowercase();
    if tail.contains("rate limit")
        || tail.contains("rate_limit")
        || tail.contains("rate-limit")
        || tail.contains("ratelimit")
        || tail.contains("too many requests")
    {
        return true;
    }
    // Codex prints a provider usage cap as "You've hit your usage limit". It is
    // a rate limit for inference, but only ever inferred evidence.
    if tail.contains("usage limit")
        && !tail.contains("not a usage limit")
        && !tail.contains("no usage limit")
    {
        return true;
    }
    let bytes = tail.as_bytes();
    for (index, window) in bytes.windows(3).enumerate() {
        if window == b"429"
            && (index == 0 || !bytes[index - 1].is_ascii_alphanumeric())
            && (index + 3 >= bytes.len() || !bytes[index + 3].is_ascii_alphanumeric())
        {
            return true;
        }
    }
    false
}

/// Remove ANSI colour/attribute sequences, matching the deployed regex intent.
fn strip_sgr(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('\x1b') {
        out.push_str(&rest[..start]);
        let after = &rest[start..];
        // CSI: ESC [ parameters final-byte (0x40..=0x7e).
        let mut chars = after.char_indices();
        chars.next();
        match chars.next() {
            Some((_, '[')) => {
                let mut end = None;
                for (index, ch) in chars {
                    if ('@'..='~').contains(&ch) {
                        end = Some(index + ch.len_utf8());
                        break;
                    }
                }
                match end {
                    Some(end) => rest = &after[end..],
                    None => {
                        // Unterminated sequence: drop the rest, never echo it.
                        return out;
                    }
                }
            }
            _ => {
                // A lone ESC is not part of a sequence; keep it and move on.
                out.push('\x1b');
                rest = &after[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmed_signals_come_from_exit_codes_and_structured_states() {
        assert_eq!(
            classify("terminal", "live", Some(0), "").map(|s| (s.kind, s.confidence)),
            Some(("completed", "confirmed"))
        );
        assert_eq!(
            classify("terminal", "live", Some(37), "").map(|s| (s.kind, s.confidence)),
            Some(("failed", "confirmed"))
        );
        assert_eq!(
            classify("terminal", "waiting_for_input", None, "").map(|s| (s.kind, s.confidence)),
            Some(("input", "confirmed"))
        );
        // A chat transport carries authoritative events, never an inference.
        assert_eq!(classify("chat", "live", None, "Allow this? [y/n]"), None);
        let exit_429 =
            classify("terminal", "live", Some(429), "HTTP 429 Too Many Requests").unwrap();
        assert_eq!(
            (exit_429.kind, exit_429.confidence),
            ("failed", "confirmed")
        );
    }

    #[test]
    fn terminal_rate_limit_text_is_only_an_inferred_signal() {
        let signal = classify("terminal", "live", None, "HTTP 429 Too Many Requests").unwrap();
        assert_eq!((signal.kind, signal.confidence), ("failed", "inferred"));
        assert_eq!(signal.detail, RATE_LIMIT_INFERRED_DETAIL);
        assert!(!looks_like_rate_limit("HTTP 1429"));
    }

    #[test]
    fn inferred_prompt_takes_precedence_over_rate_limit_text() {
        let signal = classify(
            "terminal",
            "live",
            None,
            "HTTP 429 Too Many Requests\nDo you want to proceed? [y/n]",
        )
        .unwrap();
        assert_eq!((signal.kind, signal.confidence), ("input", "inferred"));
        assert_eq!(signal.detail, INFERRED_DETAIL);
    }

    #[test]
    fn inferred_prompts_need_real_evidence_and_are_labelled_as_inferred() {
        for tail in [
            "Do you want to proceed? [y/n]",
            "permission required",
            "Press enter to confirm",
            "  \n\nWaiting for your approval\n",
        ] {
            let signal = classify("terminal", "live", None, tail).expect(tail);
            assert_eq!(
                (signal.kind, signal.confidence),
                ("input", "inferred"),
                "{tail}"
            );
            assert_eq!(signal.detail, INFERRED_DETAIL);
        }
        for tail in [
            "FIXTURE READY\n",
            "build finished in 4s",
            "",
            "normal output",
        ] {
            assert_eq!(classify("terminal", "live", None, tail), None, "{tail}");
        }
    }

    #[test]
    fn only_the_last_eight_non_blank_lines_are_inspected_and_ansi_is_ignored() {
        let far_away = format!("Do you want to proceed? [y/n]\n{}", "line\n".repeat(20));
        assert_eq!(classify("terminal", "live", None, &far_away), None);
        let coloured = "\x1b[1;33mWaiting for approval\x1b[0m";
        assert!(classify("terminal", "live", None, coloured).is_some());
        assert_eq!(strip_sgr("\x1b[32mok\x1b[0m"), "ok");
        assert_eq!(strip_sgr("plain"), "plain");
        assert_eq!(strip_sgr("trailing \x1b[3"), "trailing ");
    }
}
