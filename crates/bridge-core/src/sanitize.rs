//! One shared secret filter for bridge frames and event payloads.
//!
//! Port of `src/muse_cli_bridge/sanitize.py`, pattern for pattern. A key is
//! dropped when it is credential-bearing as a whole (`api_key`, `X-API-Key`,
//! `key`) or when one of its camel-case / separator-delimited components is
//! (`mySecretValue`, `access_token`). Whole components avoid over-blocking
//! benign names such as `monkey`, `keyboard` and `tokenize`. String *values*
//! pass through the same free-text redactor as approval details, so a token
//! embedded in a message cannot ride along in a frame or an event.
//! Traversal is depth-bounded; `serde_json::Value` cannot contain cycles, so
//! the Python `[cycle]` marker has no Rust counterpart to produce.

use std::collections::HashSet;
use std::sync::OnceLock;

use regex::Regex;
use serde_json::Value;

/// Exact, case-insensitive key names that are always credential-bearing.
const SECRET_EXACT: &[&str] = &[
    "key",
    "api_key",
    "apikey",
    "x-api-key",
    "cookie",
    "token",
    "secret",
    "password",
    "passwd",
    "pwd",
    "authorization",
    "auth",
    "credential",
    "credentials",
    "bearer",
    "private",
    "access_token",
    "refresh_token",
    "stderr",
    "stdout",
    "jwt",
    "passphrase",
    "session_key",
    "client_secret",
];

/// A single component from a split key that is enough to mark it secret.
const SECRET_PART: &[&str] = &[
    "key",
    "apikey",
    "secret",
    "token",
    "cookie",
    "password",
    "passwd",
    "pwd",
    "authorization",
    "auth",
    "credential",
    "credentials",
    "bearer",
    "private",
    "stderr",
    "stdout",
    "jwt",
    "passphrase",
];

pub const MAX_SANITIZE_DEPTH: usize = 32;
pub const MAX_STRING_VALUE: usize = 64 * 1024;
pub const DEPTH_MARKER: &str = "[truncated]";
pub const REDACTED: &str = "[redacted]";

/// True when a mapping key must never reach a frame or the event log.
pub fn is_secret_key(key: &str) -> bool {
    let normalized = key.to_lowercase();
    if SECRET_EXACT.contains(&normalized.as_str()) {
        return true;
    }
    // Camel boundary: insert a separator between [a-z0-9] and [A-Z], then
    // split on any non-alphanumeric run (Python _CAMEL_BOUNDARY + _SPLIT).
    let mut spaced = String::with_capacity(key.len() + 4);
    let mut prev: Option<char> = None;
    for ch in key.chars() {
        if let Some(p) = prev {
            if (p.is_ascii_lowercase() || p.is_ascii_digit()) && ch.is_ascii_uppercase() {
                spaced.push('_');
            }
        }
        spaced.push(ch);
        prev = Some(ch);
    }
    spaced
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|part| !part.is_empty())
        .any(|part| SECRET_PART.contains(&part.to_lowercase().as_str()))
}

/// Recursively strip secret-like keys and redact secret-looking strings.
pub fn sanitize(value: &Value) -> Value {
    fn walk(item: &Value, depth: usize) -> Value {
        if depth > MAX_SANITIZE_DEPTH {
            return Value::String(DEPTH_MARKER.to_string());
        }
        match item {
            Value::Object(map) => Value::Object(
                map.iter()
                    .filter(|(key, _)| !is_secret_key(key))
                    .map(|(key, child)| (key.clone(), walk(child, depth + 1)))
                    .collect(),
            ),
            Value::Array(items) => {
                Value::Array(items.iter().map(|child| walk(child, depth + 1)).collect())
            }
            Value::String(text) => Value::String(redact_text_with_limit(text, MAX_STRING_VALUE)),
            other => other.clone(),
        }
    }
    walk(value, 0)
}

const SECRET_WORDS: &str = concat!(
    "authorization|api[_-]?key|apikey|access[_-]?token|refresh[_-]?token|",
    "token|secret|password|passwd|pwd|passphrase|cookie|credential|jwt"
);

struct Patterns {
    quoted_prefix: Regex,
    bearer: Regex,
    assignment: Regex,
    url_userinfo: Regex,
    credential_prefix: Regex,
    aws_key: Regex,
    jwt: Regex,
    hex_token: Regex,
}

fn patterns() -> &'static Patterns {
    static PATTERNS: OnceLock<Patterns> = OnceLock::new();
    PATTERNS.get_or_init(|| Patterns {
        // Python _QUOTED_ASSIGNMENT uses a backreference for the closing
        // quote, which the `regex` crate does not support; the prefix is
        // matched here and the closing quote is found manually (first
        // occurrence == Python's non-greedy `.*?`).
        quoted_prefix: Regex::new(&format!(r#"(?i)\b({SECRET_WORDS})\b\s*[:=]\s*(["'])"#))
            .expect("quoted assignment pattern"),
        bearer: Regex::new(r"(?i)\b(bearer)\s+([A-Za-z0-9._~+/=-]+)").expect("bearer"),
        assignment: Regex::new(&format!(
            r#"(?i)\b({SECRET_WORDS})\b(\s*[:=]\s*|[\s]+)(["']?)([^\s"',;]+)"#
        ))
        .expect("assignment"),
        url_userinfo: Regex::new(r"(?i)\b([a-z][a-z0-9+.-]*://)([^/@\s]+)@").expect("url userinfo"),
        credential_prefix: Regex::new(
            r"\b(?:sk|mgst|glpat|gh[pousr]|xox[baprs]|AKIA|ASIA)[-_][A-Za-z0-9_-]{12,}\b",
        )
        .expect("credential prefix"),
        aws_key: Regex::new(r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b").expect("aws key"),
        jwt: Regex::new(r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b")
            .expect("jwt"),
        hex_token: Regex::new(r"\b[A-Fa-f0-9]{32,}\b").expect("hex token"),
    })
}

/// Quoted assignments first: values may contain spaces, so consume the whole
/// quoted fragment before an unquoted pattern strips only its first word.
fn redact_quoted_assignments(text: &str, prefix: &Regex) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(caps) = prefix.captures(rest) {
        let whole = caps.get(0).expect("whole match");
        let word = caps.get(1).expect("secret word").as_str();
        let quote = caps.get(2).expect("quote").as_str();
        let after = &rest[whole.end()..];
        match after.find(quote) {
            Some(close) => {
                out.push_str(&rest[..whole.start()]);
                out.push_str(word);
                out.push('=');
                out.push_str(quote);
                out.push_str(REDACTED);
                out.push_str(quote);
                rest = &after[close + quote.len()..];
            }
            None => {
                // Unterminated quote: Python's pattern would not match here;
                // emit up to the end of this prefix and keep scanning after it.
                out.push_str(&rest[..whole.end()]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Scrub credential-looking fragments from user-visible free text.
///
/// Deliberately conservative: removes the common ways a token or cookie
/// appears on a command line while leaving the command and path readable.
/// Bearer and quoted assignments run before generic `key=value` matching:
/// otherwise `Authorization: Bearer abc` would drop only the word `Bearer`
/// and leave the token itself in the clear. Truncates to `limit` chars.
pub fn redact_text_with_limit(value: &str, limit: usize) -> String {
    let p = patterns();
    let mut text = redact_quoted_assignments(value, &p.quoted_prefix);
    text = p.bearer.replace_all(&text, "$1 [redacted]").into_owned();
    text = p
        .assignment
        .replace_all(&text, "$1$2$3[redacted]")
        .into_owned();
    text = p
        .url_userinfo
        .replace_all(&text, "$1[redacted]@")
        .into_owned();
    text = p
        .credential_prefix
        .replace_all(&text, REDACTED)
        .into_owned();
    text = p.aws_key.replace_all(&text, REDACTED).into_owned();
    text = p.jwt.replace_all(&text, REDACTED).into_owned();
    text = p.hex_token.replace_all(&text, REDACTED).into_owned();
    text.chars().take(limit).collect()
}

/// [`redact_text_with_limit`] with Python's default limit of 4000 chars.
pub fn redact_text(value: &str) -> String {
    redact_text_with_limit(value, 4000)
}

/// The exact key sets, exposed for parity checks by sibling crates.
pub fn secret_exact_keys() -> HashSet<&'static str> {
    SECRET_EXACT.iter().copied().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redact_removes_credential_patterns() {
        // Ported from test_agent08_workflow.py parametrize cases.
        let cases: &[(&str, &str)] = &[
            ("Authorization: Bearer abcdef1234567890", "abcdef1234567890"),
            ("token: 'a secret with spaces'", "a secret with spaces"),
            ("AWS key AKIAIOSFODNN7EXAMPLE", "AKIAIOSFODNN7EXAMPLE"),
            ("api_key=sk-1234567890abcdef", "sk-1234567890abcdef"),
            ("https://user:hunter2@example.com/x", "hunter2"),
            ("cookie: session=abcdef", "session=abcdef"),
            (
                "jwt eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.signaturepart",
                "eyJhbGciOiJIUzI1NiJ9",
            ),
            (
                "digest 0123456789abcdef0123456789abcdef",
                "0123456789abcdef0123456789abcdef",
            ),
        ];
        for (text, secret) in cases {
            let redacted = redact_text(text);
            assert!(!redacted.contains(secret), "{text:?} -> {redacted:?}");
            assert!(redacted.contains(REDACTED), "{text:?} -> {redacted:?}");
        }
    }

    #[test]
    fn redact_keeps_benign_text_and_exact_shape() {
        assert_eq!(redact_text("write a.txt"), "write a.txt");
        assert_eq!(
            redact_text("Authorization: Bearer abcdef1234567890"),
            "Authorization: [redacted] [redacted]"
        );
        assert_eq!(redact_text("token='a b c' done"), "token='[redacted]' done");
        assert_eq!(redact_text("monkey see"), "monkey see");
    }

    #[test]
    fn redact_truncates_to_limit_chars() {
        assert_eq!(redact_text_with_limit("abcdef", 3), "abc");
    }

    #[test]
    fn sanitize_redacts_values_and_drops_secret_keys() {
        // Port of test_sanitize_redacts_string_values_and_new_secret_keys.
        let result = sanitize(&json!({
            "note": "Authorization: Bearer abcdef1234567890",
            "api_key": "drop",
            "myJwtValue": "drop",
            "monkey": "keep",
            "nested": [{"password": "drop", "id": 7}],
        }));
        assert_eq!(
            result,
            json!({
                "note": "Authorization: [redacted] [redacted]",
                "monkey": "keep",
                "nested": [{"id": 7}],
            })
        );
        assert!(is_secret_key("jwt"));
        assert!(is_secret_key("myPassphrase"));
        assert!(is_secret_key("mySecretValue"));
        assert!(is_secret_key("access_token"));
        assert!(is_secret_key("X-API-Key"));
        assert!(!is_secret_key("keyboard"));
        assert!(!is_secret_key("tokenize"));
        assert!(!is_secret_key("monkey"));
    }

    #[test]
    fn sanitize_is_depth_bounded_and_preserves_shared_shape() {
        let mut deep = json!({});
        let mut cursor = &mut deep;
        for _ in 0..200 {
            *cursor = json!({"next": {}});
            cursor = cursor.get_mut("next").unwrap();
        }
        assert!(sanitize(&deep).to_string().contains(DEPTH_MARKER));
        let shared = json!({"a": {"id": 1}, "b": {"id": 1}});
        assert_eq!(sanitize(&shared), shared);
    }
}
