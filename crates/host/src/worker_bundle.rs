//! Exact `chatFiles` bundle and `sourceDigest` of the deployed v1 helper.
//!
//! `electron/chat_remote.py` hashes the current bundle as the SHA-256 of
//! `json.dumps(files, sort_keys=True, separators=(",", ":"), ensure_ascii=False)`
//! encoded as UTF-8, so the digest is stable across key order and whitespace.
//! The compatibility harness sends that digest with this bundle; the frozen
//! copies in `tests/fixtures/chat-worker-v1` record what was deployed, so an
//! ambient edit under `electron/` cannot make the harness agree with itself.

pub const FILES: [&str; 16] = [
    "chat_adapters.py",
    "chat_antigravity.py",
    "chat_antigravity_cli.py",
    "chat_claude.py",
    "chat_claude_history.py",
    "chat_codex.py",
    "chat_codex_schema.py",
    "chat_launcher.py",
    "chat_opencode.py",
    "chat_format.py",
    "chat_journal.py",
    "chat_protocol.py",
    "chat_runtime.py",
    "chat_worker.py",
    "chat-codex-schema.json",
    "chat-protocol.json",
];

/// Digest of the bundle frozen in `tests/fixtures/chat-worker-v1`.
pub const FROZEN_DIGEST: &str = "5df000490525748b55fda17ecca902b69729daf4ffe47058a20ca74b96afc43f";

/// The deployed `sourceDigest`: SHA-256 of the bundle's canonical
/// `json.dumps`-compatible form. Callers offering a bundle must send this with
/// it so the helper can verify the upgrade target.
pub fn digest<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(canonical(files)))
}

fn push_escaped(out: &mut Vec<u8>, text: &str) {
    // `json.dumps` escapes the same characters in keys and values.
    for byte in text.bytes() {
        match byte {
            b'"' | b'\\' => out.extend_from_slice(&[b'\\', byte]),
            b'\n' => out.extend_from_slice(b"\\n"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'\t' => out.extend_from_slice(b"\\t"),
            0x08 => out.extend_from_slice(b"\\b"),
            0x0c => out.extend_from_slice(b"\\f"),
            _ => out.push(byte),
        }
    }
}

fn push_string(out: &mut Vec<u8>, text: &str) {
    out.push(b'"');
    push_escaped(out, text);
    out.push(b'"');
}

/// `json.dumps`-compatible canonical form of a `chatFiles` bundle: sorted
/// keys, compact separators, UTF-8.
///
/// The bundle sources are UTF-8 without lone surrogates, so escaped control
/// characters and quotes are the only difference from the raw text. Any
/// other escape rule must be re-proven against the Python side.
pub fn canonical<'a>(files: impl IntoIterator<Item = (&'a str, &'a str)>) -> Vec<u8> {
    let mut files: Vec<_> = files.into_iter().collect();
    files.sort_by_key(|(name, _)| *name);
    let mut out = b"{".to_vec();
    for (index, (name, text)) in files.into_iter().enumerate() {
        if index != 0 {
            out.push(b',');
        }
        push_string(&mut out, name);
        out.push(b':');
        push_string(&mut out, text);
    }
    out.push(b'}');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_python_sorted_compact_json() {
        assert_eq!(
            String::from_utf8(canonical([("b", "x\"y\\z\n"), ("a", "line")])).unwrap(),
            "{\"a\":\"line\",\"b\":\"x\\\"y\\\\z\\n\"}"
        );
        assert_eq!(canonical([]), b"{}");
    }
}
