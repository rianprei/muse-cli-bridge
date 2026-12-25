//! Sibling-crate wiring: bridge-protocol router/engines behind HTTP/MCP,
//! the JSON-lines TUI bridge loop, and local device state helpers.
//!
//! Still explicit TODO (never false success): the device gateway link
//! (daemon/refresh/enroll) — framing and the 39 commands exist in
//! bridge-device, but the live websocket registration is not proven in
//! Rust yet, and the running Python daemon must not be disturbed.

use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use bridge_core::config::{
    approval_inbox_path, automations_path, config_dir, event_log_path, read_private_json,
    write_private_json,
};
use bridge_core::models::{
    ChatRequest as CoreChatRequest, ChunkKind as CoreChunkKind, ChunkStream as CoreChunkStream,
    HealthStatus as CoreHealthStatus,
};
use bridge_core::{discover_credentials, Engine, EventLog as CoreEventLog, Health, Workflow};
use bridge_protocol::{default_router, OfficialEngine, Router, TuiBridge};
use bridge_server::{
    AutomationStore, ChatEngine, ChatRequest, Chunk, ChunkKind, ChunkStream, CredentialStatus,
    EngineError, Health as ServerHealth, HealthStatus as ServerHealthStatus, Hooks, MuseBackend,
};
use futures::StreamExt;
use serde_json::{json, Value};

/// Explicit not-wired-yet failure: fixed text, exit 1, never fake success.
pub fn todo_error(crate_name: &str, what: &str) -> i32 {
    eprintln!("error: TODO({crate_name}): {what} is not wired yet in the Rust rewrite");
    1
}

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

/// Placeholder core Engine for the approval inbox (Python
/// `_ApprovalOnlyEngine`): approvals need a Workflow, not a chat engine.
pub struct OfflineEngine;

#[async_trait]
impl Engine for OfflineEngine {
    fn name(&self) -> &str {
        "offline"
    }
    async fn health(&self) -> Health {
        Health::ok()
    }
    fn chat(&self, _req: CoreChatRequest) -> CoreChunkStream {
        Box::pin(futures::stream::empty())
    }
}

pub fn device_workflow() -> Workflow<OfflineEngine> {
    let workdir: PathBuf = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    Workflow::new(Arc::new(OfflineEngine), CoreEventLog::new(event_log_path()))
        .with_workdir(Some(workdir))
        .with_approval_path(Some(approval_inbox_path()))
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

// -- local device state (metadata only, never secret values) ----------------

pub fn device_state_path() -> PathBuf {
    config_dir().join("device.json")
}

/// Read-only local status: approval mode is added by the caller; here only
/// presence/mode metadata of device.json and the autostart unit.
pub fn device_status_local() -> Value {
    let state = device_state_path();
    let registered = read_private_json(&state, 1_000_000)
        .map(|v| {
            v.get("registered")
                .and_then(|r| r.as_bool())
                .unwrap_or(false)
        })
        .unwrap_or(false);
    json!({
        "state_present": state.exists(),
        "registered": registered,
        "autostart_installed": autostart_unit_path().exists(),
        "daemon": "rust gateway link not live-proven; python daemon untouched",
    })
}

/// Legacy local-only registration: merge `registered: true` into the 0600
/// device.json, preserving any existing sections (auth checkpoint etc.).
pub fn device_register_local() -> Result<Value, String> {
    let path = device_state_path();
    let mut state = read_private_json(&path, 1_000_000).unwrap_or_else(|| json!({}));
    if !state.is_object() {
        state = json!({});
    }
    state["registered"] = json!(true);
    write_private_json(&path, &state).map_err(|_| "device_state_write_failed".to_string())?;
    Ok(json!({"registered": true, "local_only": true}))
}

pub fn autostart_unit_path() -> PathBuf {
    dirs_home().join(".config/systemd/user/muse-cli-bridge-device.service")
}

fn dirs_home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn autostart_install(workspaces: &[PathBuf]) -> Result<Value, String> {
    let binary = std::env::current_exe().map_err(|_| "binary_not_found".to_string())?;
    let unit = bridge_device::framing::autostart_unit(&binary, workspaces);
    let path = autostart_unit_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|_| "autostart_write_failed".to_string())?;
    }
    std::fs::write(&path, unit).map_err(|_| "autostart_write_failed".to_string())?;
    Ok(json!({
        "installed": true,
        "unit": path.to_string_lossy(),
        "next": "systemctl --user daemon-reload && systemctl --user enable --now muse-cli-bridge-device",
    }))
}

pub fn autostart_remove() -> Result<Value, String> {
    let path = autostart_unit_path();
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(json!({"removed": true})),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            Ok(json!({"removed": false, "installed": false}))
        }
        Err(_) => Err("autostart_remove_failed".into()),
    }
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

fn print_chunks(chunks: &[bridge_core::Chunk], as_json: bool) -> bool {
    let failed = chunks.iter().any(|c| c.kind == CoreChunkKind::Error);
    if as_json {
        for chunk in chunks {
            let frame = if chunk.kind == CoreChunkKind::Error {
                json!({"kind": "error", "text": "engine error", "data": {}})
            } else {
                json!({"kind": chunk.kind.as_str(), "text": chunk.text, "data": chunk.data})
            };
            println!("{frame}");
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
