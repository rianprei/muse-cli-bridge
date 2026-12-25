//! Default tool backend: dispatch for the canonical 16 `muse_*` tools
//! (parity: `MCPServer._dispatch` in `adapters/mcp.py`).
//!
//! Collaborators are injected traits: chat engine (muse_chat/status/doctor),
//! personal agent (read_last/goals/ideas/feed/generate_*), workflow
//! (plan/grill/goal/approve), event log (replay) and the bridge raw gate
//! (muse_raw, whose approval gate is the only path to the gateway).
//! Missing collaborators fail with fixed, content-free errors.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{json, Value};

use crate::sanitize::sanitize;
use crate::tools::{ToolBackend, ToolError};
use crate::types::{ChatEngine, ChatRequest, ChunkKind, EngineError};
use crate::workflow::{default_event_log_path, EventLog, WorkflowEngine, WorkflowError};

pub const WORKFLOW_UNAVAILABLE: &str = "workflow unavailable";
pub const WORKFLOW_FAILED: &str = "workflow request failed";
pub const BRIDGE_UNAVAILABLE: &str = "bridge unavailable";
pub const RAW_FAILED: &str = "raw request failed";
pub const DEFAULT_RAW_TIMEOUT: f64 = 30.0;

/// Personal-agent surface (Noise engine in Python): goals/ideas/feed/media.
#[async_trait]
pub trait PersonalAgent: Send + Sync {
    async fn read_last(&self) -> Result<Value, EngineError>;
    async fn goals(&self) -> Result<Value, EngineError>;
    async fn ideas(&self) -> Result<Value, EngineError>;
    async fn feed(&self) -> Result<Value, EngineError>;
    async fn generate_image(&self, prompt: &str) -> Result<Value, EngineError>;
    async fn generate_video(&self, prompt: &str) -> Result<Value, EngineError>;
}

/// Bridge raw gate: `handle({"id":1,"method":"raw","params":{...}})`.
#[async_trait]
pub trait RawBridge: Send + Sync {
    async fn handle(&self, frame: Value) -> Result<Value, EngineError>;
}

/// Credential presence/permissions only — never paths, never values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialStatus {
    pub present: bool,
    pub mode_ok: bool,
}

#[derive(Default)]
pub struct MuseBackend {
    engine: Option<Arc<dyn ChatEngine>>,
    engines: Vec<(String, Arc<dyn ChatEngine>)>,
    personal: Option<Arc<dyn PersonalAgent>>,
    workflow: Option<Arc<dyn WorkflowEngine>>,
    event_log: Option<Arc<EventLog>>,
    bridge: Option<Arc<dyn RawBridge>>,
    credentials: Vec<(&'static str, Option<CredentialStatus>)>,
    session_id: Mutex<Option<String>>,
}

impl MuseBackend {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn with_engine(mut self, engine: Arc<dyn ChatEngine>) -> Self {
        self.engine = Some(engine);
        self
    }
    /// Named engines reported by muse_status/muse_doctor, in order.
    pub fn with_engines(mut self, engines: Vec<(String, Arc<dyn ChatEngine>)>) -> Self {
        self.engines = engines;
        self
    }
    pub fn with_personal(mut self, personal: Arc<dyn PersonalAgent>) -> Self {
        self.personal = Some(personal);
        self
    }
    pub fn with_workflow(mut self, workflow: Arc<dyn WorkflowEngine>) -> Self {
        self.workflow = Some(workflow);
        self
    }
    pub fn with_event_log(mut self, log: Arc<EventLog>) -> Self {
        self.event_log = Some(log);
        self
    }
    pub fn with_bridge(mut self, bridge: Arc<dyn RawBridge>) -> Self {
        self.bridge = Some(bridge);
        self
    }
    pub fn with_credentials(
        mut self,
        credentials: Vec<(&'static str, Option<CredentialStatus>)>,
    ) -> Self {
        self.credentials = credentials;
        self
    }

    async fn chat(&self, args: &Value) -> Result<Value, ToolError> {
        let message = args
            .get("message")
            .or_else(|| args.get("prompt"))
            .and_then(Value::as_str)
            .filter(|m| !m.is_empty())
            .ok_or(ToolError::InvalidParams(
                "message must be a non-empty string",
            ))?;
        let optional = |key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let engine = self
            .engine
            .clone()
            .ok_or(ToolError::Engine(EngineError::unavailable()))?;
        let req = ChatRequest {
            messages: vec![json!({"role": "user", "content": message})],
            model: optional("model"),
            engine: optional("engine"),
            workspace: optional("workspace"),
            stream: true,
            ..ChatRequest::default()
        };
        let mut stream = engine.stream(req).await?;
        let mut parts = String::new();
        let mut final_text = String::new();
        while let Some(item) = stream.next().await {
            let chunk = item?;
            match chunk.kind {
                ChunkKind::TextDelta => parts.push_str(&chunk.text),
                ChunkKind::Final => final_text = chunk.text,
                ChunkKind::Error => return Err(ToolError::Engine(EngineError::internal())),
                _ => {}
            }
        }
        Ok(Value::String(if parts.is_empty() {
            final_text
        } else {
            parts
        }))
    }

    async fn status(&self) -> String {
        let mut lines = Vec::new();
        for (name, engine) in &self.engines {
            lines.push(format!("{name}: {}", engine.health().await.status.as_str()));
        }
        if lines.is_empty() {
            "no engines configured".to_string()
        } else {
            lines.join("\n")
        }
    }

    async fn doctor(&self) -> String {
        let mut lines = vec![self.status().await];
        for key in ["official", "noise", "cdp"] {
            match self.credentials.iter().find(|(k, _)| *k == key) {
                Some((_, Some(cred))) => lines.push(format!(
                    "credential {key}: present={} mode_ok={}",
                    cred.present, cred.mode_ok
                )),
                _ => lines.push(format!("credential {key}: unknown")),
            }
        }
        lines.join("\n")
    }

    fn personal(&self) -> Result<Arc<dyn PersonalAgent>, ToolError> {
        self.personal
            .clone()
            .ok_or(ToolError::Engine(EngineError::internal()))
    }

    async fn generate(&self, image: bool, args: &Value) -> Result<Value, ToolError> {
        let prompt = args
            .get("prompt")
            .and_then(Value::as_str)
            .filter(|p| !p.is_empty())
            .ok_or(ToolError::InvalidParams(
                "prompt must be a non-empty string",
            ))?;
        let personal = self.personal()?;
        let value = if image {
            personal.generate_image(prompt).await?
        } else {
            personal.generate_video(prompt).await?
        };
        Ok(value)
    }

    async fn workflow_call(
        &self,
        call: impl std::future::Future<Output = Result<Value, WorkflowError>>,
    ) -> Result<Value, ToolError> {
        match call.await {
            Ok(v) => Ok(v),
            Err(WorkflowError::Unavailable) => Err(ToolError::Fixed(WORKFLOW_UNAVAILABLE)),
            Err(_) => Err(ToolError::Fixed(WORKFLOW_FAILED)),
        }
    }

    fn workflow(&self) -> Result<Arc<dyn WorkflowEngine>, ToolError> {
        self.workflow
            .clone()
            .ok_or(ToolError::Fixed(WORKFLOW_UNAVAILABLE))
    }

    async fn raw(&self, args: &Value) -> Result<Value, ToolError> {
        let bridge = self
            .bridge
            .clone()
            .ok_or(ToolError::Fixed(BRIDGE_UNAVAILABLE))?;
        let mut params = json!({
            "method": args.get("method").cloned().unwrap_or(Value::Null),
            "body": args.get("body").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!({})),
            "params": args.get("params").filter(|v| !v.is_null()).cloned().unwrap_or_else(|| json!({})),
            "timeout": args.get("timeout").cloned().unwrap_or_else(|| json!(DEFAULT_RAW_TIMEOUT)),
        });
        if let Some(approval_id) = args.get("approval_id").and_then(Value::as_str) {
            params["approval_id"] = json!(approval_id);
        }
        let response = bridge
            .handle(json!({"id": 1, "method": "raw", "params": params}))
            .await
            .map_err(|_| ToolError::Fixed(RAW_FAILED))?;
        if !response.is_object() || response.get("error").is_some() {
            return Err(ToolError::Fixed(RAW_FAILED));
        }
        let result = response.get("result").cloned().unwrap_or(response);
        Ok(sanitize(&result))
    }
}

fn required_string<'a>(
    args: &'a Value,
    key: &str,
    msg: &'static str,
) -> Result<&'a str, ToolError> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or(ToolError::InvalidParams(msg))
}

#[async_trait]
impl ToolBackend for MuseBackend {
    async fn call(&self, name: &str, args: Value) -> Result<Value, ToolError> {
        match name {
            "muse_chat" => self.chat(&args).await,
            "muse_status" => Ok(Value::String(self.status().await)),
            "muse_new_chat" => {
                let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
                if let Ok(mut slot) = self.session_id.lock() {
                    *slot = Some(id.clone());
                }
                Ok(Value::String(format!("new chat session: {id}")))
            }
            "muse_read_last" => Ok(self.personal()?.read_last().await?),
            "muse_goals" => Ok(self.personal()?.goals().await?),
            "muse_ideas" => Ok(self.personal()?.ideas().await?),
            "muse_feed" => Ok(self.personal()?.feed().await?),
            "muse_generate_image" => self.generate(true, &args).await,
            "muse_generate_video" => self.generate(false, &args).await,
            "muse_doctor" => Ok(Value::String(self.doctor().await)),
            "muse_plan" => {
                let prompt = required_string(&args, "prompt", "prompt must be a string")?;
                let wf = self.workflow()?;
                self.workflow_call(wf.plan(prompt)).await
            }
            "muse_grill" => {
                let plan_text = required_string(&args, "plan_text", "plan_text must be a string")?;
                let wf = self.workflow()?;
                self.workflow_call(wf.grill(plan_text)).await
            }
            "muse_goal" => {
                let title = required_string(&args, "title", "title must be a string")?;
                let wf = self.workflow()?;
                self.workflow_call(wf.goal(title)).await
            }
            "muse_approve" => {
                let approval_id = args.get("approval_id").and_then(Value::as_str);
                let decision = args.get("decision").and_then(Value::as_str);
                let (approval_id, decision) = match (approval_id, decision) {
                    (Some(a), Some(d)) => (a, d),
                    _ => {
                        return Err(ToolError::InvalidParams(
                            "approval_id and decision must be strings",
                        ))
                    }
                };
                let wf = self.workflow()?;
                self.workflow_call(wf.approve(approval_id, decision)).await
            }
            "muse_replay" => {
                let after = args.get("after_seq").cloned().unwrap_or_else(|| json!(0));
                let session = args.get("session").cloned().unwrap_or(Value::Null);
                let after_seq = after.as_u64().filter(|_| after.is_u64());
                let session_ok = session.is_null() || session.is_string();
                let after_seq = match (after_seq, session_ok) {
                    (Some(n), true) => n,
                    _ => return Err(ToolError::InvalidParams("invalid replay parameters")),
                };
                let log = self
                    .event_log
                    .clone()
                    .unwrap_or_else(|| Arc::new(EventLog::new(default_event_log_path())));
                Ok(json!({"events": log.replay(session.as_str(), after_seq)}))
            }
            "muse_raw" => self.raw(&args).await,
            other => Err(ToolError::UnknownTool(other.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakePersonal;
    #[async_trait]
    impl PersonalAgent for FakePersonal {
        async fn read_last(&self) -> Result<Value, EngineError> {
            Ok(json!({"title": "last"}))
        }
        async fn goals(&self) -> Result<Value, EngineError> {
            Ok(json!(["g1"]))
        }
        async fn ideas(&self) -> Result<Value, EngineError> {
            Ok(json!(["i1"]))
        }
        async fn feed(&self) -> Result<Value, EngineError> {
            Ok(json!(["f1"]))
        }
        async fn generate_image(&self, prompt: &str) -> Result<Value, EngineError> {
            Ok(json!({"image": prompt}))
        }
        async fn generate_video(&self, prompt: &str) -> Result<Value, EngineError> {
            Ok(json!({"video": prompt}))
        }
    }

    struct FakeBridge;
    #[async_trait]
    impl RawBridge for FakeBridge {
        async fn handle(&self, frame: Value) -> Result<Value, EngineError> {
            assert_eq!(frame["method"], "raw");
            assert_eq!(frame["params"]["approval_id"], "ap-1");
            assert_eq!(frame["params"]["timeout"], 30.0);
            Ok(json!({"result": {"ok": true, "api_key": "shh"}}))
        }
    }

    #[tokio::test]
    async fn personal_raw_and_new_chat_dispatch() {
        let backend = MuseBackend::new()
            .with_personal(Arc::new(FakePersonal))
            .with_bridge(Arc::new(FakeBridge));
        assert_eq!(
            backend.call("muse_goals", json!({})).await.unwrap(),
            json!(["g1"])
        );
        assert_eq!(
            backend
                .call("muse_generate_image", json!({"prompt": "cat"}))
                .await
                .unwrap(),
            json!({"image": "cat"})
        );
        assert!(matches!(
            backend.call("muse_generate_video", json!({})).await,
            Err(ToolError::InvalidParams(_))
        ));
        let raw = backend
            .call(
                "muse_raw",
                json!({"method": "chat.history", "approval_id": "ap-1"}),
            )
            .await
            .unwrap();
        assert_eq!(raw, json!({"ok": true}), "raw result is sanitised");
        let new_chat = backend.call("muse_new_chat", json!({})).await.unwrap();
        assert!(new_chat.as_str().unwrap().starts_with("new chat session: "));
    }
    struct FakeWorkflow;
    #[async_trait]
    impl crate::workflow::WorkflowEngine for FakeWorkflow {
        async fn plan(&self, prompt: &str) -> Result<Value, crate::workflow::WorkflowError> {
            Ok(json!({"plan": prompt}))
        }
        async fn grill(&self, plan_text: &str) -> Result<Value, crate::workflow::WorkflowError> {
            Ok(json!({"grill": plan_text}))
        }
        async fn goal(&self, title: &str) -> Result<Value, crate::workflow::WorkflowError> {
            Ok(json!({"goal": title}))
        }
        async fn approve(
            &self,
            approval_id: &str,
            decision: &str,
        ) -> Result<Value, crate::workflow::WorkflowError> {
            Ok(json!({"approval_id": approval_id, "decision": decision}))
        }
    }

    #[tokio::test]
    async fn all_sixteen_tools_dispatch_with_injected_collaborators() {
        use crate::types::FakeEngine;
        let dir = std::env::temp_dir().join(format!(
            "bridge-server-test-{}-backend16",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let log = Arc::new(EventLog::new(dir.join("events.jsonl")));
        let engine = Arc::new(FakeEngine::text("answer"));
        let backend = MuseBackend::new()
            .with_engine(engine.clone())
            .with_engines(vec![("fake".into(), engine)])
            .with_personal(Arc::new(FakePersonal))
            .with_workflow(Arc::new(FakeWorkflow))
            .with_event_log(log)
            .with_bridge(Arc::new(FakeBridge))
            .with_credentials(vec![(
                "noise",
                Some(CredentialStatus {
                    present: true,
                    mode_ok: true,
                }),
            )]);
        let cases: Vec<(&str, Value, Value)> = vec![
            ("muse_status", json!({}), json!("fake: ok")),
            ("muse_chat", json!({"message": "hi"}), json!("answer")),
            ("muse_read_last", json!({}), json!({"title": "last"})),
            ("muse_goals", json!({}), json!(["g1"])),
            ("muse_ideas", json!({}), json!(["i1"])),
            ("muse_feed", json!({}), json!(["f1"])),
            (
                "muse_generate_image",
                json!({"prompt": "cat"}),
                json!({"image": "cat"}),
            ),
            (
                "muse_generate_video",
                json!({"prompt": "dog"}),
                json!({"video": "dog"}),
            ),
            (
                "muse_plan",
                json!({"prompt": "ship"}),
                json!({"plan": "ship"}),
            ),
            (
                "muse_grill",
                json!({"plan_text": "p"}),
                json!({"grill": "p"}),
            ),
            ("muse_goal", json!({"title": "t"}), json!({"goal": "t"})),
            ("muse_replay", json!({}), json!({"events": []})),
            (
                "muse_approve",
                json!({"approval_id": "ap-9", "decision": "yes"}),
                json!({"approval_id": "ap-9", "decision": "yes"}),
            ),
            (
                "muse_raw",
                json!({"method": "chat.history", "approval_id": "ap-1"}),
                json!({"ok": true}),
            ),
        ];
        for (name, args, expected) in cases {
            assert_eq!(backend.call(name, args).await.unwrap(), expected, "{name}");
        }
        let new_chat = backend.call("muse_new_chat", json!({})).await.unwrap();
        assert!(new_chat.as_str().unwrap().starts_with("new chat session: "));
        let doctor = backend.call("muse_doctor", json!({})).await.unwrap();
        let doctor = doctor.as_str().unwrap();
        assert!(doctor.contains("fake: ok"), "{doctor}");
        assert!(doctor.contains("credential noise: present=true mode_ok=true"));
        assert!(doctor.contains("credential official: unknown"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn required_args_and_missing_collaborators_are_fixed_errors() {
        let bare = MuseBackend::new();
        // Required-arg validation (-32602 class) per tool.
        for (name, args) in [
            ("muse_chat", json!({})),
            ("muse_chat", json!({"message": ""})),
            ("muse_generate_image", json!({})),
            ("muse_generate_video", json!({"prompt": 3})),
            ("muse_plan", json!({})),
            ("muse_grill", json!({})),
            ("muse_goal", json!({})),
            ("muse_approve", json!({"approval_id": "x"})),
            ("muse_replay", json!({"after_seq": -1})),
            ("muse_replay", json!({"session": 3})),
        ] {
            assert!(
                matches!(
                    bare.call(name, args).await,
                    Err(ToolError::InvalidParams(_))
                ),
                "{name}"
            );
        }
        // Missing collaborators: fixed, content-free failures.
        assert_eq!(
            bare.call("muse_plan", json!({"prompt": "x"})).await,
            Err(ToolError::Fixed(WORKFLOW_UNAVAILABLE))
        );
        assert_eq!(
            bare.call("muse_raw", json!({"method": "m"})).await,
            Err(ToolError::Fixed(BRIDGE_UNAVAILABLE))
        );
        assert!(matches!(
            bare.call("muse_goals", json!({})).await,
            Err(ToolError::Engine(e)) if e.status_code == 500
        ));
        assert!(matches!(
            bare.call("muse_chat", json!({"message": "hi"})).await,
            Err(ToolError::Engine(e)) if e.status_code == 503
        ));
        assert_eq!(
            bare.call("muse_status", json!({})).await.unwrap(),
            json!("no engines configured")
        );
        assert!(matches!(
            bare.call("nope", json!({})).await,
            Err(ToolError::UnknownTool(_))
        ));
    }
}
