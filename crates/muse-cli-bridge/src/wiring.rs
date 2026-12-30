//! Sibling-crate wiring: bridge-protocol router/engines behind HTTP/MCP
//! and the JSON-lines TUI bridge loop. Device daemon/refresh/enroll
//! live in bridge-device (host/auth/link) and are wired in main.rs.

use std::io::{BufRead, Write};
use std::sync::Arc;

use async_trait::async_trait;
use bridge_core::config::{approval_inbox_path, automations_path, event_log_path};
use bridge_core::models::{
    ChatRequest as CoreChatRequest, ChunkKind as CoreChunkKind, HealthStatus as CoreHealthStatus,
};
use bridge_core::{discover_credentials, EventLog as CoreEventLog, Workflow};
use bridge_protocol::{default_router, OfficialEngine, Router, TuiBridge};
use bridge_server::{
    AutomationStore, ChatEngine, ChatRequest, Chunk, ChunkKind, ChunkStream, CredentialStatus,
    EngineError, Health as ServerHealth, HealthStatus as ServerHealthStatus, Hooks, MuseBackend,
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
    let state = bridge_server::ServerState::from_env(engine);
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
