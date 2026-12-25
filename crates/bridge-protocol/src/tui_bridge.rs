//! JSON-lines TUI bridge: the 53 methods.
//!
//! Implemented in Rust: validation + fixed errors, ping/shutdown/status,
//! send/new_chat via the router, workflow/agent methods via bridge-core,
//! raw route lookup, event_log/replay via the core event log.
//! Read/write surfaces that need the live gateway run natively over
//! the Noise client (see noise.rs) with a route mapping; methods with
//! no native route yet (connect/login/files/download/watch/seen/wake/
//! export) delegate to the installed `muse-cli` subprocess with an
//! allowlisted argv mapping, and a native failure falls back to that
//! delegation before returning a fixed error.

use std::sync::Arc;

use bridge_core::config::{config_dir, read_private_json, write_private_json};
use bridge_core::workflow::{EventLog, Workflow};
use bridge_core::{ChatRequest, Engine};
use futures::StreamExt;
use serde_json::{json, Value};

use crate::methods::{required_params, METHODS};
use crate::noise::{known_vm_id, NoiseEngine};
use crate::router::Router;

/// Map one live gateway chat_event to the TUI Message wire shape.
/// Live fields (proven 2026-12-25): seq, message_id, role, event_name,
/// display_text, occurred_at_ms, payload.status, reply_to_message_id
/// ("" for top-level, a real id for follow-ups).
fn history_message(event: &Value) -> Option<Value> {
    let role = match event.get("role").and_then(|v| v.as_str()) {
        Some("user") => "user",
        Some("assistant") => "assistant",
        _ => return None,
    };
    let payload = event.get("payload").cloned().unwrap_or(json!({}));
    let text = ["display_text", "text"]
        .iter()
        .filter_map(|k| {
            event
                .get(k)
                .and_then(|v| v.as_str())
                .or_else(|| payload.get(k).and_then(|v| v.as_str()))
        })
        .find(|t| !t.is_empty())
        .unwrap_or("");
    if text.is_empty() {
        return None;
    }
    let status = payload
        .get("status")
        .and_then(|v| v.as_str())
        .or_else(|| event.get("status").and_then(|v| v.as_str()));
    Some(json!({
        "seq": event.get("seq").cloned().unwrap_or(json!(0)),
        "id": event.get("message_id").and_then(|v| v.as_str()).unwrap_or(""),
        "role": role,
        "text": text,
        "at_ms": event.get("occurred_at_ms").cloned().unwrap_or(json!(0)),
        "final": role == "user" || status == Some("completed"),
    }))
}

pub struct TuiBridge<E: Engine + 'static> {
    router: Arc<Router>,
    workflow: Workflow<E>,
    noise: NoiseEngine,
    muse_cli_bin: String,
    pub should_shutdown: bool,
}

impl<E: Engine + 'static> TuiBridge<E> {
    pub fn new(router: Arc<Router>, workflow: Workflow<E>) -> Self {
        Self {
            router,
            workflow,
            noise: NoiseEngine::new(),
            muse_cli_bin: std::env::var("MUSE_CLI_BIN").unwrap_or_else(|_| "muse-cli".into()),
            should_shutdown: false,
        }
    }

    fn delegate_argv(method: &str, params: &Value) -> Option<Vec<String>> {
        let id = params.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let sid = params
            .get("session_id")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let argv: Vec<&str> = match method {
            "connect" => vec!["status", "--json"],
            "login" => vec!["login", "--json"],
            "sessions" => vec!["sessions", "--json"],
            "open" => vec!["open", sid, "--json"],
            "history" => vec!["history", sid, "--json"],
            "session_op" => vec![
                "session",
                params.get("op").and_then(|v| v.as_str()).unwrap_or(""),
                sid,
                "--json",
            ],
            "feed" => vec!["feed", "--json"],
            "feed_react" => vec!["feed", "react", "--json"],
            "goals" => vec!["goals", "--json"],
            "goal" => vec!["goal", id, "--json"],
            "ideas" => vec!["ideas", "--json"],
            "idea" => vec!["idea", id, "--json"],
            "idea_exec" => vec!["idea", "exec", id, "--json"],
            "tasks" => vec!["tasks", "--json"],
            "task_runs" => vec!["task", "runs", "--json"],
            "task_run" => vec!["task", "run", id, "--json"],
            "email" => vec!["email", "--json"],
            "email_thread" => vec!["email", "thread", id, "--json"],
            "files" => vec!["files", "--json"],
            "download" => vec![
                "download",
                params.get("path").and_then(|v| v.as_str()).unwrap_or(""),
                "--json",
            ],
            "voices" => vec!["voices", "--json"],
            "voice" => vec!["voice", "--json"],
            "peers" => vec!["peers", "--json"],
            "unread" => vec!["unread", "--json"],
            "seen" => vec!["seen", "--json"],
            "wake" => vec!["wake", "--json"],
            "export_data" => vec!["export", "--json"],
            "feed_prompt" => vec!["feed", "prompt", "--json"],
            "session_start" => vec!["session", "start", "--json"],
            "session_rename" => vec!["session", "rename", sid, "--json"],
            "session_pin" => vec!["session", "pin", sid, "--json"],
            "session_unpin" => vec!["session", "unpin", sid, "--json"],
            "session_archive" => vec!["session", "archive", sid, "--json"],
            "session_unarchive" => vec!["session", "unarchive", sid, "--json"],
            "session_delete" => vec!["session", "delete", sid, "--json"],
            "watch" => vec!["watch", "--json"],
            _ => return None,
        };
        Some(argv.into_iter().map(|s| s.to_string()).collect())
    }

    async fn delegate(&self, method: &str, params: &Value) -> Value {
        let Some(argv) = Self::delegate_argv(method, params) else {
            return json!({"error": "unavailable"});
        };
        match tokio::process::Command::new(&self.muse_cli_bin)
            .args(&argv)
            .output()
            .await
        {
            Ok(out) if out.status.success() => serde_json::from_slice(&out.stdout)
                .unwrap_or_else(|_| json!({"error": "invalid_upstream_json"})),
            _ => json!({"error": "upstream_unavailable"}),
        }
    }

    /// Native Noise route for a TUI method, when one exists.
    fn native_route(method: &str, params: &Value) -> Option<(&'static str, Value)> {
        let id = params.get("id").cloned().unwrap_or(Value::Null);
        let sid = params.get("session_id").cloned().unwrap_or(Value::Null);
        let route = match method {
            "sessions" => ("sessions.list", json!({})),
            "open" | "history" => (
                "chat.history",
                json!({"limit": params.get("limit").cloned().unwrap_or(json!(50)), "session_id": sid}),
            ),
            "feed" => ("feed.list", json!({})),
            "feed_prompt" => ("feed.prompt.get", json!({})),
            "goals" => ("goals.list", json!({})),
            "goal" => ("goals.get", json!({"id": id})),
            "ideas" => ("ideas.list", json!({})),
            "idea" => ("api.idea-cards.detail", json!({"ideaCardId": id})),
            "idea_exec" => ("api.idea-cards.execute", json!({"ideaCardId": id})),
            "tasks" => ("tasks.list", json!({})),
            "task_runs" => ("tasks.runs", json!({})),
            "task_run" => ("tasks.run", json!({"job_id": id})),
            "email" => ("email.threads.list", json!({})),
            "email_thread" => ("email.threads.get", json!({"thread_id": id})),
            "voices" => ("voice.catalog", json!({})),
            "voice" => ("voice.active_voice", json!({})),
            "peers" => ("peers.status", json!({})),
            "unread" => ("chat.unread_count", json!({})),
            "session_start" => ("session.start", json!({})),
            "session_rename" => (
                "session.rename",
                json!({"session_id": sid, "name": params.get("name").cloned().unwrap_or(Value::Null)}),
            ),
            "session_pin" => ("session.pin", json!({"session_id": sid})),
            "session_unpin" => ("session.unpin", json!({"session_id": sid})),
            "session_archive" => ("session.archive", json!({"session_id": sid})),
            "session_unarchive" => ("session.unarchive", json!({"session_id": sid})),
            "session_delete" => ("session.delete", json!({"session_id": sid})),
            _ => return None,
        };
        Some(route)
    }

    async fn native_or_delegate(&self, method: &str, params: &Value) -> Value {
        if let Some((route, body)) = Self::native_route(method, params) {
            match self.noise.raw(route, body).await {
                Ok(value) => return value,
                Err(native_error) => {
                    let delegated = self.delegate(method, params).await;
                    if delegated.get("error").is_none() {
                        return delegated;
                    }
                    return json!({"error": native_error});
                }
            }
        }
        self.delegate(method, params).await
    }

    /// Hidden local device methods the TUI calls beside the 53 palette
    /// methods (muse-tui protocol.ts): status/approvals/approve/mode/
    /// workspaces over the same 0600 config state the device CLI uses.
    fn handle_hidden(&mut self, method: &str, params: &Value) -> Option<Value> {
        let dir = config_dir();
        let result = match method {
            "device_status" => {
                let state = read_private_json(&dir.join("device.json"), 1_000_000);
                let enrolled = state.as_ref().is_some_and(|v| {
                    v.get("agent").is_some()
                        || v.get("registered")
                            .and_then(|r| r.as_bool())
                            .unwrap_or(false)
                });
                json!({"enrolled": enrolled, "online": false, "local_register": enrolled})
            }
            "device_approvals" => json!({"approvals": self.workflow.pending_approvals()}),
            "device_approve" => {
                let id = params
                    .get("approval_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let decision = params
                    .get("decision")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                match self.workflow.approve(id, decision) {
                    Ok(v) => v,
                    Err(e) => json!({"error": e.to_string()}),
                }
            }
            "device.mode" => {
                let path = dir.join("approval.json");
                if let Some(mode) = params.get("mode").and_then(|v| v.as_str()) {
                    if !["on-request", "trusted", "auto"].contains(&mode) {
                        return Some(json!({"error": "invalid approval mode"}));
                    }
                    if write_private_json(&path, &json!({"mode": mode})).is_err() {
                        return Some(json!({"error": "approval mode write failed"}));
                    }
                    json!({"mode": mode})
                } else {
                    let mode = read_private_json(&path, 100_000)
                        .and_then(|v| {
                            v.get("mode")
                                .and_then(|m| m.as_str())
                                .map(|m| m.to_string())
                        })
                        .filter(|m| ["on-request", "trusted", "auto"].contains(&m.as_str()))
                        .unwrap_or_else(|| "on-request".into());
                    json!({"mode": mode})
                }
            }
            "device.workspaces" | "device.workspaces.add" | "device.workspaces.remove" => {
                let path = dir.join("workspaces.json");
                let mut roots: Vec<String> = read_private_json(&path, 1_000_000)
                    .and_then(|v| {
                        v.get("workspaces")
                            .or_else(|| v.get("allowed_roots"))
                            .and_then(|r| r.as_array())
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(|i| i.as_str().map(|s| s.to_string()))
                                    .collect()
                            })
                    })
                    .unwrap_or_default();
                if method != "device.workspaces" {
                    let target = params.get("path").and_then(|v| v.as_str()).unwrap_or("");
                    if target.is_empty() || !std::path::Path::new(target).is_absolute() {
                        return Some(json!({"error": "workspace path must be absolute"}));
                    }
                    if method == "device.workspaces.add" {
                        if !std::path::Path::new(target).is_dir() {
                            return Some(json!({"error": "workspace path is not a directory"}));
                        }
                        if !roots.iter().any(|r| r == target) {
                            roots.push(target.to_string());
                        }
                    } else {
                        roots.retain(|r| r != target);
                    }
                    if write_private_json(&path, &json!({"workspaces": roots})).is_err() {
                        return Some(json!({"error": "workspaces write failed"}));
                    }
                }
                json!({"roots": roots})
            }
            _ => return None,
        };
        Some(result)
    }

    pub async fn handle(&mut self, method: &str, params: &Value) -> Value {
        if let Some(result) = self.handle_hidden(method, params) {
            return result;
        }
        if !METHODS.contains(&method) {
            return json!({"error": format!("unknown method: {method}")});
        }
        for required in required_params(method) {
            if params.get(required).is_none() {
                return json!({"error": format!("missing required param: {required}")});
            }
        }
        let s = |k: &str| {
            params
                .get(k)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        };
        match method {
            "ping" => json!({"ok": true}),
            "shutdown" => {
                self.should_shutdown = true;
                json!({"ok": true})
            }
            "status" => {
                let health: Vec<Value> = self
                    .router
                    .health_all()
                    .await
                    .into_iter()
                    .map(|(name, h)| {
                        json!({"engine": name, "status": h.status.as_str(), "detail": h.detail})
                    })
                    .collect();
                json!({"engines": health, "workflow": self.workflow.status()})
            }
            "send" | "new_chat" => {
                let mut req = ChatRequest::new(vec![json!({"role": "user", "content": s("text")})]);
                req.session_id = params
                    .get("session_id")
                    .and_then(|v| v.as_str())
                    .map(|v| v.to_string());
                let chunks: Vec<Value> = self
                    .router
                    .chat(req)
                    .filter_map(|r| async move { r.ok() })
                    .map(|c| json!({"kind": c.kind.as_str(), "text": c.text, "data": c.data}))
                    .collect()
                    .await;
                json!({"chunks": chunks})
            }
            "raw" => {
                let body = params.get("body").cloned().unwrap_or(json!({}));
                match self.noise.raw(&s("method"), body).await {
                    Ok(v) => v,
                    Err(e) => json!({"error": e}),
                }
            }
            "event_log" | "replay" => {
                let log = EventLog::default_log();
                let after = params
                    .get("after_seq")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(0);
                json!({"events": log.replay(params.get("session").and_then(|v| v.as_str()), after)})
            }
            "plan" => match self.workflow.plan(&s("prompt")).await {
                Ok(text) => json!({"plan": text}),
                Err(e) => json!({"error": e.to_string()}),
            },
            "grill" => match self.workflow.grill(&s("plan_text")).await {
                Ok(text) => json!({"grill": text}),
                Err(e) => json!({"error": e.to_string()}),
            },
            "request_approval" => {
                let fingerprint = params
                    .get("fingerprint")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                match self
                    .workflow
                    .request_approval(&s("action"), &s("detail"), &fingerprint)
                {
                    Ok(id) => json!({"approval_id": id}),
                    Err(e) => json!({"error": e.to_string()}),
                }
            }
            "approve" => match self.workflow.approve(&s("approval_id"), &s("decision")) {
                Ok(v) => v,
                Err(e) => json!({"error": e.to_string()}),
            },
            "background" => match self.workflow.background(&s("session"), &s("prompt")) {
                Ok(id) => json!({"agent_id": id}),
                Err(e) => json!({"error": e.to_string()}),
            },
            "cancel_agent" => {
                json!({"cancelled": self.workflow.cancel_agent(&s("agent_id")).await})
            }
            "remember" => match self.workflow.remember(&s("session"), &s("text")) {
                Ok(()) => json!({"ok": true}),
                Err(e) => json!({"error": e.to_string()}),
            },
            "recall" => json!({"memory": self.workflow.recall(&s("session"))}),
            "worktree" => match self.workflow.worktree(&s("name")) {
                Ok(path) => json!({"path": path.to_string_lossy()}),
                Err(e) => json!({"error": e.to_string()}),
            },
            // Bootstrap-local methods (Python BOOTSTRAP_LOCAL parity):
            // answered natively over the Noise gateway, never by spawning
            // an external muse-cli (absent from PATH on the operator PC,
            // which left the TUI on its Fatal screen despite a valid
            // cookie). Shapes match Controller.boot()/open_chat().
            "connect" => match self.noise.client().live_probe("sessions.list").await {
                Ok(_) => json!({
                    "vm_id": known_vm_id(None),
                    "chat": {"session_id": Value::Null, "title": "main chat"},
                    "identity": {"name": "noise"},
                }),
                Err(e) => json!({"error": e}),
            },
            "login" => {
                let health = self.noise.health().await;
                let ok = health.status.as_str() == "ok";
                json!({"ok": ok, "authenticated": ok})
            }
            "sessions" => match self.noise.sessions().await {
                Ok(rows) => {
                    let sessions: Vec<Value> = rows
                        .iter()
                        .map(|row| {
                            json!({
                                "session_id": row.get("session_id").or_else(|| row.get("id")).cloned().unwrap_or(Value::Null),
                                "title": row.get("title").or_else(|| row.get("name")).and_then(|v| v.as_str()).unwrap_or(""),
                                "is_thread": row.get("is_thread").and_then(|v| v.as_bool()).unwrap_or(false),
                                "pinned": row.get("pinned").and_then(|v| v.as_bool()).unwrap_or(false),
                                "archived": row.get("archived").and_then(|v| v.as_bool()).unwrap_or(false),
                                "updated_at_ms": row.get("updated_at_ms").cloned().unwrap_or(json!(0)),
                                "unread": row.get("unread").cloned().unwrap_or(json!(0)),
                            })
                        })
                        .collect();
                    json!({"sessions": sessions})
                }
                Err(_) => json!({"sessions": []}),
            },
            "open" | "history" => {
                let sid = params.get("session_id").cloned().unwrap_or(Value::Null);
                let title = params
                    .get("title")
                    .and_then(|v| v.as_str())
                    .filter(|t| !t.is_empty())
                    .unwrap_or("main chat")
                    .to_string();
                let mut body = json!({"limit": params.get("limit").cloned().unwrap_or(json!(50))});
                if !sid.is_null() {
                    body["session_id"] = sid.clone();
                }
                let messages: Vec<Value> = match self.noise.raw("chat.history", body).await {
                    Ok(result) => result
                        .get("chat_events")
                        .and_then(|v| v.as_array())
                        .map(|events| events.iter().filter_map(history_message).collect())
                        .unwrap_or_default(),
                    Err(_) => Vec::new(),
                };
                json!({
                    "chat": {"session_id": sid, "title": title},
                    "messages": messages,
                })
            }
            _ => self.native_or_delegate(method, params).await,
        }
    }

    /// One JSON-lines frame in, one frame out. Malformed input gets a fixed
    /// error frame; the loop never dies on bad input.
    pub async fn handle_line(&mut self, line: &str) -> String {
        let frame: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(_) => return json!({"id": null, "error": "invalid_json"}).to_string(),
        };
        let id = frame.get("id").cloned().unwrap_or(Value::Null);
        let method = frame.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = frame.get("params").cloned().unwrap_or(json!({}));
        let result = self.handle(method, &params).await;
        if let Some(error) = result.get("error") {
            json!({"id": id, "error": error}).to_string()
        } else {
            json!({"id": id, "result": result}).to_string()
        }
    }
}
