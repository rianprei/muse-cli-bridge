//! Wire types for the TUI JSON-lines bridge (`muse-tui/src/protocol.ts`).
//! Everything is tolerant on read: unknown fields are ignored and missing
//! optional fields default, so a newer/older bridge still renders.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Chat {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default = "main_chat_title")]
    pub title: String,
}
fn main_chat_title() -> String {
    "main chat".to_string()
}
impl Chat {
    pub fn main() -> Self {
        Chat {
            session_id: None,
            title: main_chat_title(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Session {
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub is_thread: bool,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub updated_at_ms: i64,
    #[serde(default)]
    pub unread: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct FileRef {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub mime: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub byte_len: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Choice {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub selected: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Card {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    User,
    #[default]
    Assistant,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Message {
    #[serde(default)]
    pub seq: i64,
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub at_ms: i64,
    #[serde(default = "default_true")]
    pub r#final: bool,
    #[serde(default)]
    pub push: bool,
    #[serde(default)]
    pub files: Vec<FileRef>,
    #[serde(default)]
    pub choices: Vec<Choice>,
    #[serde(default)]
    pub card: Option<Card>,
    #[serde(default)]
    pub widget: bool,
}
fn default_true() -> bool {
    true
}
impl Message {
    pub fn new(seq: i64, role: Role, text: impl Into<String>, at_ms: i64) -> Self {
        Message {
            seq,
            id: format!("local-{seq}"),
            role,
            text: text.into(),
            at_ms,
            r#final: true,
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ConnectionState {
    #[serde(rename = "connecting")]
    #[default]
    Connecting,
    #[serde(rename = "online")]
    Online,
    #[serde(rename = "offline")]
    Offline,
    #[serde(rename = "auth_needed")]
    AuthNeeded,
}
impl ConnectionState {
    pub fn parse(s: &str) -> Self {
        match s {
            "online" => ConnectionState::Online,
            "offline" => ConnectionState::Offline,
            "auth_needed" => ConnectionState::AuthNeeded,
            _ => ConnectionState::Connecting,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            ConnectionState::Connecting => "connecting",
            ConnectionState::Online => "online",
            ConnectionState::Offline => "offline",
            ConnectionState::AuthNeeded => "auth_needed",
        }
    }
}

/// The three persisted device approval postures. Fail closed on read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ApprovalMode {
    #[serde(rename = "on-request")]
    #[default]
    OnRequest,
    #[serde(rename = "trusted")]
    Trusted,
    #[serde(rename = "auto")]
    Auto,
}
impl ApprovalMode {
    pub fn parse(value: Option<&Value>) -> Self {
        match value.and_then(|v| v.as_str()) {
            Some("trusted") => ApprovalMode::Trusted,
            Some("auto") => ApprovalMode::Auto,
            _ => ApprovalMode::OnRequest,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            ApprovalMode::OnRequest => "on-request",
            ApprovalMode::Trusted => "trusted",
            ApprovalMode::Auto => "auto",
        }
    }
    pub fn next(self) -> Self {
        match self {
            ApprovalMode::OnRequest => ApprovalMode::Trusted,
            ApprovalMode::Trusted => ApprovalMode::Auto,
            ApprovalMode::Auto => ApprovalMode::OnRequest,
        }
    }
    /// Explanation toast shown after a mode change (`web.ts`).
    pub fn toast(self) -> &'static str {
        match self {
            ApprovalMode::Trusted => "Modo confiável: ações dentro do workspace são aprovadas automaticamente. Fora do workspace, a aprovação continua necessária.",
            ApprovalMode::Auto => "Modo automático: comandos do dispositivo executam sem pedir aprovação.",
            ApprovalMode::OnRequest => "Aprovação sob demanda: cada ação pede confirmação.",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct FeedUnit {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub edition: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub reaction: Option<String>,
    #[serde(default)]
    pub emoji: Option<String>,
    #[serde(default)]
    pub kicker: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub why: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Goal {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub subtitle: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Idea {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub section: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Task {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub schedule: Option<String>,
    #[serde(default)]
    pub next_run: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct TaskRun {
    #[serde(default)]
    pub run_id: String,
    #[serde(default)]
    pub job_id: String,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub trigger: Option<String>,
    #[serde(default)]
    pub scheduled: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MailThread {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub messages: Option<u64>,
    #[serde(default)]
    pub last_from: Option<String>,
    #[serde(default)]
    pub last_date: Option<String>,
    #[serde(default)]
    pub preview: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct MailMessage {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub thread_id: Option<String>,
    #[serde(default)]
    pub direction: Option<String>,
    #[serde(default)]
    pub from: Option<String>,
    #[serde(default)]
    pub subject: Option<String>,
    #[serde(default)]
    pub date: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ChatFile {
    #[serde(flatten)]
    pub file: FileRef,
    #[serde(default)]
    pub seq: Option<i64>,
    #[serde(default)]
    pub message_id: Option<String>,
}

/// One audited row from the bridge event log (`{seq, ts, kind, payload}`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct EventRow {
    #[serde(default)]
    pub seq: i64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub payload: Value,
    #[serde(default)]
    pub session: Option<String>,
    /// Unix seconds; rendered as HH:MM:SS UTC in the timeline.
    #[serde(default)]
    pub ts: Option<f64>,
    #[serde(default)]
    pub at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct DeviceApproval {
    pub approval_id: String,
    #[serde(default)]
    pub action: String,
    #[serde(default)]
    pub detail: String,
}

/// Closed set of wire error kinds; unknown kinds fall back to `bridge`.
pub const ERROR_KINDS: [&str; 7] = [
    "auth",
    "not_found",
    "gateway",
    "timeout",
    "bad_request",
    "internal",
    "bridge",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BridgeError {
    pub kind: String,
    pub message: String,
    pub status: Option<i64>,
    pub code: Option<String>,
}
impl BridgeError {
    pub fn new(kind: &str, message: impl Into<String>) -> Self {
        BridgeError {
            kind: if ERROR_KINDS.contains(&kind) {
                kind.to_string()
            } else {
                "bridge".to_string()
            },
            message: message.into(),
            status: None,
            code: None,
        }
    }
    pub fn from_value(value: &Value) -> Self {
        let kind = value
            .get("kind")
            .and_then(|v| v.as_str())
            .unwrap_or("bridge");
        let mut err = BridgeError::new(
            kind,
            value
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("bridge error"),
        );
        err.status = value.get("status").and_then(|v| v.as_i64());
        err.code = value
            .get("code")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        err
    }
    pub fn stopped() -> Self {
        BridgeError::new("bridge", "the muse-cli bridge stopped")
    }
}
impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}
impl std::error::Error for BridgeError {}
