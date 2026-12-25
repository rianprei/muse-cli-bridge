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

// ---------------------------------------------------------------------------
// Demo transport: the Rust counterpart of the Bun TUI's
// `MUSE_CLI_TUI_FAKE=1` / `MUSE_CLI_DEMO=1` entry (`muse-tui/src/main.tsx`
// + `test/fake.ts`). Stateful and offline: three chats, a markdown
// transcript with files/card/choices, one pending device approval that
// really settles, and a `send` that streams draft -> message -> idle.
// No network, no credentials, no real device command ever runs.
// ---------------------------------------------------------------------------

struct DemoState {
    seq: i64,
    messages: Vec<Value>,
    approvals: Vec<Value>,
    mode: String,
    roots: Vec<String>,
}

fn demo_now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

fn demo_seed_messages(now: i64) -> Vec<Value> {
    vec![
        json!({"seq": 1, "id": "demo-1", "role": "user",
               "text": "Resume o plano da semana em markdown", "at_ms": now - 180_000}),
        json!({"seq": 2, "id": "demo-2", "role": "assistant", "at_ms": now - 120_000,
        "text": "# Plano da semana\n\nFoco em **entregar a TUI** com *paridade real* e `cargo test` verde.\n\n- [x] chat list + transcript\n- [ ] palette com 53 métodos\n- aprovações no painel\n\n```rust\nlet ok = run_tui_demo().await;\n```\n\n| frente | estado |\n|---|---|\n| TUI | PTY |\n| Noise | live |\n\nDetalhes em [example.com](https://example.com/plano).",
        "files": [
            {"path": "relatorio.png", "kind": "image", "label": "relatorio.png", "byte_len": 2048},
            {"path": "notas.pdf", "kind": "document", "label": "notas.pdf", "byte_len": 51200}
        ]}),
        json!({"seq": 3, "id": "demo-3", "role": "assistant", "at_ms": now - 60_000, "text": "",
               "card": {"id": "demo-card", "kind": "browser_task", "title": "Pesquisa concluída",
                        "subtitle": "Relatório da frente TUI pronto para revisar",
                        "url": "https://example.com/relatorio", "status": "completed"}}),
        json!({"seq": 4, "id": "demo-4", "role": "assistant", "at_ms": now - 30_000,
               "text": "Quer que eu siga por qual caminho?",
               "choices": [{"id": "demo-choice", "options": ["Detalhar o plano", "Resumir em 3 linhas"]}]}),
    ]
}

/// A seeded fake bridge for demo mode and PTY proof runs.
pub fn demo_transport() -> Arc<FakeTransport> {
    let now = demo_now_ms();
    let state = Arc::new(Mutex::new(DemoState {
        seq: 4,
        messages: demo_seed_messages(now),
        approvals: vec![json!({
            "approval_id": "demo-approval-1",
            "action": "system.run",
            "detail": "system.run · ls -la ~/projeto",
            "status": "pending",
        })],
        mode: "on-request".to_string(),
        roots: vec!["/home/demo/projeto".to_string()],
    }));
    Arc::new(FakeTransport::with_responder(move |frame| {
        demo_reply(&state, frame)
    }))
}

fn demo_result(id: u64, result: Value) -> String {
    json!({"id": id, "result": result}).to_string()
}

fn demo_event(event: &str, data: Value) -> String {
    json!({"event": event, "data": data}).to_string()
}

fn demo_reply(state: &Arc<Mutex<DemoState>>, frame: &Value) -> Vec<String> {
    let Some(id) = frame.get("id").and_then(|v| v.as_u64()) else {
        return Vec::new();
    };
    let method = frame.get("method").and_then(|v| v.as_str()).unwrap_or("");
    let params = frame.get("params").cloned().unwrap_or_else(|| json!({}));
    let now = demo_now_ms();
    let mut st = state.lock().unwrap();
    match method {
        "connect" => vec![
            demo_event("ready", json!({"version": "demo", "demo": true})),
            demo_event("connection", json!({"state": "online"})),
            demo_result(
                id,
                json!({
                    "vm_id": "demo-vm",
                    "identity": {"name": "Muse (demo)"},
                    "chat": {"session_id": null, "title": "main chat"},
                }),
            ),
        ],
        "sessions" => vec![demo_result(
            id,
            json!({"sessions": [
                {"session_id": null, "title": "main chat", "is_thread": false, "pinned": false, "archived": false, "updated_at_ms": now, "unread": 0},
                {"session_id": "demo-plano", "title": "Plano da semana", "is_thread": true, "pinned": true, "archived": false, "updated_at_ms": now - 3_600_000, "unread": 2},
                {"session_id": "demo-ideias", "title": "Ideias de vídeo", "is_thread": true, "pinned": false, "archived": false, "updated_at_ms": now - 86_400_000, "unread": 0},
            ]}),
        )],
        "open" => {
            let sid = params.get("session_id").cloned().unwrap_or(Value::Null);
            let title = params
                .get("title")
                .and_then(|v| v.as_str())
                .unwrap_or("main chat");
            let messages = if sid.is_null() {
                st.messages.clone()
            } else {
                vec![json!({"seq": 1, "id": "demo-side-1", "role": "assistant",
                            "text": format!("Chat **{title}** (demo). Volte com Tab + Enter no main chat."),
                            "at_ms": now - 60_000})]
            };
            vec![demo_result(
                id,
                json!({
                    "chat": {"session_id": sid, "title": title},
                    "messages": messages,
                }),
            )]
        }
        "history" => vec![demo_result(id, json!({"messages": st.messages.clone()}))],
        "send" => {
            let text = params
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let baseline = st.seq;
            st.seq += 1;
            let user = json!({"seq": st.seq, "id": format!("demo-{}", st.seq), "role": "user",
                              "text": text, "at_ms": now});
            st.messages.push(user.clone());
            st.seq += 1;
            let reply_text = format!(
                "Recebi: **{text}**\n\n- demo sem rede\n- resposta via `FakeTransport`\n\nCtrl+K abre a palette de 53 métodos."
            );
            let reply = json!({"seq": st.seq, "id": format!("demo-{}", st.seq), "role": "assistant",
                               "text": reply_text, "at_ms": now + 1});
            st.messages.push(reply.clone());
            let draft = json!({"seq": st.seq, "id": format!("demo-{}", st.seq), "role": "assistant",
                               "text": "Recebi: **", "at_ms": now});
            vec![
                demo_result(id, json!({"sent": true, "baseline": baseline})),
                demo_event("thinking", json!({"session_id": null, "since_ms": now})),
                demo_event("draft", json!({"session_id": null, "message": draft})),
                demo_event("message", json!({"session_id": null, "message": user})),
                demo_event("message", json!({"session_id": null, "message": reply})),
                demo_event("idle", json!({"session_id": null, "replied": true})),
            ]
        }
        "new_chat" => vec![demo_result(
            id,
            json!({"chat": {
                "session_id": "demo-new",
                "title": params.get("title").and_then(|v| v.as_str()).unwrap_or("New chat"),
            }}),
        )],
        "status" => vec![demo_result(
            id,
            json!({"vm_id": "demo-vm", "sessions": 3, "unread": {"total": 2}}),
        )],
        "unread" => vec![demo_result(id, json!({"total": 2}))],
        "ping" => vec![demo_result(id, json!({"pong": true}))],
        "device_status" => vec![demo_result(
            id,
            json!({"enrolled": true, "online": true, "local_register": true}),
        )],
        "device_approvals" => vec![demo_result(id, json!({"approvals": st.approvals.clone()}))],
        "device_approve" | "approve" => {
            let approval_id = params
                .get("approval_id")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            st.approvals
                .retain(|a| a.get("approval_id").and_then(|v| v.as_str()) != Some(approval_id));
            let denied = params.get("decision").and_then(|v| v.as_str()) == Some("deny");
            vec![demo_result(
                id,
                json!({
                    "approval_id": approval_id,
                    "status": if denied { "denied" } else { "approved" },
                }),
            )]
        }
        "device.mode" => {
            if let Some(mode) = params.get("mode").and_then(|v| v.as_str()) {
                st.mode = mode.to_string();
            }
            vec![demo_result(id, json!({"mode": st.mode.clone()}))]
        }
        "device.workspaces" => vec![demo_result(id, json!({"roots": st.roots.clone()}))],
        "device.workspaces.add" => {
            if let Some(path) = params.get("path").and_then(|v| v.as_str()) {
                if !st.roots.iter().any(|r| r == path) {
                    st.roots.push(path.to_string());
                }
            }
            vec![demo_result(id, json!({"roots": st.roots.clone()}))]
        }
        "device.workspaces.remove" => {
            if let Some(path) = params.get("path").and_then(|v| v.as_str()) {
                st.roots.retain(|r| r != path);
            }
            vec![demo_result(id, json!({"roots": st.roots.clone()}))]
        }
        "feed" => vec![demo_result(
            id,
            json!({"units": [
                {"id": "demo-feed-1", "title": "Edição demo de hoje", "summary": "Resumo do feed (demo)", "date": "hoje"}
            ]}),
        )],
        "goals" => vec![demo_result(
            id,
            json!({"goals": [
                {"id": "demo-goal-1", "title": "Paridade da TUI Rust", "status": "active", "subtitle": "PTY + markdown + palette"}
            ]}),
        )],
        "ideas" => vec![demo_result(
            id,
            json!({"ideas": [
                {"id": "demo-idea-1", "title": "Demo gravável em PTY", "summary": "Captura textual redigida"}
            ]}),
        )],
        "tasks" => vec![demo_result(
            id,
            json!({"tasks": [
                {"id": "demo-task-1", "title": "Revisar aprovações", "schedule": "diário 09:00", "enabled": true}
            ]}),
        )],
        "task_runs" => vec![demo_result(id, json!({"runs": []}))],
        "email" => vec![demo_result(
            id,
            json!({"threads": [
                {"id": "demo-mail-1", "subject": "Bem-vindo ao demo", "last_from": "Muse", "preview": "Sem rede, sem segredos."}
            ]}),
        )],
        "email_thread" => vec![demo_result(
            id,
            json!({"messages": [
                {"id": "demo-mail-m1", "from": "Muse", "subject": "Bem-vindo ao demo", "text": "Thread demo."}
            ]}),
        )],
        "files" => vec![demo_result(
            id,
            json!({"files": [
                {"path": "relatorio.png", "kind": "image", "label": "relatorio.png", "byte_len": 2048, "seq": 2},
                {"path": "notas.pdf", "kind": "document", "label": "notas.pdf", "byte_len": 51200, "seq": 2}
            ]}),
        )],
        "replay" | "event_log" => vec![demo_result(id, json!({"events": []}))],
        "shutdown" => Vec::new(),
        _ => vec![demo_result(id, json!({}))],
    }
}
