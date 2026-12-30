//! Core value types shared by every engine, adapter and router.
//!
//! Port of `src/muse_cli_bridge/models.py`. The Python dataclasses are
//! frozen; the Rust structs are plain owned values (clone to share).

use std::collections::BTreeSet;
use std::pin::Pin;

use async_trait::async_trait;
use futures::Stream;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::errors::BridgeError;

/// The three engines, in credential-discovery (doctor) order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineKind {
    /// Muse Code (`muse` CLI, Meta account) — explicit opt-in only.
    Official,
    /// muse.ai personal agent over the Noise-XX gateway — the default.
    Noise,
    /// Optional CDP engine reusing a muse-bridge checkout (media/multi-account).
    Cdp,
}

impl EngineKind {
    /// Doctor / credential-discovery order (Python `_PATH_SPECS`).
    pub const ALL: [EngineKind; 3] = [EngineKind::Official, EngineKind::Noise, EngineKind::Cdp];

    /// Router construction order (Python `_all_engines`): noise first.
    pub const ROUTER_ORDER: [EngineKind; 3] =
        [EngineKind::Noise, EngineKind::Cdp, EngineKind::Official];

    pub fn as_str(self) -> &'static str {
        match self {
            EngineKind::Official => "official",
            EngineKind::Noise => "noise",
            EngineKind::Cdp => "cdp",
        }
    }

    pub fn parse(name: &str) -> Option<EngineKind> {
        match name {
            "official" => Some(EngineKind::Official),
            "noise" => Some(EngineKind::Noise),
            "cdp" => Some(EngineKind::Cdp),
            _ => None,
        }
    }

    /// Capability strings exactly as the Python engines advertise them.
    pub fn capabilities(self) -> BTreeSet<&'static str> {
        let caps: &[&str] = match self {
            EngineKind::Official => &["code", "chat"],
            EngineKind::Noise => &["chat", "code", "goals", "ideas", "feed", "sessions"],
            EngineKind::Cdp => &["chat", "image", "video", "multi_account"],
        };
        caps.iter().copied().collect()
    }
}

impl std::fmt::Display for EngineKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Discriminant of a [`Chunk`] (Python `Chunk.kind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkKind {
    TextDelta,
    ToolCall,
    Usage,
    Activity,
    Final,
    Error,
}

impl ChunkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ChunkKind::TextDelta => "text_delta",
            ChunkKind::ToolCall => "tool_call",
            ChunkKind::Usage => "usage",
            ChunkKind::Activity => "activity",
            ChunkKind::Final => "final",
            ChunkKind::Error => "error",
        }
    }

    pub fn parse(name: &str) -> Option<ChunkKind> {
        match name {
            "text_delta" => Some(ChunkKind::TextDelta),
            "tool_call" => Some(ChunkKind::ToolCall),
            "usage" => Some(ChunkKind::Usage),
            "activity" => Some(ChunkKind::Activity),
            "final" => Some(ChunkKind::Final),
            "error" => Some(ChunkKind::Error),
            _ => None,
        }
    }
}

/// One item of a streamed chat response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chunk {
    pub kind: ChunkKind,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub data: Value,
}

impl Chunk {
    pub fn new(kind: ChunkKind) -> Self {
        Chunk {
            kind,
            text: String::new(),
            data: Value::Object(Default::default()),
        }
    }

    pub fn text_delta(text: impl Into<String>) -> Self {
        Chunk {
            kind: ChunkKind::TextDelta,
            text: text.into(),
            data: Value::Object(Default::default()),
        }
    }

    pub fn final_text(text: impl Into<String>) -> Self {
        Chunk {
            kind: ChunkKind::Final,
            text: text.into(),
            data: Value::Object(Default::default()),
        }
    }

    pub fn with_data(mut self, data: Value) -> Self {
        self.data = data;
        self
    }
}

/// Engine-agnostic chat request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    pub messages: Vec<Value>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_stream")]
    pub stream: bool,
    #[serde(default)]
    pub tools: Option<Vec<Value>>,
    /// Explicit engine selection (`--engine`); the router never overrides it.
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    /// TUI `open` selection. Engines that support conversations (Noise) pass
    /// it to the gateway; others ignore it.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Local path *references* from the composer. No file contents are read
    /// or uploaded by the bridge; engines may include them as prompt context.
    #[serde(default)]
    pub attachments: Vec<String>,
    /// Stable client/conversation identity (OpenAI `user`, Anthropic
    /// `metadata.user_id`, scoped by the HTTP layer with the client
    /// key id). Feeds the conversation key that pins one conversation
    /// to one pooled Noise connection/session.
    #[serde(default)]
    pub user: Option<String>,
    /// Whether this request may fall into the dedicated brain session
    /// (DeskDive). Client-key requests set this false so they can
    /// never hijack the resident brain conversation.
    #[serde(default = "default_true")]
    pub dedicated_ok: bool,
}

fn default_true() -> bool {
    true
}

fn default_stream() -> bool {
    true
}

impl ChatRequest {
    pub fn new(messages: Vec<Value>) -> Self {
        ChatRequest {
            messages,
            model: None,
            stream: true,
            tools: None,
            engine: None,
            workspace: None,
            session_id: None,
            attachments: Vec::new(),
            user: None,
            dedicated_ok: true,
        }
    }

    /// One user message, the shape `exec`/`route` build.
    pub fn user_prompt(prompt: impl Into<String>) -> Self {
        ChatRequest::new(vec![serde_json::json!({
            "role": "user",
            "content": prompt.into(),
        })])
    }
}

impl Default for ChatRequest {
    fn default() -> Self {
        ChatRequest::new(Vec::new())
    }
}

/// Health probe outcome (Python `Health.status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Ok,
    MissingAuth,
    Unavailable,
    Degraded,
}

impl HealthStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            HealthStatus::Ok => "ok",
            HealthStatus::MissingAuth => "missing_auth",
            HealthStatus::Unavailable => "unavailable",
            HealthStatus::Degraded => "degraded",
        }
    }
}

impl std::fmt::Display for HealthStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of an engine health probe. No secrets, ever.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Health {
    pub status: HealthStatus,
    #[serde(default)]
    pub detail: String,
}

impl Health {
    pub fn new(status: HealthStatus) -> Self {
        Health {
            status,
            detail: String::new(),
        }
    }

    pub fn with_detail(status: HealthStatus, detail: impl Into<String>) -> Self {
        Health {
            status,
            detail: detail.into(),
        }
    }

    pub fn ok() -> Self {
        Health::new(HealthStatus::Ok)
    }
}

/// A boxed stream of chunks; an `Err` item is the Rust spelling of an
/// engine raising mid-stream (the router falls back on it).
pub type ChunkStream = Pin<Box<dyn Stream<Item = Result<Chunk, BridgeError>> + Send>>;

/// Interface every upstream engine implements (Python `Engine` protocol).
#[async_trait]
pub trait Engine: Send + Sync {
    fn name(&self) -> &str;

    fn capabilities(&self) -> BTreeSet<String> {
        BTreeSet::new()
    }

    async fn health(&self) -> Health;

    fn chat(&self, req: ChatRequest) -> ChunkStream;

    async fn close(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_types_match_python_defaults() {
        // Port of test_auth.py::test_core_types_are_frozen_and_typed.
        assert_eq!(Chunk::text_delta("hi").text, "hi");
        assert!(ChatRequest::new(vec![]).stream);
        assert_eq!(Health::ok().status, HealthStatus::Ok);
        assert_eq!(Health::ok().detail, "");
    }

    #[test]
    fn engine_kinds_round_trip_and_capabilities() {
        for kind in EngineKind::ALL {
            assert_eq!(EngineKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(EngineKind::parse("muse"), None);
        assert!(EngineKind::Noise.capabilities().contains("goals"));
        assert!(EngineKind::Cdp.capabilities().contains("image"));
        assert!(!EngineKind::Official.capabilities().contains("image"));
    }

    #[test]
    fn chunk_kinds_round_trip() {
        for name in [
            "text_delta",
            "tool_call",
            "usage",
            "activity",
            "final",
            "error",
        ] {
            assert_eq!(ChunkKind::parse(name).unwrap().as_str(), name);
        }
    }
}
