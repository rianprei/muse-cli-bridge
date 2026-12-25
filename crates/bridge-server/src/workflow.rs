//! Event log + plan/grill/goal workflow (parity: `workflow.py` core).
//!
//! The log is append-only JSONL, mode 0600, with monotonic `seq` re-scanned
//! on every append and credential-bearing keys dropped by [`sanitize`].
//! Approval inbox / background agents / memory / worktrees from
//! `workflow.py` belong to bridge-core/device in the Rust split; here
//! `approve` is an injectable trait method with a typed unavailable error.
//!
//! TODO(parity): cross-process `flock` around scan+write (Python uses
//! fcntl.flock). In-process appends are serialised by a mutex; a second
//! process appending concurrently can still race on `seq`.

use std::fs::OpenOptions;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{json, Value};

use crate::sanitize::{redact_text_limit, sanitize};
use crate::types::{ChatEngine, ChatRequest, ChunkKind, EngineError};

pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
pub const NO_TEXT_REPLY: &str = "[workflow error: no text response]";

const PLAN_SYSTEM: &str = "You are a meticulous planning assistant. Produce a concise, actionable plan with explicit steps and verification criteria. Do not ask questions.";
const GRILL_SYSTEM: &str = "You are a rigorous reviewer. Stress-test the plan for gaps, risky assumptions, missing rollback and unclear success criteria. Be specific.";
const GOAL_SYSTEM: &str = "You turn a short goal title into a concrete, measurable goal statement with a first next action. Keep it brief and do not ask questions.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkflowError {
    Unavailable,
    Failed,
    PayloadTooLarge,
    Invalid(&'static str),
    Engine(EngineError),
    Io,
}

impl std::fmt::Display for WorkflowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            WorkflowError::Unavailable => write!(f, "workflow unavailable"),
            WorkflowError::Failed => write!(f, "workflow request failed"),
            WorkflowError::PayloadTooLarge => write!(f, "event payload too large"),
            WorkflowError::Invalid(m) => write!(f, "{m}"),
            WorkflowError::Engine(e) => write!(f, "{e}"),
            WorkflowError::Io => write!(f, "event log io error"),
        }
    }
}
impl std::error::Error for WorkflowError {}

pub fn default_event_log_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".config/muse-cli-bridge/events.jsonl")
}

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

pub(crate) fn ensure_parent_0700(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    Ok(())
}

pub(crate) fn set_mode_0600(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
}

/// Append-only JSONL event log with monotonic sequence numbers.
pub struct EventLog {
    path: PathBuf,
    lock: Mutex<()>,
}

impl EventLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn scan_last_seq(content: &str) -> u64 {
        let mut last = 0u64;
        for line in content.lines() {
            if let Ok(item) = serde_json::from_str::<Value>(line) {
                if let Some(seq) = item.get("seq").and_then(Value::as_u64) {
                    last = last.max(seq);
                }
            }
        }
        last
    }

    /// Write one event and return exactly what was written.
    pub fn append(
        &self,
        kind: &str,
        session: Option<&str>,
        payload: Value,
    ) -> Result<Value, WorkflowError> {
        if kind.len() > MAX_PAYLOAD_BYTES {
            return Err(WorkflowError::PayloadTooLarge);
        }
        let session = match session {
            Some(s) => {
                if s.len() > MAX_PAYLOAD_BYTES {
                    return Err(WorkflowError::PayloadTooLarge);
                }
                Some(redact_text_limit(s, MAX_PAYLOAD_BYTES))
            }
            None => None,
        };
        // Only mapping payloads can be key-filtered; never log an arbitrary
        // scalar/list that might itself be a credential.
        let safe_payload = if payload.is_object() {
            sanitize(&payload)
        } else {
            json!({})
        };
        if serde_json::to_vec(&safe_payload)
            .map(|v| v.len())
            .unwrap_or(usize::MAX)
            > MAX_PAYLOAD_BYTES
        {
            return Err(WorkflowError::PayloadTooLarge);
        }

        let _guard = self.lock.lock().map_err(|_| WorkflowError::Io)?;
        ensure_parent_0700(&self.path).map_err(|_| WorkflowError::Io)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path).map_err(|_| WorkflowError::Io)?;
        set_mode_0600(&self.path);

        let mut content = String::new();
        file.seek(SeekFrom::Start(0))
            .map_err(|_| WorkflowError::Io)?;
        file.read_to_string(&mut content)
            .map_err(|_| WorkflowError::Io)?;
        let seq = Self::scan_last_seq(&content) + 1;

        let mut event = json!({
            "seq": seq,
            "ts": now_secs(),
            "kind": kind,
            "payload": safe_payload,
        });
        if let Some(session) = session {
            event["session"] = Value::String(session);
        }
        let line = serde_json::to_vec(&event).map_err(|_| WorkflowError::Io)?;
        if line.len() > MAX_PAYLOAD_BYTES {
            return Err(WorkflowError::PayloadTooLarge);
        }
        file.seek(SeekFrom::End(0)).map_err(|_| WorkflowError::Io)?;
        // Quarantine a torn tail so the new event stays a separate line.
        if !content.is_empty() && !content.ends_with('\n') {
            file.write_all(b"\n").map_err(|_| WorkflowError::Io)?;
        }
        file.write_all(&line).map_err(|_| WorkflowError::Io)?;
        file.write_all(b"\n").map_err(|_| WorkflowError::Io)?;
        file.sync_all().map_err(|_| WorkflowError::Io)?;
        Ok(event)
    }

    /// Events in sequence order, optionally filtered. Malformed lines and a
    /// missing file are skipped, never an error.
    pub fn replay(&self, session: Option<&str>, after_seq: u64) -> Vec<Value> {
        let content = match std::fs::read_to_string(&self.path) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        let mut events: Vec<Value> = Vec::new();
        for line in content.lines() {
            let item: Value = match serde_json::from_str(line) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let seq = match item.get("seq").and_then(Value::as_u64) {
                Some(s) => s,
                None => continue,
            };
            if seq <= after_seq {
                continue;
            }
            if let Some(want) = session {
                if item.get("session").and_then(Value::as_str) != Some(want) {
                    continue;
                }
            }
            events.push(item);
        }
        events.sort_by_key(|e| e.get("seq").and_then(Value::as_u64).unwrap_or(0));
        events
    }
}

/// Injectable workflow collaborator behind muse_plan/grill/goal/approve.
#[async_trait]
pub trait WorkflowEngine: Send + Sync {
    async fn plan(&self, prompt: &str) -> Result<Value, WorkflowError>;
    async fn grill(&self, plan_text: &str) -> Result<Value, WorkflowError>;
    async fn goal(&self, title: &str) -> Result<Value, WorkflowError>;
    async fn approve(&self, _approval_id: &str, _decision: &str) -> Result<Value, WorkflowError> {
        Err(WorkflowError::Unavailable)
    }
}

/// Plan/grill/goal backed by an injected chat engine + event log.
/// Only secret-free metadata (char counts) is recorded as events.
pub struct LocalWorkflow {
    engine: Arc<dyn ChatEngine>,
    log: Arc<EventLog>,
    workdir: Option<PathBuf>,
}

impl LocalWorkflow {
    pub fn new(engine: Arc<dyn ChatEngine>, log: Arc<EventLog>) -> Self {
        Self {
            engine,
            log,
            workdir: None,
        }
    }
    pub fn with_workdir(mut self, workdir: PathBuf) -> Self {
        self.workdir = Some(workdir);
        self
    }

    async fn ask(&self, system: &str, user: String) -> Result<String, WorkflowError> {
        let req = ChatRequest {
            messages: vec![
                json!({"role": "system", "content": system}),
                json!({"role": "user", "content": user}),
            ],
            stream: true,
            workspace: self
                .workdir
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            ..ChatRequest::default()
        };
        let mut stream = self
            .engine
            .stream(req)
            .await
            .map_err(WorkflowError::Engine)?;
        let mut deltas = String::new();
        let mut finals = String::new();
        while let Some(item) = stream.next().await {
            let chunk = item.map_err(WorkflowError::Engine)?;
            match chunk.kind {
                ChunkKind::TextDelta => deltas.push_str(&chunk.text),
                ChunkKind::Final => finals.push_str(&chunk.text),
                _ => {}
            }
        }
        // Prefer deltas when both exist so a final summary is not doubled.
        let text = if deltas.is_empty() { finals } else { deltas };
        Ok(if text.is_empty() {
            NO_TEXT_REPLY.to_string()
        } else {
            text
        })
    }

    async fn run_text(
        &self,
        kind: &str,
        chars_key: &str,
        input: &str,
        system: &str,
        user: String,
    ) -> Result<String, WorkflowError> {
        self.log.append(
            &format!("{kind}.requested"),
            None,
            json!({chars_key: input.chars().count()}),
        )?;
        let reply = self.ask(system, user).await?;
        let done = if reply == NO_TEXT_REPLY {
            "failed"
        } else {
            "completed"
        };
        self.log.append(
            &format!("{kind}.{done}"),
            None,
            json!({"reply_chars": reply.chars().count()}),
        )?;
        Ok(reply)
    }
}

#[async_trait]
impl WorkflowEngine for LocalWorkflow {
    async fn plan(&self, prompt: &str) -> Result<Value, WorkflowError> {
        let reply = self
            .run_text(
                "plan",
                "prompt_chars",
                prompt,
                PLAN_SYSTEM,
                format!("Create an actionable plan for:\n\n{prompt}"),
            )
            .await?;
        Ok(Value::String(reply))
    }

    async fn grill(&self, plan_text: &str) -> Result<Value, WorkflowError> {
        let reply = self
            .run_text(
                "grill",
                "plan_chars",
                plan_text,
                GRILL_SYSTEM,
                format!("Stress-test this plan:\n\n{plan_text}"),
            )
            .await?;
        Ok(Value::String(reply))
    }

    async fn goal(&self, title: &str) -> Result<Value, WorkflowError> {
        self.log.append(
            "goal.requested",
            None,
            json!({"title_chars": title.chars().count()}),
        )?;
        let reply = self
            .ask(
                GOAL_SYSTEM,
                format!("Turn this goal title into a goal:\n\n{title}"),
            )
            .await?;
        let ok = reply != NO_TEXT_REPLY;
        let event = self.log.append(
            if ok { "goal.completed" } else { "goal.failed" },
            None,
            json!({"title_chars": title.chars().count(), "reply_chars": reply.chars().count()}),
        )?;
        Ok(json!({
            "title": title,
            "reply": reply,
            "seq": event.get("seq").cloned().unwrap_or(Value::Null),
            "status": if ok { "ok" } else { "error" },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::FakeEngine;

    fn tmp_log(name: &str) -> (PathBuf, EventLog) {
        let dir =
            std::env::temp_dir().join(format!("bridge-server-test-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("events.jsonl");
        (dir, EventLog::new(path))
    }

    #[test]
    fn append_replay_monotonic_and_secret_free() {
        let (dir, log) = tmp_log("replay");
        let e1 = log
            .append(
                "plan.requested",
                None,
                json!({"prompt_chars": 3, "api_key": "shh"}),
            )
            .unwrap();
        let e2 = log
            .append("plan.completed", Some("s1"), json!({"reply_chars": 5}))
            .unwrap();
        assert_eq!(e1["seq"], 1);
        assert_eq!(e2["seq"], 2);
        assert!(e1["payload"].get("api_key").is_none());
        // New instance resumes seq from disk.
        let log2 = EventLog::new(dir.join("events.jsonl"));
        assert_eq!(log2.append("x", None, json!({})).unwrap()["seq"], 3);
        assert_eq!(log.replay(None, 1).len(), 2);
        assert_eq!(log.replay(Some("s1"), 0).len(), 1);
        assert!(log.replay(None, 99).is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("events.jsonl"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_skips_malformed_and_torn_tail_quarantined() {
        let (dir, log) = tmp_log("torn");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("events.jsonl"),
            "not json\n{\"seq\": 7, \"kind\": \"a\"}",
        )
        .unwrap();
        let event = log.append("b", None, json!({})).unwrap();
        assert_eq!(event["seq"], 8);
        assert_eq!(log.replay(None, 0).len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn local_workflow_plan_goal_events_have_no_prompt_text() {
        let (dir, log) = tmp_log("workflow");
        let log = Arc::new(log);
        let wf = LocalWorkflow::new(Arc::new(FakeEngine::text("do it")), log.clone());
        assert_eq!(wf.plan("secret prompt text").await.unwrap(), json!("do it"));
        let goal = wf.goal("ship").await.unwrap();
        assert_eq!(goal["status"], "ok");
        let raw = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(!raw.contains("secret prompt"));
        assert!(matches!(
            wf.approve("a1", "approve").await,
            Err(WorkflowError::Unavailable)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
