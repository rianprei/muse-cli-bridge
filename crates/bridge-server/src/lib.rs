//! bridge-server — OpenAI/Anthropic HTTP surface, MCP stdio dispatcher,
//! tool/hook/automation registries and workflow tools for muse-cli-bridge.
//!
//! Parity source: `src/muse_cli_bridge/{server,tools,automations,workflow}.py`
//! and `src/muse_cli_bridge/adapters/{openai,anthropic,mcp}.py`.
//!
//! The upstream engine sits behind the local [`ChatEngine`] trait so this
//! crate never depends on bridge-core/bridge-protocol internals; the binary
//! crate injects the real router/engine. Error text crossing any public
//! surface is fixed and secret-free (never upstream exception text).

pub mod automations;
pub mod backend;
pub mod client_keys;
pub mod gateway;
pub mod http;
pub mod mcp;
pub mod panel;
pub mod proxy;
pub mod sanitize;
pub mod spend_guard;
pub mod tools;
pub mod types;
pub mod workflow;

pub use automations::{AutomationError, AutomationStore, AutomationSummary};
pub use backend::{CredentialStatus, MuseBackend, PersonalAgent, RawBridge};
pub use client_keys::{ClientKeyStore, KEYS_FILE_ENV};
pub use gateway::{backoff, Flow, GateError, ProxyConfig, ProxyCore};
pub use http::{
    build_anthropic_request, build_chat_request, default_addr, router, serve_http, ServerState,
    DEFAULT_BIND, DEFAULT_MODEL,
};
pub use mcp::{serve_mcp_stdio, McpServer, PROTOCOL_VERSION, SERVER_NAME, SERVER_VERSION};
pub use panel::{PanelConfig, PANEL_MULTI_ACCOUNT_ENV, WEBHOOK_SECRET_ENV};
pub use proxy::{FlowRecord, ProxyOptions, ProxyState};
pub use sanitize::{is_secret_key, redact_text, sanitize};
pub use spend_guard::{MediaSpendGuard, MediaSpendGuardConfig, SpendGuardError};
pub use tools::{
    build_tool_registry, tool_names, tool_specs, HookContext, HookPhase, Hooks, Tool, ToolBackend,
    ToolError, ToolRegistry, ToolSpec, HOOK_PHASES,
};
pub use types::{
    ChatEngine, ChatRequest, Chunk, ChunkKind, ChunkStream, EngineError, FakeEngine,
    FakeMediaEngine, Health, HealthStatus, MediaAsset, MediaEngine, MediaKind, MediaReference,
    MediaRequest, MediaResult,
};
pub use workflow::{
    default_event_log_path, EventLog, LocalWorkflow, WorkflowEngine, WorkflowError,
};
