//! Bridge method names offered by the Ctrl+K command palette.
//!
//! Byte-for-byte the 53 names in `muse-tui/src/methods.ts` (24 upstream,
//! 22 surface/workflow, 7 local agent). The bridge side must answer exactly
//! this set; a test pins count, order and uniqueness.

pub const METHODS: [&str; 53] = [
    "connect",
    "login",
    "sessions",
    "open",
    "history",
    "send",
    "new_chat",
    "session_op",
    "status",
    "feed",
    "feed_react",
    "goals",
    "goal",
    "ideas",
    "idea",
    "idea_exec",
    "tasks",
    "task_runs",
    "email",
    "email_thread",
    "files",
    "download",
    "ping",
    "shutdown",
    "voices",
    "voice",
    "peers",
    "unread",
    "seen",
    "wake",
    "export_data",
    "task_run",
    "feed_prompt",
    "session_start",
    "session_rename",
    "session_pin",
    "session_unpin",
    "session_archive",
    "session_unarchive",
    "session_delete",
    "watch",
    "raw",
    "event_log",
    "replay",
    "plan",
    "grill",
    "request_approval",
    "approve",
    "background",
    "cancel_agent",
    "remember",
    "recall",
    "worktree",
];

/// Required params for palette methods that cannot work with `{}`.
pub fn required_params(method: &str) -> &'static [&'static str] {
    match method {
        "send" => &["text"],
        "open" => &["session_id"],
        "session_op" => &["op", "session_id"],
        "session_rename" | "session_pin" | "session_unpin" | "session_archive"
        | "session_unarchive" | "session_delete" => &["session_id"],
        "goal" | "idea" | "idea_exec" | "task_run" | "email_thread" => &["id"],
        "feed_react" => &["unit", "reaction"],
        "download" => &["path"],
        "raw" => &["method"],
        "event_log" => &["kind"],
        "plan" => &["prompt"],
        "grill" => &["plan_text"],
        "request_approval" => &["action", "detail"],
        "approve" => &["approval_id", "decision"],
        "background" => &["session", "prompt"],
        "cancel_agent" => &["agent_id"],
        "remember" => &["session", "text"],
        "recall" => &["session"],
        "worktree" => &["name"],
        _ => &[],
    }
}

/// Fixed, content-free message: never echo the rejected JSON back to the UI.
pub const INVALID_JSON_PARAMS: &str =
    "Invalid JSON params. Use a JSON object with the required fields.";

/// Methods gated behind the local approval modal before dispatch.
/// Mirrors `approve.tsx`: `raw` is gated unconditionally because only the
/// bridge knows whether the named route mutates.
pub fn is_mutating_method(method: &str, params: &serde_json::Value) -> bool {
    match method {
        "idea_exec" | "task_run" | "session_delete" | "download" | "raw" => true,
        "session_op" => params.get("op").and_then(|v| v.as_str()) == Some("delete"),
        _ => false,
    }
}

/// Content-free detail: parameter values may carry secrets, name only the method.
pub fn approval_detail(method: &str, params: &serde_json::Value) -> String {
    if method == "session_op" && params.get("op").and_then(|v| v.as_str()) == Some("delete") {
        "method=session_op op=delete".to_string()
    } else {
        format!("method={method}")
    }
}

/// Fuzzy filter over method names (`palette.tsx`): direct substring hits win
/// and keep declared order; otherwise a subsequence match is the fallback.
pub fn filter_methods<'a>(methods: &[&'a str], filter: &str) -> Vec<&'a str> {
    let q = filter.to_lowercase();
    let q = q.trim();
    if q.is_empty() {
        return methods.to_vec();
    }
    let mut direct = Vec::new();
    let mut fuzzy = Vec::new();
    for method in methods {
        let target = method.to_lowercase();
        if target.contains(q) {
            direct.push(*method);
            continue;
        }
        let mut at = 0usize;
        let mut matched = true;
        for ch in q.chars() {
            if ch == ' ' {
                continue;
            }
            match target[at..].find(ch) {
                Some(found) => at += found + ch.len_utf8(),
                None => {
                    matched = false;
                    break;
                }
            }
        }
        if matched {
            fuzzy.push(*method);
        }
    }
    direct.extend(fuzzy);
    direct
}
