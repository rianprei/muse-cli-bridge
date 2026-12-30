//! Engine-agnostic chat types (parity: `models.py` + `errors.py`).

use std::fmt;
use std::pin::Pin;

use async_trait::async_trait;
use futures::stream::{self, Stream};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One streamed item; discriminated by `kind` exactly like the Python Chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChunkKind {
    TextDelta,
    ToolCall,
    Usage,
    Activity,
    Final,
    Error,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Chunk {
    pub kind: ChunkKind,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub data: Value,
}

impl Chunk {
    pub fn text_delta(text: impl Into<String>) -> Self {
        Self {
            kind: ChunkKind::TextDelta,
            text: text.into(),
            data: Value::Null,
        }
    }
    pub fn final_text(text: impl Into<String>) -> Self {
        Self {
            kind: ChunkKind::Final,
            text: text.into(),
            data: Value::Null,
        }
    }
    pub fn usage(data: Value) -> Self {
        Self {
            kind: ChunkKind::Usage,
            text: String::new(),
            data,
        }
    }
    pub fn tool_call(data: Value) -> Self {
        Self {
            kind: ChunkKind::ToolCall,
            text: String::new(),
            data,
        }
    }
    pub fn activity(data: Value) -> Self {
        Self {
            kind: ChunkKind::Activity,
            text: String::new(),
            data,
        }
    }
    pub fn error() -> Self {
        Self {
            kind: ChunkKind::Error,
            text: String::new(),
            data: Value::Null,
        }
    }
}

/// Engine-agnostic chat request (parity: `models.ChatRequest`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatRequest {
    pub messages: Vec<Value>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "default_stream")]
    pub stream: bool,
    #[serde(default)]
    pub tools: Option<Vec<Value>>,
    #[serde(default)]
    pub engine: Option<String>,
    #[serde(default)]
    pub workspace: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub attachments: Vec<String>,
    /// Stable client/conversation identity, scoped by the HTTP layer
    /// with the client key id (see bridge-core ChatRequest::user).
    #[serde(default)]
    pub user: Option<String>,
    /// False for client-key requests: never the dedicated brain.
    #[serde(default = "default_true")]
    pub dedicated_ok: bool,
}

fn default_true() -> bool {
    true
}

fn default_stream() -> bool {
    true
}

impl Default for ChatRequest {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HealthStatus {
    Ok,
    MissingAuth,
    Unavailable,
    Degraded,
}

impl HealthStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            HealthStatus::Ok => "ok",
            HealthStatus::MissingAuth => "missing_auth",
            HealthStatus::Unavailable => "unavailable",
            HealthStatus::Degraded => "degraded",
        }
    }
}

/// Engine health probe result. No secrets, ever.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Health {
    pub status: HealthStatus,
    pub detail: String,
}

impl Health {
    pub fn ok() -> Self {
        Self {
            status: HealthStatus::Ok,
            detail: String::new(),
        }
    }
    pub fn unavailable() -> Self {
        Self {
            status: HealthStatus::Unavailable,
            detail: String::new(),
        }
    }
}

/// Typed bridge error carrying only an HTTP status (parity: `errors.py`).
/// The message is deliberately not stored: upstream exception text can carry
/// credential values, so adapters map the status to a fixed message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EngineError {
    pub status_code: u16,
}

impl EngineError {
    pub fn with_status(status_code: u16) -> Self {
        Self { status_code }
    }
    pub fn internal() -> Self {
        Self { status_code: 500 }
    }
    pub fn missing_auth() -> Self {
        Self { status_code: 401 }
    }
    pub fn unavailable() -> Self {
        Self { status_code: 503 }
    }
    pub fn all_engines_failed() -> Self {
        Self { status_code: 502 }
    }
    /// Fixed, secret-free message keyed by status (HTTP surface mapping).
    pub fn safe_message(&self) -> &'static str {
        match self.status_code {
            503 => "engine unavailable: authentication required",
            502 => "all engines failed",
            _ => "internal error",
        }
    }
    /// MCP mapping: 401 also reads as authentication required there.
    pub fn safe_message_mcp(&self) -> &'static str {
        match self.status_code {
            401 | 503 => "engine unavailable: authentication required",
            502 => "all engines failed",
            _ => "internal error",
        }
    }
}

impl fmt::Display for EngineError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "engine error ({})", self.status_code)
    }
}
impl std::error::Error for EngineError {}

pub type ChunkStream = Pin<Box<dyn Stream<Item = Result<Chunk, EngineError>> + Send>>;

/// Local engine trait: the binary crate injects the real router; tests
/// inject [`FakeEngine`]. Dropping the returned stream must signal the
/// engine to stop generating (the Python `aclose()` invariant).
#[async_trait]
pub trait ChatEngine: Send + Sync {
    fn name(&self) -> &str {
        "muse"
    }
    async fn health(&self) -> Health {
        Health::ok()
    }
    async fn stream(&self, req: ChatRequest) -> Result<ChunkStream, EngineError>;
}

/// Deterministic fake engine for tests and offline wiring checks.
#[derive(Debug, Clone, Default)]
pub struct FakeEngine {
    pub chunks: Vec<Chunk>,
    pub error_status: Option<u16>,
    pub health_status: Option<HealthStatus>,
}

impl FakeEngine {
    pub fn new(chunks: Vec<Chunk>) -> Self {
        Self {
            chunks,
            error_status: None,
            health_status: None,
        }
    }
    pub fn text(text: impl Into<String>) -> Self {
        let text = text.into();
        Self::new(vec![
            Chunk::text_delta(text.clone()),
            Chunk::final_text(text),
        ])
    }
    pub fn failing(status_code: u16) -> Self {
        Self {
            chunks: Vec::new(),
            error_status: Some(status_code),
            health_status: None,
        }
    }
}

#[async_trait]
impl ChatEngine for FakeEngine {
    fn name(&self) -> &str {
        "fake"
    }
    async fn health(&self) -> Health {
        match self.health_status {
            Some(status) => Health {
                status,
                detail: String::new(),
            },
            None => Health::ok(),
        }
    }
    async fn stream(&self, _req: ChatRequest) -> Result<ChunkStream, EngineError> {
        if let Some(status) = self.error_status {
            return Err(EngineError::with_status(status));
        }
        let items: Vec<Result<Chunk, EngineError>> = self.chunks.iter().cloned().map(Ok).collect();
        Ok(Box::pin(stream::iter(items)))
    }
}

// -- media (OpenAI images/videos surface) -----------------------------------

/// What a media request asks the engine to produce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

/// One reference image handed to the engine, inline (never a remote URL:
/// the HTTP layer rejects those instead of fetching them).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaReference {
    pub mime_type: String,
    pub data_base64: String,
    pub filename: String,
}

/// Engine-agnostic media request. `size` is already validated and
/// normalized to `WIDTHxHEIGHT` by the HTTP layer (`auto`/absent = None);
/// `seconds` is 1..=30 for video; `output_format` is png/jpeg/webp.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRequest {
    pub kind: MediaKind,
    pub prompt: String,
    pub size: Option<String>,
    pub seconds: Option<u32>,
    pub output_format: Option<String>,
    pub references: Vec<MediaReference>,
}

/// One generated media item, bytes inline. The HTTP layer stores these in
/// its bounded in-memory store; nothing is written to disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaAsset {
    pub kind: MediaKind,
    pub mime_type: String,
    pub filename: String,
    pub data: Vec<u8>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaResult {
    pub assets: Vec<MediaAsset>,
    pub text: String,
}

/// Media engine trait: the binary crate injects the real implementation
/// (its own ephemeral session, outside the brain gate); tests inject
/// [`FakeMediaEngine`]. Errors carry only a status, like [`ChatEngine`].
#[async_trait]
pub trait MediaEngine: Send + Sync {
    async fn generate_media(&self, req: MediaRequest) -> Result<MediaResult, EngineError>;
}

/// Deterministic fake media engine: one configurable asset (a tiny PNG by
/// default) or a fixed error status. The returned asset's `kind` always
/// matches the request kind; mime/filename/data are as configured, so
/// video tests configure an mp4 asset explicitly.
#[derive(Debug, Clone)]
pub struct FakeMediaEngine {
    pub asset: MediaAsset,
    pub error_status: Option<u16>,
    pub text: String,
}

impl Default for FakeMediaEngine {
    fn default() -> Self {
        Self {
            asset: MediaAsset {
                kind: MediaKind::Image,
                mime_type: "image/png".to_string(),
                filename: "image.png".to_string(),
                // PNG signature + IHDR-ish filler; tests assert on these
                // exact bytes round-tripping, not on image validity.
                data: vec![
                    0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I',
                    b'H', b'D', b'R',
                ],
                width: Some(1),
                height: Some(1),
                duration_ms: None,
            },
            error_status: None,
            text: String::new(),
        }
    }
}

impl FakeMediaEngine {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_asset(asset: MediaAsset) -> Self {
        Self {
            asset,
            ..Self::default()
        }
    }
    pub fn failing(status_code: u16) -> Self {
        Self {
            error_status: Some(status_code),
            ..Self::default()
        }
    }
}

#[async_trait]
impl MediaEngine for FakeMediaEngine {
    async fn generate_media(&self, req: MediaRequest) -> Result<MediaResult, EngineError> {
        if let Some(status) = self.error_status {
            return Err(EngineError::with_status(status));
        }
        let mut asset = self.asset.clone();
        asset.kind = req.kind;
        Ok(MediaResult {
            assets: vec![asset],
            text: self.text.clone(),
        })
    }
}
