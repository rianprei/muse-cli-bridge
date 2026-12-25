//! Shared secret filter (parity: `sanitize.py`, reduced to JSON values).
//!
//! A key is dropped when it is credential-bearing as a whole (`api_key`,
//! `X-API-Key`, `key`) or when one of its camel-case / separator-delimited
//! components is (`mySecretValue`, `access_token`). Whole components avoid
//! over-blocking benign names such as `monkey`, `keyboard` and `tokenize`.
//! String values pass through [`redact_text`]. Traversal is depth-bounded.

use std::sync::OnceLock;

use regex::Regex;
use serde_json::{Map, Value};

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
const MAX_DEPTH: usize = 32;
const MAX_STRING_VALUE: usize = 64 * 1024;

/// True when a mapping key must never reach a frame or the event log.
pub fn is_secret_key(key: &str) -> bool {
    let normalized = key.to_lowercase();
    if SECRET_EXACT.contains(&normalized.as_str()) {
        return true;
    }
    // Split on camel-case boundaries and non-alphanumerics.
    let mut spaced = String::with_capacity(key.len() + 4);
    let mut prev_lower_or_digit = false;
    for ch in key.chars() {
        if ch.is_ascii_uppercase() && prev_lower_or_digit {
            spaced.push('_');
        }
        prev_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        spaced.push(ch);
    }
    spaced
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|p| !p.is_empty())
        .any(|part| SECRET_PART.contains(&part.to_lowercase().as_str()))
}

fn patterns() -> &'static Vec<(Regex, &'static str)> {
    static PATTERNS: OnceLock<Vec<(Regex, &'static str)>> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let words = "authorization|api[_-]?key|apikey|access[_-]?token|refresh[_-]?token|token|secret|password|passwd|pwd|passphrase|cookie|credential|jwt";
        let specs: Vec<(String, &'static str)> = vec![
            // Quoted assignments first: values may contain spaces.
            (format!(r#"(?i)\b({words})\b\s*[:=]\s*([\"'])(.*?)\2"#), "$1=$2[redacted]$2"),
            (r"(?i)\b(bearer)\s+([A-Za-z0-9._~+/=-]+)".into(), "$1 [redacted]"),
            (
                format!(r#"(?i)\b({words})\b(\s*[:=]\s*|[\s]+)([\"']?)([^\s\"',;]+)"#),
                "$1$2$3[redacted]",
            ),
            (r"(?i)\b([a-z][a-z0-9+.-]*://)([^/@\s]+)@".into(), "$1[redacted]@"),
            (
                r"\b(?:sk|mgst|glpat|gh[pousr]|xox[baprs]|AKIA|ASIA)[-_][A-Za-z0-9_-]{12,}\b".into(),
                "[redacted]",
            ),
            (r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b".into(), "[redacted]"),
            (r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b".into(), "[redacted]"),
            (r"\b[A-Fa-f0-9]{32,}\b".into(), "[redacted]"),
        ];
        specs
            .into_iter()
            .filter_map(|(pat, rep)| Regex::new(&pat).ok().map(|re| (re, rep)))
            .collect()
    })
}

/// Scrub credential-looking fragments from user-visible free text.
pub fn redact_text(value: &str) -> String {
    redact_text_limit(value, 4000)
}

pub(crate) fn redact_text_limit(value: &str, limit: usize) -> String {
    let mut text = value.to_string();
    for (re, replacement) in patterns() {
        text = re.replace_all(&text, *replacement).into_owned();
    }
    if text.len() > limit {
        let mut end = limit;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
    }
    text
}

/// Recursively strip secret-like keys and redact secret-looking strings.
pub fn sanitize(value: &Value) -> Value {
    fn walk(item: &Value, depth: usize) -> Value {
        if depth > MAX_DEPTH {
            return Value::String("[truncated]".into());
        }
        match item {
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, child) in map {
                    if !is_secret_key(key) {
                        out.insert(key.clone(), walk(child, depth + 1));
                    }
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(|c| walk(c, depth + 1)).collect()),
            Value::String(s) => Value::String(redact_text_limit(s, MAX_STRING_VALUE)),
            other => other.clone(),
        }
    }
    walk(value, 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn secret_keys_dropped_benign_kept() {
        for key in [
            "api_key",
            "X-API-Key",
            "access_token",
            "mySecretValue",
            "key",
            "auth",
        ] {
            assert!(is_secret_key(key), "{key}");
        }
        for key in ["monkey", "keyboard", "tokenize", "message", "method"] {
            assert!(!is_secret_key(key), "{key}");
        }
        let out = sanitize(&json!({"a": {"token": "x", "keep": 1}, "list": [{"password": "y"}]}));
        assert_eq!(out, json!({"a": {"keep": 1}, "list": [{}]}));
    }

    #[test]
    fn redact_text_scrubs_credentials() {
        assert!(!redact_text("Authorization: Bearer abc.def-123").contains("abc.def"));
        assert!(!redact_text("api_key=supersecretvalue").contains("supersecretvalue"));
        assert!(!redact_text("https://user:pass@example.com/x").contains("user:pass"));
        assert_eq!(redact_text("hello world"), "hello world");
    }
}
