//! Tool registry + hook dispatch (parity: `tools.py`).
//!
//! [`tool_specs`] is the single source for the canonical 16 `muse_*` tools:
//! MCP `tools/list` and CLI `tool list|call` both derive from it. Hooks are
//! best-effort: broken config, unknown names and failing hooks are skipped
//! and never break a call; hooks only ever see sanitised arguments.

use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::sanitize::sanitize;
use crate::types::EngineError;

pub const HOOK_PHASES: [&str; 3] = ["pre_tool", "post_tool", "on_event"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookPhase {
    PreTool,
    PostTool,
    OnEvent,
}

impl HookPhase {
    pub fn as_str(&self) -> &'static str {
        match self {
            HookPhase::PreTool => "pre_tool",
            HookPhase::PostTool => "post_tool",
            HookPhase::OnEvent => "on_event",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pre_tool" => Some(HookPhase::PreTool),
            "post_tool" => Some(HookPhase::PostTool),
            "on_event" => Some(HookPhase::OnEvent),
            _ => None,
        }
    }
}

/// Typed tool-call failure. Messages are fixed/static by construction:
/// never interpolate arguments or upstream exception text into them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolError {
    /// Client sent a malformed argument (static message) -> JSON-RPC -32602.
    InvalidParams(&'static str),
    /// Fixed content-free failure -> MCP `isError` text result.
    Fixed(&'static str),
    /// Engine failure; adapters map the status to a fixed message.
    Engine(EngineError),
    UnknownTool(String),
    Internal,
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ToolError::InvalidParams(m) | ToolError::Fixed(m) => write!(f, "{m}"),
            ToolError::Engine(e) => write!(f, "{e}"),
            ToolError::UnknownTool(_) => write!(f, "unknown tool"),
            ToolError::Internal => write!(f, "internal error"),
        }
    }
}
impl std::error::Error for ToolError {}
impl From<EngineError> for ToolError {
    fn from(e: EngineError) -> Self {
        ToolError::Engine(e)
    }
}

fn schema(properties: Value, required: &[&str]) -> Value {
    let mut schema = json!({"type": "object", "properties": properties});
    if !required.is_empty() {
        schema["required"] = json!(required);
    }
    schema
}

fn string_prop(description: &str) -> Value {
    json!({"type": "string", "description": description})
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

impl ToolSpec {
    /// MCP `tools/list` shape (camelCase key, no handler).
    pub fn to_mcp(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
        })
    }
}

/// The canonical 16-tool surface, in registration order.
pub fn tool_specs() -> Vec<ToolSpec> {
    vec![
        ToolSpec {
            name: "muse_status",
            description: "Report the health status of every configured engine (names and statuses only, never secrets).",
            input_schema: schema(json!({}), &[]),
        },
        ToolSpec {
            name: "muse_chat",
            description: "Send a message to Muse and return the assistant's text answer.",
            input_schema: schema(
                json!({
                    "message": string_prop("The user message to send."),
                    "engine": string_prop("Optional engine name to force."),
                    "model": string_prop("Optional model id."),
                    "workspace": string_prop("Optional workspace directory."),
                }),
                &["message"],
            ),
        },
        ToolSpec {
            name: "muse_new_chat",
            description: "Reset conversational context and start a fresh chat session.",
            input_schema: schema(json!({}), &[]),
        },
        ToolSpec {
            name: "muse_read_last",
            description: "Return the most recent personal-agent chat session summary.",
            input_schema: schema(json!({}), &[]),
        },
        ToolSpec {
            name: "muse_goals",
            description: "List the user's personal-agent goals.",
            input_schema: schema(json!({}), &[]),
        },
        ToolSpec {
            name: "muse_ideas",
            description: "List the user's personal-agent idea cards.",
            input_schema: schema(json!({}), &[]),
        },
        ToolSpec {
            name: "muse_feed",
            description: "List the user's personal-agent feed.",
            input_schema: schema(json!({}), &[]),
        },
        ToolSpec {
            name: "muse_generate_image",
            description: "Generate an image from a text prompt using the CDP engine.",
            input_schema: schema(
                json!({"prompt": string_prop("The image prompt.")}),
                &["prompt"],
            ),
        },
        ToolSpec {
            name: "muse_generate_video",
            description: "Generate a video from a text prompt using the CDP engine.",
            input_schema: schema(
                json!({"prompt": string_prop("The video prompt.")}),
                &["prompt"],
            ),
        },
        ToolSpec {
            name: "muse_doctor",
            description: "Diagnose engine health and credential presence/permissions without revealing any secret values.",
            input_schema: schema(json!({}), &[]),
        },
        ToolSpec {
            name: "muse_plan",
            description: "Create an actionable plan for a prompt using the configured workflow engine.",
            input_schema: schema(
                json!({"prompt": string_prop("What to plan.")}),
                &["prompt"],
            ),
        },
        ToolSpec {
            name: "muse_grill",
            description: "Stress-test a plan for gaps, assumptions and missing rollback.",
            input_schema: schema(
                json!({"plan_text": string_prop("The plan to review.")}),
                &["plan_text"],
            ),
        },
        ToolSpec {
            name: "muse_goal",
            description: "Turn a short goal title into a concrete, measurable goal.",
            input_schema: schema(
                json!({"title": string_prop("The goal title.")}),
                &["title"],
            ),
        },
        ToolSpec {
            name: "muse_replay",
            description: "Replay secret-free workflow events from the event log in sequence order.",
            input_schema: schema(
                json!({
                    "after_seq": {"type": "integer", "description": "Return only events with a higher sequence number."},
                    "session": string_prop("Optional session filter."),
                }),
                &[],
            ),
        },
        ToolSpec {
            name: "muse_approve",
            description: "Approve or deny a pending mutating action by its approval id.",
            input_schema: schema(
                json!({
                    "approval_id": string_prop("The pending approval id."),
                    "decision": string_prop("approve/allow or deny/reject."),
                }),
                &["approval_id", "decision"],
            ),
        },
        ToolSpec {
            name: "muse_raw",
            description: "Call an allowlisted gateway method through the bridge. Mutating calls use the bridge's approval gate: retry with the returned approval_id.",
            input_schema: schema(
                json!({
                    "method": string_prop("Gateway method (e.g. chat.history)."),
                    "body": {"type": "object", "description": "Request body object."},
                    "params": {"type": "object", "description": "Additional CLI params."},
                    "timeout": {"type": "number", "description": "Timeout in seconds."},
                    "approval_id": string_prop("Approval id from a prior pending response."),
                }),
                &["method"],
            ),
        },
    ]
}

/// The exact 16 canonical tool names, in order.
pub fn tool_names() -> Vec<&'static str> {
    tool_specs().iter().map(|s| s.name).collect()
}

pub type ToolFuture = Pin<Box<dyn Future<Output = Result<Value, ToolError>> + Send>>;
pub type ToolHandler = Arc<dyn Fn(Value) -> ToolFuture + Send + Sync>;

/// Backend injected behind the registry: one dispatch for all 16 tools.
#[async_trait]
pub trait ToolBackend: Send + Sync {
    async fn call(&self, name: &str, arguments: Value) -> Result<Value, ToolError>;
}

#[derive(Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    pub handler: ToolHandler,
}

impl Tool {
    pub fn new(
        name: impl Into<String>,
        description: impl Into<String>,
        input_schema: Value,
        handler: ToolHandler,
    ) -> Result<Self, ToolError> {
        let name = name.into();
        let description = description.into();
        let valid_name = {
            let mut chars = name.chars();
            matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
                && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        };
        if !valid_name {
            return Err(ToolError::Fixed("invalid tool name"));
        }
        if description.is_empty() {
            return Err(ToolError::Fixed("invalid tool description"));
        }
        if input_schema.get("type").and_then(Value::as_str) != Some("object") {
            return Err(ToolError::Fixed("invalid tool schema"));
        }
        Ok(Self {
            name,
            description,
            input_schema,
            handler,
        })
    }

    pub fn to_mcp(&self) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "inputSchema": self.input_schema,
        })
    }
}

/// Sanitised context handed to a hook callable.
#[derive(Debug, Clone)]
pub struct HookContext {
    pub phase: HookPhase,
    pub tool: Option<String>,
    pub kind: Option<String>,
    pub arguments: Value,
    pub payload: Value,
}

pub type HookFuture = Pin<Box<dyn Future<Output = Result<(), String>> + Send>>;
pub type HookHandler = Arc<dyn Fn(HookContext) -> HookFuture + Send + Sync>;

/// Best-effort hook loader/dispatcher (parity: `tools.Hooks`).
/// `hooks.yaml` selects named hooks per phase; callables bind via
/// [`Hooks::register`]. Failures are swallowed by design.
#[derive(Clone, Default)]
pub struct Hooks {
    config: HashMap<HookPhase, Vec<String>>,
    handlers: HashMap<String, HookHandler>,
}

impl Hooks {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn default_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".config/muse-cli-bridge/hooks.yaml")
    }

    /// Load from disk; missing/unreadable/malformed means no hooks.
    pub fn load(path: &Path) -> Self {
        match std::fs::read_to_string(path) {
            Ok(raw) => Self::from_yaml_str(&raw),
            Err(_) => Self::empty(),
        }
    }

    pub fn from_yaml_str(raw: &str) -> Self {
        let mut hooks = Self::empty();
        let parsed: Result<serde_yaml::Value, _> = serde_yaml::from_str(raw);
        if let Ok(serde_yaml::Value::Mapping(map)) = parsed {
            for phase in [HookPhase::PreTool, HookPhase::PostTool, HookPhase::OnEvent] {
                let key = serde_yaml::Value::String(phase.as_str().to_string());
                let names = match map.get(&key) {
                    Some(serde_yaml::Value::String(one)) if !one.is_empty() => vec![one.clone()],
                    Some(serde_yaml::Value::Sequence(items)) => items
                        .iter()
                        .filter_map(|i| i.as_str().filter(|s| !s.is_empty()).map(str::to_string))
                        .collect(),
                    _ => Vec::new(),
                };
                hooks.config.insert(phase, names);
            }
        }
        hooks
    }

    /// Configure names programmatically (same shape as hooks.yaml).
    pub fn configure(&mut self, phase: HookPhase, names: Vec<String>) {
        self.config
            .insert(phase, names.into_iter().filter(|n| !n.is_empty()).collect());
    }

    pub fn register(&mut self, phase: HookPhase, name: &str, handler: HookHandler) {
        if !name.is_empty() {
            self.handlers
                .insert(format!("{}:{name}", phase.as_str()), handler);
        }
    }

    pub fn register_sync<F>(&mut self, phase: HookPhase, name: &str, f: F)
    where
        F: Fn(HookContext) -> Result<(), String> + Send + Sync + 'static,
    {
        let f = Arc::new(f);
        self.register(
            phase,
            name,
            Arc::new(move |ctx| {
                let f = f.clone();
                Box::pin(async move { f(ctx) })
            }),
        );
    }

    pub fn names(&self, phase: HookPhase) -> Vec<String> {
        self.config.get(&phase).cloned().unwrap_or_default()
    }

    /// `hook list` JSON view: phase -> configured names.
    pub fn list_json(&self) -> Value {
        json!({
            "pre_tool": self.names(HookPhase::PreTool),
            "post_tool": self.names(HookPhase::PostTool),
            "on_event": self.names(HookPhase::OnEvent),
        })
    }

    /// Run a phase's configured hooks in order, swallowing failures.
    pub async fn run(&self, ctx: HookContext) {
        for name in self.names(ctx.phase) {
            let key = format!("{}:{name}", ctx.phase.as_str());
            if let Some(handler) = self.handlers.get(&key) {
                let _ = handler(ctx.clone()).await;
            }
        }
    }

    /// Fire `on_event` hooks with a sanitised, content-free context.
    pub async fn emit(&self, kind: &str, payload: Value) {
        let safe = if payload.is_object() {
            sanitize(&payload)
        } else {
            json!({})
        };
        self.run(HookContext {
            phase: HookPhase::OnEvent,
            tool: None,
            kind: Some(kind.to_string()),
            arguments: json!({}),
            payload: safe,
        })
        .await;
    }
}

/// Named tool collection applying hooks around every call.
pub struct ToolRegistry {
    tools: Vec<Tool>,
    pub hooks: Hooks,
}

impl ToolRegistry {
    pub fn new(hooks: Hooks) -> Self {
        Self {
            tools: Vec::new(),
            hooks,
        }
    }

    pub fn register(&mut self, tool: Tool) -> Result<(), ToolError> {
        if self.tools.iter().any(|t| t.name == tool.name) {
            return Err(ToolError::Fixed("duplicate tool"));
        }
        self.tools.push(tool);
        Ok(())
    }

    /// Tools in registration order (deterministic for MCP and CLI).
    pub fn list(&self) -> &[Tool] {
        &self.tools
    }

    pub fn names(&self) -> Vec<&str> {
        self.tools.iter().map(|t| t.name.as_str()).collect()
    }

    /// `tool list` JSON view, derived from the same registry MCP advertises.
    pub fn list_json(&self) -> Value {
        Value::Array(self.tools.iter().map(Tool::to_mcp).collect())
    }

    /// Dispatch one call: pre_tool -> handler -> post_tool -> on_event.
    pub async fn call(&self, name: &str, arguments: Value) -> Result<Value, ToolError> {
        let tool = self
            .tools
            .iter()
            .find(|t| t.name == name)
            .ok_or_else(|| ToolError::UnknownTool(name.to_string()))?;
        let args = if arguments.is_object() {
            arguments
        } else {
            json!({})
        };
        let safe_args = sanitize(&args);
        let ctx = |phase| HookContext {
            phase,
            tool: Some(tool.name.clone()),
            kind: None,
            arguments: safe_args.clone(),
            payload: json!({}),
        };
        self.hooks.run(ctx(HookPhase::PreTool)).await;
        let result = (tool.handler)(args).await;
        self.hooks.run(ctx(HookPhase::PostTool)).await;
        let value = result?;
        self.hooks
            .emit("tool.called", json!({"tool": tool.name}))
            .await;
        Ok(value)
    }
}

/// Build the canonical 16-tool registry bound to one backend dispatch.
pub fn build_tool_registry(backend: Arc<dyn ToolBackend>, hooks: Hooks) -> ToolRegistry {
    let mut registry = ToolRegistry::new(hooks);
    for spec in tool_specs() {
        let backend = backend.clone();
        let name = spec.name;
        let handler: ToolHandler = Arc::new(move |args| {
            let backend = backend.clone();
            Box::pin(async move { backend.call(name, args).await })
        });
        let tool = Tool::new(spec.name, spec.description, spec.input_schema, handler)
            .expect("canonical tool specs are valid");
        registry
            .register(tool)
            .expect("canonical tool names are unique");
    }
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct Echo;
    #[async_trait]
    impl ToolBackend for Echo {
        async fn call(&self, name: &str, args: Value) -> Result<Value, ToolError> {
            Ok(json!({"name": name, "args": args}))
        }
    }

    #[test]
    fn sixteen_exact_names() {
        assert_eq!(
            tool_names(),
            vec![
                "muse_status",
                "muse_chat",
                "muse_new_chat",
                "muse_read_last",
                "muse_goals",
                "muse_ideas",
                "muse_feed",
                "muse_generate_image",
                "muse_generate_video",
                "muse_doctor",
                "muse_plan",
                "muse_grill",
                "muse_goal",
                "muse_replay",
                "muse_approve",
                "muse_raw",
            ]
        );
    }

    #[tokio::test]
    async fn registry_hooks_order_and_sanitized_args() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let mut hooks =
            Hooks::from_yaml_str("pre_tool: [a]\npost_tool: a\non_event: [b, missing]\n");
        for (phase, label) in [
            (HookPhase::PreTool, "pre"),
            (HookPhase::PostTool, "post"),
            (HookPhase::OnEvent, "event"),
        ] {
            let seen = seen.clone();
            hooks.register_sync(
                phase,
                if label == "event" { "b" } else { "a" },
                move |ctx| {
                    seen.lock()
                        .unwrap()
                        .push((label, ctx.arguments.clone(), ctx.kind.clone()));
                    if label == "pre" {
                        return Err("hook failure is swallowed".into());
                    }
                    Ok(())
                },
            );
        }
        let registry = build_tool_registry(Arc::new(Echo), hooks);
        let out = registry
            .call("muse_chat", json!({"message": "hi", "api_key": "shh"}))
            .await
            .unwrap();
        assert_eq!(out["name"], "muse_chat");
        let seen = seen.lock().unwrap();
        let labels: Vec<_> = seen.iter().map(|(l, _, _)| *l).collect();
        assert_eq!(labels, vec!["pre", "post", "event"]);
        assert_eq!(seen[0].1, json!({"message": "hi"}));
        assert_eq!(seen[2].2.as_deref(), Some("tool.called"));
    }

    #[tokio::test]
    async fn registry_rejects_duplicate_and_unknown() {
        let mut registry = build_tool_registry(Arc::new(Echo), Hooks::empty());
        let dup = registry.list()[0].clone();
        assert!(registry.register(dup).is_err());
        assert!(matches!(
            registry.call("nope", json!({})).await,
            Err(ToolError::UnknownTool(_))
        ));
        assert!(Hooks::from_yaml_str(":: not yaml: [")
            .names(HookPhase::PreTool)
            .is_empty());
    }
}
