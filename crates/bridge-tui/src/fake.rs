//! In-memory fake transport for tests and demo mode.

use crate::protocol::BridgeError;
use crate::transport::{Transport, TransportEvent};
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

type Responder = Arc<dyn Fn(&Value) -> Vec<String> + Send + Sync>;

struct FakeState {
    sent: Vec<String>,
    receiver: Option<mpsc::UnboundedReceiver<TransportEvent>>,
}

/// Answers every request with a small canned result per method unless a
/// responder or scripted result/error overrides it. Push unsolicited
/// events with `inject_event`; inspect traffic with `sent_methods`.
pub struct FakeTransport {
    state: Mutex<FakeState>,
    tx: mpsc::UnboundedSender<TransportEvent>,
    responder: Mutex<Option<Responder>>,
    results: Mutex<HashMap<String, Value>>,
    errors: Mutex<HashMap<String, Value>>,
}

impl Default for FakeTransport {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeTransport {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        FakeTransport {
            state: Mutex::new(FakeState {
                sent: Vec::new(),
                receiver: Some(rx),
            }),
            tx,
            responder: Mutex::new(None),
            results: Mutex::new(HashMap::new()),
            errors: Mutex::new(HashMap::new()),
        }
    }

    pub fn with_responder<F>(responder: F) -> Self
    where
        F: Fn(&Value) -> Vec<String> + Send + Sync + 'static,
    {
        let fake = FakeTransport::new();
        *fake.responder.lock().unwrap() = Some(Arc::new(responder));
        fake
    }

    pub fn set_result(&self, method: &str, result: Value) {
        self.results
            .lock()
            .unwrap()
            .insert(method.to_string(), result);
    }

    pub fn set_error(&self, method: &str, error: Value) {
        self.errors
            .lock()
            .unwrap()
            .insert(method.to_string(), error);
    }

    pub fn inject_event(&self, event: &str, data: Value) {
        let _ = self.tx.send(TransportEvent::Line(
            json!({"event": event, "data": data}).to_string(),
        ));
    }

    pub fn inject_line(&self, line: String) {
        let _ = self.tx.send(TransportEvent::Line(line));
    }

    pub fn inject_close(&self, code: Option<i32>) {
        let _ = self.tx.send(TransportEvent::Closed(code));
    }

    pub fn sent_lines(&self) -> Vec<String> {
        self.state.lock().unwrap().sent.clone()
    }

    pub fn sent_requests(&self) -> Vec<Value> {
        self.sent_lines()
            .iter()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    pub fn sent_methods(&self) -> Vec<String> {
        self.sent_requests()
            .iter()
            .filter_map(|r| {
                r.get("method")
                    .and_then(|m| m.as_str())
                    .map(|s| s.to_string())
            })
            .collect()
    }

    pub fn last_request(&self, method: &str) -> Option<Value> {
        self.sent_requests()
            .into_iter()
            .rev()
            .find(|r| r.get("method").and_then(|m| m.as_str()) == Some(method))
    }
}

fn canned_result(method: &str, params: &Value) -> Value {
    match method {
        "connect" => {
            json!({"vm_id": "fake-vm-0001", "chat": {"session_id": null, "title": "main chat"}})
        }
        "login" => json!({"ok": true, "log": ""}),
        "sessions" => json!({"sessions": [
            {"session_id": null, "title": "main chat", "is_thread": false, "pinned": false, "archived": false, "updated_at_ms": 0, "unread": 0}
        ]}),
        "open" => json!({
            "chat": {
                "session_id": params.get("session_id").cloned().unwrap_or(Value::Null),
                "title": params.get("title").and_then(|v| v.as_str()).unwrap_or("main chat"),
            },
            "messages": [],
        }),
        "history" => json!({"messages": []}),
        "send" => json!({"sent": true, "baseline": 0}),
        "new_chat" => {
            json!({"chat": {"session_id": "fake-new", "title": params.get("title").and_then(|v| v.as_str()).unwrap_or("New chat")}})
        }
        "status" => json!({"vm_id": "fake-vm-0001", "sessions": 1, "unread": {"total": 0}}),
        "unread" => json!({"total": 0}),
        "feed" => json!({"units": []}),
        "goals" => json!({"goals": []}),
        "ideas" => json!({"ideas": []}),
        "tasks" => json!({"tasks": []}),
        "task_runs" => json!({"runs": []}),
        "email" => json!({"threads": []}),
        "email_thread" => json!({"messages": []}),
        "files" => json!({"files": []}),
        "ping" => json!({"pong": true}),
        "device_status" => json!({"enrolled": true, "online": true, "local_register": true}),
        "device_approvals" => json!({"approvals": []}),
        "device_approve" | "approve" => json!({
            "approval_id": params.get("approval_id").cloned().unwrap_or(Value::Null),
            "status": if params.get("decision").and_then(|v| v.as_str()) == Some("deny") { "denied" } else { "approved" },
        }),
        "device.workspaces" | "device.workspaces.add" | "device.workspaces.remove" => {
            json!({"roots": []})
        }
        "device.mode" => json!({
            "mode": params.get("mode").and_then(|v| v.as_str()).unwrap_or("on-request")
        }),
        "replay" => json!({"events": []}),
        _ => json!({}),
    }
}

#[async_trait]
impl Transport for FakeTransport {
    async fn send_line(&self, line: String) -> Result<(), BridgeError> {
        self.state.lock().unwrap().sent.push(line.clone());
        let Ok(frame) = serde_json::from_str::<Value>(&line) else {
            return Ok(());
        };
        if let Some(responder) = self.responder.lock().unwrap().clone() {
            for reply in responder(&frame) {
                let _ = self.tx.send(TransportEvent::Line(reply));
            }
            return Ok(());
        }
        let Some(id) = frame.get("id").and_then(|v| v.as_u64()) else {
            return Ok(());
        };
        let method = frame.get("method").and_then(|v| v.as_str()).unwrap_or("");
        if method == "shutdown" {
            return Ok(());
        }
        let reply = if let Some(error) = self.errors.lock().unwrap().get(method).cloned() {
            json!({"id": id, "error": error})
        } else if let Some(result) = self.results.lock().unwrap().get(method).cloned() {
            json!({"id": id, "result": result})
        } else {
            let params = frame.get("params").cloned().unwrap_or_else(|| json!({}));
            json!({"id": id, "result": canned_result(method, &params)})
        };
        let _ = self.tx.send(TransportEvent::Line(reply.to_string()));
        Ok(())
    }

    fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<TransportEvent>> {
        self.state.lock().unwrap().receiver.take()
    }

    async fn close(&self) {
        let _ = self.tx.send(TransportEvent::Closed(Some(0)));
    }
}
