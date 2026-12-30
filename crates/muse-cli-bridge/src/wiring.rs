//! Sibling-crate wiring: bridge-protocol router/engines behind HTTP/MCP
//! and the JSON-lines TUI bridge loop. Device daemon/refresh/enroll
//! live in bridge-device (host/auth/link) and are wired in main.rs.

use std::io::{BufRead, Write};
use std::sync::Arc;

use async_trait::async_trait;
use base64::Engine as _;
use bridge_core::config::{approval_inbox_path, automations_path, event_log_path};
use bridge_core::models::{
    ChatRequest as CoreChatRequest, ChunkKind as CoreChunkKind, HealthStatus as CoreHealthStatus,
};
use bridge_core::{discover_credentials, EventLog as CoreEventLog, Workflow};
use bridge_protocol::{
    default_router, MediaAsset as ProtocolMediaAsset, MediaKind as ProtocolMediaKind,
    MediaReference as ProtocolMediaReference, MediaRequest as ProtocolMediaRequest, NoiseEngine,
    OfficialEngine, Router, TuiBridge,
};
use bridge_server::{
    AutomationStore, ChatEngine, ChatRequest, Chunk, ChunkKind, ChunkStream, CredentialStatus,
    EngineError, Health as ServerHealth, HealthStatus as ServerHealthStatus, Hooks, MediaAsset,
    MediaEngine, MediaKind, MediaReference, MediaRequest, MediaResult, MuseBackend, PersonalAgent,
};
use futures::StreamExt;
use serde_json::json;

pub fn router() -> Arc<Router> {
    default_router()
}

/// bridge-protocol Router adapted to bridge-server's ChatEngine trait.
pub struct RouterEngine {
    router: Arc<Router>,
}

fn convert_kind(kind: CoreChunkKind) -> ChunkKind {
    match kind {
        CoreChunkKind::TextDelta => ChunkKind::TextDelta,
        CoreChunkKind::ToolCall => ChunkKind::ToolCall,
        CoreChunkKind::Usage => ChunkKind::Usage,
        CoreChunkKind::Activity => ChunkKind::Activity,
        CoreChunkKind::Final => ChunkKind::Final,
        CoreChunkKind::Error => ChunkKind::Error,
    }
}

#[async_trait]
impl ChatEngine for RouterEngine {
    fn name(&self) -> &str {
        "noise"
    }

    async fn health(&self) -> ServerHealth {
        let all = self.router.health_all().await;
        if all.iter().any(|(_, h)| h.status == CoreHealthStatus::Ok) {
            return ServerHealth::ok();
        }
        ServerHealth {
            status: ServerHealthStatus::Unavailable,
            detail: "no engine healthy".into(),
        }
    }

    async fn stream(&self, req: ChatRequest) -> Result<ChunkStream, EngineError> {
        let core_req = CoreChatRequest {
            messages: req.messages,
            model: req.model,
            stream: req.stream,
            tools: req.tools,
            engine: req.engine,
            workspace: req.workspace,
            session_id: req.session_id,
            attachments: req.attachments,
            user: req.user,
            dedicated_ok: req.dedicated_ok,
        };
        let stream = self.router.chat(core_req).map(|item| match item {
            Ok(chunk) => Ok(Chunk {
                kind: convert_kind(chunk.kind),
                text: chunk.text,
                data: chunk.data,
            }),
            Err(_) => Err(EngineError::all_engines_failed()),
        });
        Ok(Box::pin(stream))
    }
}

pub fn chat_engine() -> Arc<dyn ChatEngine> {
    Arc::new(RouterEngine { router: router() })
}

/// Noise media generation (ephemeral side chat + workspace harvest in
/// bridge-protocol) adapted to bridge-server's MediaEngine trait, so
/// `serve --http` exposes OpenAI images/videos next to chat.
pub struct NoiseMediaEngine {
    engine: NoiseEngine,
}

fn protocol_kind(kind: MediaKind) -> ProtocolMediaKind {
    match kind {
        MediaKind::Image => ProtocolMediaKind::Image,
        MediaKind::Video => ProtocolMediaKind::Video,
    }
}

fn server_kind(kind: ProtocolMediaKind) -> MediaKind {
    match kind {
        ProtocolMediaKind::Image => MediaKind::Image,
        ProtocolMediaKind::Video => MediaKind::Video,
    }
}

fn server_asset(asset: ProtocolMediaAsset) -> MediaAsset {
    MediaAsset {
        kind: server_kind(asset.kind),
        mime_type: asset.mime_type,
        filename: asset.filename,
        data: asset.data,
        width: asset.width,
        height: asset.height,
        duration_ms: asset.duration_ms,
    }
}

/// Fixed, secret-free status mapping for media failures: the protocol
/// layer's error strings never cross the HTTP surface.
fn media_error(err: &str) -> EngineError {
    match err {
        "media_timeout" => EngineError::with_status(504),
        "media_invalid_request" => EngineError::with_status(400),
        "media_too_large" => EngineError::with_status(413),
        _ => EngineError::all_engines_failed(),
    }
}

#[async_trait]
impl MediaEngine for NoiseMediaEngine {
    async fn generate_media(&self, req: MediaRequest) -> Result<MediaResult, EngineError> {
        let protocol_req = ProtocolMediaRequest {
            kind: protocol_kind(req.kind),
            prompt: req.prompt,
            size: req.size,
            seconds: req.seconds,
            output_format: req.output_format,
            references: req
                .references
                .into_iter()
                .map(|reference: MediaReference| ProtocolMediaReference {
                    mime_type: reference.mime_type,
                    data_base64: reference.data_base64,
                    filename: reference.filename,
                })
                .collect(),
        };
        let result = self
            .engine
            .generate_media(&protocol_req)
            .await
            .map_err(|err| media_error(&err))?;
        Ok(MediaResult {
            assets: result.assets.into_iter().map(server_asset).collect(),
            text: result.text,
        })
    }
}

pub fn media_engine() -> Arc<dyn MediaEngine> {
    Arc::new(NoiseMediaEngine {
        engine: NoiseEngine::new(),
    })
}

/// Personal-agent surface for the MCP tools: goals/ideas/feed lists and
/// image/video generation, all over the same Noise engine. Media
/// results carry base64 bytes plus metadata; nothing is written to disk.
pub struct NoisePersonalAgent {
    engine: NoiseEngine,
}

impl NoisePersonalAgent {
    async fn generate(
        &self,
        kind: MediaKind,
        prompt: &str,
    ) -> Result<serde_json::Value, EngineError> {
        let req = ProtocolMediaRequest {
            kind: protocol_kind(kind),
            prompt: prompt.to_string(),
            size: None,
            seconds: None,
            output_format: None,
            references: Vec::new(),
        };
        let result = self
            .engine
            .generate_media(&req)
            .await
            .map_err(|err| media_error(&err))?;
        let assets: Vec<serde_json::Value> = result
            .assets
            .into_iter()
            .map(|asset| {
                json!({
                    "kind": match asset.kind {
                        ProtocolMediaKind::Image => "image",
                        ProtocolMediaKind::Video => "video",
                    },
                    "mime_type": asset.mime_type,
                    "filename": asset.filename,
                    "width": asset.width,
                    "height": asset.height,
                    "duration_ms": asset.duration_ms,
                    "data_base64": base64::engine::general_purpose::STANDARD.encode(&asset.data),
                })
            })
            .collect();
        Ok(json!({ "assets": assets, "text": result.text }))
    }
}

#[async_trait]
impl PersonalAgent for NoisePersonalAgent {
    async fn read_last(&self) -> Result<serde_json::Value, EngineError> {
        Err(EngineError::unavailable())
    }
    async fn goals(&self) -> Result<serde_json::Value, EngineError> {
        self.engine
            .goals()
            .await
            .map(|items| json!(items))
            .map_err(|_| EngineError::all_engines_failed())
    }
    async fn ideas(&self) -> Result<serde_json::Value, EngineError> {
        self.engine
            .ideas()
            .await
            .map(|items| json!(items))
            .map_err(|_| EngineError::all_engines_failed())
    }
    async fn feed(&self) -> Result<serde_json::Value, EngineError> {
        self.engine
            .feed()
            .await
            .map(|items| json!(items))
            .map_err(|_| EngineError::all_engines_failed())
    }
    async fn generate_image(&self, prompt: &str) -> Result<serde_json::Value, EngineError> {
        self.generate(MediaKind::Image, prompt).await
    }
    async fn generate_video(&self, prompt: &str) -> Result<serde_json::Value, EngineError> {
        self.generate(MediaKind::Video, prompt).await
    }
}

/// Serve the loopback HTTP surface, pre-warming standby
/// conversation connections in the background on the same runtime
/// (reader tasks must outlive startup). Prewarm failures never
/// block serving; the pool also replenishes after each adoption.
pub async fn serve_http(addr: std::net::SocketAddr) -> std::io::Result<()> {
    let router = router();
    if let Some(noise) = router.noise_engine() {
        tokio::spawn(async move {
            let warmed = noise.prewarm().await;
            if warmed > 0 {
                eprintln!("bridge pool prewarmed standby={warmed}");
            }
        });
    }
    let engine: Arc<dyn ChatEngine> = Arc::new(RouterEngine { router });
    let state = bridge_server::ServerState::from_env(engine).with_media(media_engine());
    // Sliding hatch_sess renewal: auth/check-only, ~6h, zero tokens
    // (MUSE_BRIDGE_COOKIE_REFRESH_HOURS=0 disables).
    let _keepalive = bridge_protocol::spawn_cookie_keepalive();
    bridge_server::serve_http(addr, state).await
}

pub fn tool_backend() -> Arc<MuseBackend> {
    let credentials = discover_credentials()
        .iter()
        .map(|cred| {
            (
                cred.name(),
                Some(CredentialStatus {
                    present: cred.present,
                    mode_ok: cred.mode_ok,
                }),
            )
        })
        .collect();
    Arc::new(
        MuseBackend::new()
            .with_engine(chat_engine())
            .with_personal(Arc::new(NoisePersonalAgent {
                engine: NoiseEngine::new(),
            }))
            .with_credentials(credentials)
            .with_event_log(Arc::new(bridge_server::EventLog::new(event_log_path()))),
    )
}

pub fn hooks() -> Hooks {
    Hooks::load(&Hooks::default_path())
}

pub fn automation_store() -> AutomationStore {
    AutomationStore::new(automations_path())
}

/// JSON-lines bridge loop for the Rust TUI (`muse-cli-bridge bridge`).
/// One frame in, one frame out; exits on `shutdown` or stdin EOF.
pub fn run_bridge_stdio() -> i32 {
    let workflow = Workflow::new(
        Arc::new(OfficialEngine::new()),
        CoreEventLog::new(event_log_path()),
    )
    .with_approval_path(Some(approval_inbox_path()));
    let mut bridge = TuiBridge::new(router(), workflow);
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let frame = rt.block_on(bridge.handle_line(&line));
        if writeln!(stdout, "{frame}").is_err() || stdout.flush().is_err() {
            return 1;
        }
        if bridge.should_shutdown {
            break;
        }
    }
    0
}

fn collect_chunks(req: CoreChatRequest) -> Vec<bridge_core::Chunk> {
    let router = router();
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async move {
        router
            .chat(req)
            .filter_map(|r| async move { r.ok() })
            .collect()
            .await
    })
}

/// `exec --json` view of a chunk; error payloads are engine-supplied and
/// reduced to a fixed marker so a cookie/token can never ride along.
pub(crate) fn chunk_frame(chunk: &bridge_core::Chunk) -> serde_json::Value {
    if chunk.kind == CoreChunkKind::Error {
        return json!({"kind": "error", "text": "engine error", "data": {}});
    }
    json!({"kind": chunk.kind.as_str(), "text": chunk.text, "data": chunk.data})
}

fn print_chunks(chunks: &[bridge_core::Chunk], as_json: bool) -> bool {
    let failed = chunks.iter().any(|c| c.kind == CoreChunkKind::Error);
    if as_json {
        for chunk in chunks {
            println!("{}", chunk_frame(chunk));
        }
        return failed;
    }
    let mut printed = false;
    for chunk in chunks {
        if chunk.kind == CoreChunkKind::Final && !chunk.text.is_empty() {
            println!("{}", chunk.text);
            printed = true;
        }
    }
    if !printed {
        let text: String = chunks
            .iter()
            .filter(|c| c.kind == CoreChunkKind::TextDelta)
            .map(|c| c.text.as_str())
            .collect();
        if !text.is_empty() {
            println!("{text}");
        }
    }
    failed
}

pub fn run_exec(req: CoreChatRequest, as_json: bool) -> i32 {
    let chunks = collect_chunks(req);
    if print_chunks(&chunks, as_json) {
        eprintln!("error: engine unavailable");
        return 1;
    }
    0
}

pub fn run_repl(engine: &str) -> i32 {
    eprintln!("muse-cli-bridge chat ({engine}); Ctrl-D to exit");
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let mut req = CoreChatRequest::user_prompt(line);
        req.engine = Some(engine.to_string());
        let chunks = collect_chunks(req);
        if print_chunks(&chunks, false) {
            eprintln!("error: engine unavailable");
        }
    }
    0
}

pub fn run_pro_tui() -> i32 {
    let exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "muse-cli-bridge".to_string());
    let config = bridge_tui::TuiConfig {
        bridge: bridge_tui::BridgeSpawnConfig {
            program: exe,
            args: vec!["bridge".to_string()],
            env: Vec::new(),
            cwd: None,
            stderr_log: None,
        },
        theme: bridge_tui::ThemeName::Dark,
        demo: false,
    };
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    match rt.block_on(bridge_tui::run_tui(config)) {
        Ok(()) => 0,
        Err(_) => {
            eprintln!("error: tui failed to start");
            1
        }
    }
}

/// Real Muse backend for the ACP server (`muse-cli-bridge acp`):
/// each editor prompt runs one Noise chat turn, pinned to its ACP
/// session identity and never allowed into the dedicated brain
/// session. Deltas stream back as `agent_message_chunk` updates.
pub struct MusePromptHandler;

impl bridge_acp_inbox::acp::PromptHandler for MusePromptHandler {
    fn prompt(
        &mut self,
        ctx: &mut bridge_acp_inbox::acp::PromptCtx,
        text: &str,
    ) -> Result<String, String> {
        if ctx.is_cancelled() {
            return Err("cancelled".to_string());
        }
        let mut req = CoreChatRequest::user_prompt(text.to_string());
        req.stream = true;
        req.user = Some(format!("acp:{}", ctx.session_id));
        req.dedicated_ok = false;
        let chunks = collect_chunks(req);
        if chunks.iter().any(|c| c.kind == CoreChunkKind::Error) {
            return Err("engine unavailable".to_string());
        }
        let mut streamed = String::new();
        let mut final_text = String::new();
        for chunk in &chunks {
            match chunk.kind {
                CoreChunkKind::TextDelta if !chunk.text.is_empty() => {
                    ctx.text_chunk(&chunk.text);
                    streamed.push_str(&chunk.text);
                }
                CoreChunkKind::Final if !chunk.text.is_empty() => {
                    final_text.clone_from(&chunk.text);
                }
                _ => {}
            }
        }
        if !streamed.is_empty() {
            // Already streamed incrementally; nothing more to emit.
            Ok(String::new())
        } else if !final_text.is_empty() {
            Ok(final_text)
        } else {
            Err("engine unavailable".to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bridge_core::models::ChunkKind as Kind;

    #[test]
    fn print_chunks_text_json_and_error() {
        let ok = vec![
            bridge_core::Chunk::text_delta("hel"),
            bridge_core::Chunk::final_text("hello"),
        ];
        assert!(!print_chunks(&ok, false));
        assert!(!print_chunks(&ok, true));
        let mut err = bridge_core::Chunk::new(Kind::Error);
        err.text = "cookie=secret".into();
        assert!(print_chunks(&[err.clone()], true));
        assert!(print_chunks(&[err], false));
        assert_eq!(
            chunk_frame(&bridge_core::Chunk::final_text("oi")),
            json!({"kind": "final", "text": "oi", "data": {}})
        );
    }
}
