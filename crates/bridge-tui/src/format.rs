//! Pure formatting/sanitising helpers ported from `format.ts`, `store.ts`
//! and `web.ts`. No I/O; every function is unit-testable.

use crate::protocol::{DeviceApproval, Message, Role};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use unicode_width::UnicodeWidthChar;

pub fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| UnicodeWidthChar::width(c).unwrap_or(0))
        .sum()
}

/// Cut to at most `n` display cells, ending with an ellipsis when cut.
pub fn truncate(s: &str, n: usize) -> String {
    if n == 0 {
        return String::new();
    }
    if display_width(s) <= n {
        return s.to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for ch in s.chars() {
        let cw = UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > n - 1 {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

pub fn pad_end(s: &str, n: usize) -> String {
    let w = display_width(s);
    if w >= n {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(n - w))
    }
}

/// Flatten markdown-ish text to one printable line (list previews).
pub fn one_line(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '`' | '*' | '_' | '#' | '>' => {}
            '[' => {
                // [label](url) -> label; a bare [ stays.
                let mut label = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == ']' {
                        closed = true;
                        break;
                    }
                    label.push(c);
                }
                if closed && chars.peek() == Some(&'(') {
                    chars.next();
                    for c in chars.by_ref() {
                        if c == ')' {
                            break;
                        }
                    }
                    out.push_str(&label);
                } else {
                    out.push('[');
                    out.push_str(&label);
                    if closed {
                        out.push(']');
                    }
                }
            }
            c if c.is_whitespace() => out.push(' '),
            c => out.push(c),
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub fn host(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let h = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    h.strip_prefix("www.").unwrap_or(h).to_string()
}

pub fn file_name(path: &str) -> String {
    let clean = path.split('?').next().unwrap_or(path).trim_end_matches('/');
    let name = clean.rsplit('/').next().unwrap_or(clean);
    if name.is_empty() {
        "file".to_string()
    } else {
        name.to_string()
    }
}

pub fn bytes(n: Option<u64>) -> String {
    match n {
        None => String::new(),
        Some(n) if n < 1024 => format!("{n} B"),
        Some(n) if n < 1024 * 1024 => format!("{:.0} KB", n as f64 / 1024.0),
        Some(n) => format!("{:.1} MB", n as f64 / 1024.0 / 1024.0),
    }
}

pub fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

/// Local-offset datetime for a unix-ms timestamp (pure-Rust `time` crate;
/// falls back to UTC when the local offset cannot be determined).
fn local_dt(ms: i64) -> Option<time::OffsetDateTime> {
    let dt = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000).ok()?;
    let offset = time::UtcOffset::local_offset_at(dt).unwrap_or(time::UtcOffset::UTC);
    Some(dt.to_offset(offset))
}

/// Local clock `h:mm AM` for a message timestamp; empty when unknown.
pub fn clock(ms: i64) -> String {
    if ms == 0 {
        return String::new();
    }
    match local_dt(ms) {
        Some(dt) => {
            let (h12, ampm) = match dt.hour() {
                0 => (12, "AM"),
                1..=11 => (dt.hour(), "AM"),
                12 => (12, "PM"),
                h => (h - 12, "PM"),
            };
            format!("{h12}:{:02} {ampm}", dt.minute())
        }
        None => String::new(),
    }
}

/// Relative age for the chat list: now / 5m / 3h / 2d / 1w / date.
pub fn ago(ms: i64, now_ms: i64) -> String {
    if ms == 0 {
        return String::new();
    }
    let s = ((now_ms - ms).max(0) as f64 / 1000.0).round() as i64;
    if s < 45 {
        return "now".to_string();
    }
    let m = (s as f64 / 60.0).round() as i64;
    if m < 60 {
        return format!("{m}m");
    }
    let h = (m as f64 / 60.0).round() as i64;
    if h < 24 {
        return format!("{h}h");
    }
    let d = (h as f64 / 24.0).round() as i64;
    if d < 7 {
        return format!("{d}d");
    }
    let w = (d as f64 / 7.0).round() as i64;
    if w < 5 {
        return format!("{w}w");
    }
    match local_dt(ms) {
        Some(dt) => format!("{} {}", MONTHS_EN[(dt.month() as usize) - 1], dt.day()),
        None => String::new(),
    }
}

const MONTHS_EN: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTHS_PT: [&str; 12] = [
    "Jan", "Fev", "Mar", "Abr", "Mai", "Jun", "Jul", "Ago", "Set", "Out", "Nov", "Dez",
];
const WEEKDAYS_PT: [&str; 7] = [
    "segunda-feira",
    "terça-feira",
    "quarta-feira",
    "quinta-feira",
    "sexta-feira",
    "sábado",
    "domingo",
];

/// Web-style group header: Hoje / Ontem / weekday / "Nov 21" (`web.ts`).
pub fn web_day_label(ms: i64, now_ms: i64) -> String {
    if ms == 0 {
        return String::new();
    }
    let Some(local) = local_dt(ms) else {
        return String::new();
    };
    let now = local_dt(now_ms).unwrap_or(local);
    let diff = (now.date() - local.date()).whole_days();
    match diff {
        0 => "Hoje".to_string(),
        1 => "Ontem".to_string(),
        2..=6 => WEEKDAYS_PT[local.weekday().number_days_from_monday() as usize].to_string(),
        _ => {
            let base = format!(
                "{} {}",
                MONTHS_PT[(local.month() as usize) - 1],
                local.day()
            );
            if local.year() == now.year() {
                base
            } else {
                format!("{base} {}", local.year())
            }
        }
    }
}

/// Subsequence match with bonuses for word starts and adjacency. -1 = no match.
pub fn fuzzy_score(query: &str, target: &str) -> f64 {
    let q = query.to_lowercase();
    let q = q.trim();
    if q.is_empty() {
        return 0.0;
    }
    let t = target.to_lowercase();
    if let Some(at) = t.find(q) {
        return 1000.0 - at as f64 * 2.0 - t.chars().count() as f64 * 0.1;
    }
    let tchars: Vec<char> = t.chars().collect();
    let mut score = 0.0f64;
    let mut ti = 0usize;
    let mut prev: i64 = -2;
    for ch in q.chars() {
        if ch == ' ' {
            continue;
        }
        let mut found: Option<usize> = None;
        while ti < tchars.len() {
            if tchars[ti] == ch {
                found = Some(ti);
                break;
            }
            ti += 1;
        }
        let Some(found) = found else { return -1.0 };
        score += if found as i64 == prev + 1 { 8.0 } else { 1.0 };
        if found == 0 || matches!(tchars[found - 1], ' ' | '-' | '_' | '/') {
            score += 6.0;
        }
        prev = found as i64;
        ti = found + 1;
    }
    score - tchars.len() as f64 * 0.05
}

/// Flatten a bridge-supplied detail into one safe, printable line: strips
/// ANSI escapes, control characters and bidi overrides (`store.ts`).
pub fn safe_detail(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\u{1b}' => {
                // CSI ... final byte, or OSC ... BEL / ST.
                match chars.peek() {
                    Some('[') => {
                        chars.next();
                        for c in chars.by_ref() {
                            if ('\u{40}'..='\u{7e}').contains(&c) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        chars.next();
                        let mut prev = '\0';
                        for c in chars.by_ref() {
                            if c == '\u{7}' || (prev == '\u{1b}' && c == '\\') {
                                break;
                            }
                            prev = c;
                        }
                    }
                    _ => {}
                }
            }
            c if (c as u32) < 0x20 || (0x7f..=0x9f).contains(&(c as u32)) => out.push(' '),
            '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {}
            '\u{2028}' | '\u{2029}' => out.push(' '),
            c => out.push(c),
        }
    }
    let collapsed = out.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(max).collect()
}

/// Upper bound on rows rendered in the Aprovações panel.
pub const MAX_VISIBLE_APPROVALS: usize = 50;

/// Turn a `device_approvals` reply into renderable rows. Malformed rows,
/// duplicates and already-decided records are dropped (`store.ts`).
pub fn normalize_approvals(
    value: &Value,
    decided: &HashSet<String>,
    max: usize,
) -> Vec<DeviceApproval> {
    let Some(rows) = value.get("approvals").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for row in rows {
        let Some(id) = row.get("approval_id").and_then(|v| v.as_str()) else {
            continue;
        };
        if id.trim().is_empty() || seen.contains(id) || decided.contains(id) {
            continue;
        }
        if let Some(status) = row.get("status") {
            if status.as_str() != Some("pending") {
                continue;
            }
        }
        seen.insert(id.to_string());
        out.push(DeviceApproval {
            approval_id: id.to_string(),
            action: safe_detail(
                row.get("action").and_then(|v| v.as_str()).unwrap_or(""),
                120,
            ),
            detail: safe_detail(
                row.get("detail").and_then(|v| v.as_str()).unwrap_or(""),
                4000,
            ),
        });
        if out.len() >= max {
            break;
        }
    }
    out
}

pub fn without_approval(rows: &[DeviceApproval], id: &str) -> Vec<DeviceApproval> {
    rows.iter()
        .filter(|r| r.approval_id != id)
        .cloned()
        .collect()
}

pub fn clamp_index(i: i64, length: usize) -> usize {
    if length == 0 {
        0
    } else {
        i.clamp(0, length as i64 - 1) as usize
    }
}

/// 2s steady poll; 4/8/16/30s while it keeps failing (`store.ts`).
pub fn approval_poll_delay_ms(failures: u32) -> u64 {
    if failures == 0 {
        2000
    } else {
        (2000u64 * 2u64.pow(failures.min(4))).min(30_000)
    }
}

/// Insert or replace by seq, keep seq order; for a repeated card id keep
/// only the latest copy (`store.ts` mergeMessages).
pub fn merge_messages(list: &[Message], incoming: &[Message]) -> Vec<Message> {
    if incoming.is_empty() {
        return list.to_vec();
    }
    let mut by_seq: HashMap<i64, Message> = list.iter().map(|m| (m.seq, m.clone())).collect();
    for m in incoming {
        by_seq.insert(m.seq, m.clone());
    }
    let mut sorted: Vec<Message> = by_seq.into_values().collect();
    sorted.sort_by_key(|m| m.seq);
    let mut latest: HashMap<String, i64> = HashMap::new();
    for m in &sorted {
        if let Some(id) = m.card.as_ref().and_then(|c| c.id.as_ref()) {
            latest.insert(id.clone(), m.seq);
        }
    }
    if latest.is_empty() {
        sorted
    } else {
        sorted
            .into_iter()
            .filter(|m| match m.card.as_ref().and_then(|c| c.id.as_ref()) {
                Some(id) => latest.get(id) == Some(&m.seq),
                None => true,
            })
            .collect()
    }
}

/// The visible transcript as markdown, one speaker line per message.
pub fn transcript_markdown(messages: &[Message]) -> String {
    messages
        .iter()
        .filter(|m| !m.text.trim().is_empty())
        .map(|m| {
            format!(
                "{}: {}",
                if m.role == Role::User {
                    "**You**"
                } else {
                    "**Muse**"
                },
                m.text.trim()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Keep only path strings from a workspace response; ignore anything else.
pub fn read_workspace_roots(value: Option<&Value>) -> Vec<String> {
    match value.and_then(|v| v.as_array()) {
        Some(rows) => rows
            .iter()
            .filter_map(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .take(100)
            .map(|s| s.to_string())
            .collect(),
        None => Vec::new(),
    }
}

pub fn count_unread(value: &Value) -> Option<u64> {
    if let Some(n) = value.as_u64() {
        return Some(n);
    }
    let obj = value.as_object()?;
    for key in ["total", "unread", "count", "unread_count"] {
        if let Some(n) = obj.get(key).and_then(|v| v.as_u64()) {
            return Some(n);
        }
    }
    if let Some(counts) = obj.get("counts").and_then(|v| v.as_object()) {
        return Some(counts.values().filter_map(|v| v.as_u64()).sum());
    }
    None
}

/// Status-bar workspace count; `None` means the bridge has not answered yet.
pub fn workspace_count_label(count: Option<usize>) -> String {
    match count {
        None => "workspaces indisponíveis".to_string(),
        Some(n) => format!("{n} {}", if n == 1 { "workspace" } else { "workspaces" }),
    }
}

pub fn tasks_scheduled_label(count: Option<usize>) -> String {
    match count {
        None => "Tarefas programadas indisponíveis".to_string(),
        Some(n) => format!(
            "{n} {}",
            if n == 1 {
                "tarefa programada"
            } else {
                "tarefas programadas"
            }
        ),
    }
}

/// Pull a short, secret-free status string out of a `feed.status` reply.
pub fn heartbeat_detail(value: &Value) -> Option<String> {
    let body = value.get("body").filter(|v| v.is_object()).unwrap_or(value);
    let result = body.get("result").filter(|v| v.is_object()).unwrap_or(body);
    for source in [result, body] {
        for key in [
            "heartbeat",
            "heartbeat_status",
            "status",
            "next_run",
            "interval",
            "schedule",
        ] {
            match source.get(key) {
                Some(Value::String(s)) if !s.trim().is_empty() => {
                    return Some(s.trim().chars().take(80).collect())
                }
                Some(Value::Number(n)) => return Some(n.to_string()),
                Some(obj @ Value::Object(_)) => {
                    for inner in ["status", "state", "description", "interval", "next_run"] {
                        if let Some(s) = obj.get(inner).and_then(|v| v.as_str()) {
                            if !s.trim().is_empty() {
                                return Some(s.trim().chars().take(80).collect());
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }
    None
}

pub fn heartbeat_label(detail: Option<&str>) -> String {
    match detail {
        Some(d) => format!("Heartbeat {d}"),
        None => "Heartbeat indisponível".to_string(),
    }
}

/// Device ids are opaque; show just enough to tell two machines apart.
pub fn short_vm_id(vm_id: &str, max: usize) -> String {
    vm_id.chars().take(max).collect()
}

const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
pub fn spinner(tick: u64) -> &'static str {
    SPIN[(tick % SPIN.len() as u64) as usize]
}

/// Event-log wall clock: fixed-width UTC HH:MM:SS (`eventlog.tsx`).
pub fn event_time(ts: Option<f64>) -> String {
    match ts.and_then(|t| time::OffsetDateTime::from_unix_timestamp(t as i64).ok()) {
        Some(dt) => format!("{:02}:{:02}:{:02}", dt.hour(), dt.minute(), dt.second()),
        None => String::new(),
    }
}

/// Task schedule keys: "interval@6h", "daily@08:39:00", "runonce@...".
pub fn cadence(key: Option<&str>) -> String {
    let Some(key) = key.filter(|k| !k.is_empty()) else {
        return String::new();
    };
    let (kind, arg) = match key.split_once('@') {
        Some((k, a)) => (k, a),
        None => (key, ""),
    };
    match kind {
        "interval" => {
            let digits: String = arg.chars().take_while(|c| c.is_ascii_digit()).collect();
            let unit = arg[digits.len()..].chars().next();
            let name = match unit {
                Some('s') => "second",
                Some('m') => "minute",
                Some('h') => "hour",
                Some('d') => "day",
                Some('w') => "week",
                _ => return key.to_string(),
            };
            if digits == "1" {
                format!("Every {name}")
            } else {
                format!("Every {digits} {name}s")
            }
        }
        "daily" => {
            let parts: Vec<&str> = arg.split(':').collect();
            if parts.len() >= 2 {
                if let (Ok(h), Ok(m)) = (parts[0].parse::<u32>(), parts[1].parse::<u32>()) {
                    let (h12, ampm) = match h % 24 {
                        0 => (12, "AM"),
                        1..=11 => (h, "AM"),
                        12 => (12, "PM"),
                        h => (h - 12, "PM"),
                    };
                    return format!("Daily at {h12}:{m:02} {ampm}");
                }
            }
            key.to_string()
        }
        "runonce" => "Once".to_string(),
        _ => key.to_string(),
    }
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
