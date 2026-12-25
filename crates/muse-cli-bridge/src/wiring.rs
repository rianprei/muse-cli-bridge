//! Sibling-crate wiring, isolated so integration only touches this file.
//!
//! Expected public APIs (RUST_REWRITE.md):
//! - `bridge_device::DeviceTools` (+ device auth/link/autostart) — not yet
//!   present, so device status/refresh/enroll/daemon/autostart/register
//!   return an explicit TODO error, never a false success.
//! - `bridge_protocol::{Router, TuiBridge}` + engines — not yet present, so
//!   `exec`, the non-delegated `chat` REPL and the chat backend behind
//!   HTTP/MCP/tools report engine-unavailable until it lands.
//! - `bridge_server::{serve_http, McpServer}` — present; wired for real
//!   below (tool/hook/automation registries too).
//! - `bridge_tui::run_tui` — not yet present; `--pro` is an explicit TODO.
//!
//! Doctor, route, trace, device mode and device approvals/approve need no
//! sibling: they run on bridge-core alone (see main.rs).

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use bridge_core::config::{automations_path, event_log_path};
use bridge_core::models::{ChatRequest as CoreChatRequest, ChunkStream as CoreChunkStream};
use bridge_core::{discover_credentials, Engine, EventLog as CoreEventLog, Health, Workflow};
use bridge_server::{
    AutomationStore, ChatEngine, ChatRequest, ChunkStream, CredentialStatus, EngineError, Hooks,
    MuseBackend,
};

/// Explicit not-wired-yet failure: fixed text, exit 1, never fake success.
pub fn todo_error(crate_name: &str, what: &str) -> i32 {
    eprintln!("error: TODO({crate_name}): {what} is not wired yet in the Rust rewrite");
    1
}

/// Chat backend placeholder until bridge-protocol's Router/engines land:
/// HTTP/MCP/tool surfaces run for real, chat itself fails 503 fixed-text.
pub struct UnavailableEngine;

#[async_trait]
impl ChatEngine for UnavailableEngine {
    fn name(&self) -> &str {
        "noise"
    }

    async fn health(&self) -> bridge_server::Health {
        bridge_server::Health::unavailable()
    }

    async fn stream(&self, _req: ChatRequest) -> Result<ChunkStream, EngineError> {
        // TODO(bridge-protocol): replace with Router over noise/cdp/official.
        Err(EngineError::unavailable())
    }
}

pub fn chat_engine() -> Arc<dyn ChatEngine> {
    Arc::new(UnavailableEngine)
}

/// Tool/MCP backend: canonical registry collaborators that exist today
/// (credential metadata from bridge-core, the shared event log). Engine,
/// personal-agent, workflow and raw collaborators arrive with
/// bridge-protocol; missing ones fail fixed-text inside bridge-server.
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

/// Placeholder core Engine: the approval inbox needs a Workflow, not a chat
/// engine (Python `_ApprovalOnlyEngine`).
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

/// Shared approval inbox used by `device approvals` / `device approve`
/// (Python `_device_workflow_factory`): durable 0600 inbox + event log,
/// workdir = launch directory.
pub fn device_workflow() -> Workflow<OfflineEngine> {
    let workdir: PathBuf = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    Workflow::new(Arc::new(OfflineEngine), CoreEventLog::new(event_log_path()))
        .with_workdir(Some(workdir))
        .with_approval_path(Some(bridge_core::config::approval_inbox_path()))
}
