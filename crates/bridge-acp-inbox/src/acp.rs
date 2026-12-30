//! ACP (Agent Client Protocol) agent server: JSON-RPC 2.0, newline-delimited,
//! over stdio — the transport Zed and JetBrains IDEs speak to external agents.
//!
//! Implemented surface (protocolVersion 1):
//! `initialize`, `session/new`, `session/prompt`, `session/cancel`
//! (notification), `session/set_mode`; server->client `session/update`
//! notifications and `session/request_permission` requests.
//! `session/load` is honestly advertised as unsupported (`loadSession:
//! false`) rather than faked. Client-supplied `mcpServers` are accepted in
//! the handshake but never spawned — launching editor-supplied commands is
//! a host-bridge decision, not something to do silently here.
//!
//! The actual model/agent work is behind [`PromptHandler`]: the bridge
//! plugs its Muse backend there. [`EchoHandler`] exists only to smoke-test
//! editor wiring and says so in its reply. [`DelegatingHandler`] adds
//! `delegate <agent> <idempotency-key>: <payload>` prompts backed by the
//! async inbox.
//!
//! stdout carries protocol frames only; diagnostics belong on stderr.
//! Prompts/payloads are never written to the audit sink.

use crate::audit::{AuditEvent, AuditSink, NullAudit};
use crate::inbox::Inbox;
use crate::tools::{kind_str, ConfinedTools, PermissionGate, PermissionMode, ToolKind};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub const PROTOCOL_VERSION: u64 = 1;

pub struct PromptCtx<'a> {
    pub session_id: &'a str,
    pub tools: &'a mut ConfinedTools,
    gate: &'a mut dyn PermissionGate,
    emit: &'a mut dyn FnMut(Value),
    cancelled: Arc<AtomicBool>,
}

impl PromptCtx<'_> {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
    /// Stream an `agent_message_chunk` update to the editor.
    pub fn text_chunk(&mut self, text: &str) {
        (self.emit)(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text }
        }));
    }
    /// Announce a tool call (`pending` -> `in_progress`/`completed`/`failed`).
    pub fn tool_call(&mut self, id: &str, title: &str, kind: ToolKind, status: &str) {
        (self.emit)(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": id,
            "title": title,
            "kind": kind_str(kind),
            "status": status
        }));
    }
    pub fn gate(&mut self) -> &mut dyn PermissionGate {
        self.gate
    }
    /// Cwd-confined, permission-gated write (the common handler path).
    pub fn write_file(&mut self, rel: &str, content: &str) -> crate::tools::Result<()> {
        self.tools.write_file(rel, content, self.gate)
    }
    pub fn read_file(&mut self, rel: &str) -> crate::tools::Result<String> {
        self.tools.read_file(rel)
    }
    pub fn list_dir(&mut self, rel: &str) -> crate::tools::Result<Vec<String>> {
        self.tools.list_dir(rel)
    }
    pub fn check_execute(&mut self, title: &str) -> crate::tools::Result<()> {
        self.tools.check_execute(title, self.gate)
    }
}

pub trait PromptHandler: Send {
    /// Run one prompt turn. Return the final assistant text (streamed by
    /// the server as one chunk; use `ctx.text_chunk` for incremental
    /// output and return "" then). Check `ctx.is_cancelled()` in loops.
    fn prompt(&mut self, ctx: &mut PromptCtx, text: &str) -> Result<String, String>;
}

/// Smoke-test handler: proves editor wiring, is not a model.
pub struct EchoHandler;
impl PromptHandler for EchoHandler {
    fn prompt(&mut self, _ctx: &mut PromptCtx, text: &str) -> Result<String, String> {
        Ok(format!(
            "[muse-cli-bridge ACP echo — no model backend wired] {text}"
        ))
    }
}

/// Wraps a handler with inbox delegation:
/// `delegate <to-agent> <idempotency-key>: <payload>` enqueues instead of
/// prompting; `inbox stats` reports queue depth. Everything else delegates
/// to the inner handler.
pub struct DelegatingHandler {
    pub inner: Box<dyn PromptHandler>,
    pub inbox: Arc<Inbox>,
    pub self_agent: String,
}

impl PromptHandler for DelegatingHandler {
    fn prompt(&mut self, ctx: &mut PromptCtx, text: &str) -> Result<String, String> {
        let trimmed = text.trim();
        if let Some(rest) = trimmed.strip_prefix("delegate ") {
            let (head, payload) = rest
                .split_once(':')
                .ok_or("usage: delegate <to-agent> <idempotency-key>: <payload>")?;
            let mut parts = head.split_whitespace();
            let to = parts.next().ok_or("missing to-agent")?;
            let key = parts.next().ok_or("missing idempotency-key")?;
            let out = self
                .inbox
                .enqueue(key, &self.self_agent, to, payload.trim())
                .map_err(|e| e.to_string())?;
            return Ok(format!(
                "delegated to {to}: {} (deduplicated: {}, status: {:?})",
                out.message_id, out.deduplicated, out.status
            ));
        }
        if trimmed == "inbox stats" {
            let s = self.inbox.stats();
            return Ok(format!(
                "inbox: pending={} claimed={} done={} dead={}",
                s.pending, s.claimed, s.done, s.dead
            ));
        }
        self.inner.prompt(ctx, text)
    }
}

struct Session {
    tools: ConfinedTools,
    cancelled: Arc<AtomicBool>,
    turns: u64,
}

pub struct AcpServer<R: Read, W: Write> {
    reader: BufReader<R>,
    pending: VecDeque<String>,
    // Shared with the permission gate + update emitter during a prompt
    // turn (single-threaded server, hence Rc<RefCell<_>>).
    writer: Rc<RefCell<W>>,
    sessions: HashMap<String, Session>,
    handler: Option<Box<dyn PromptHandler>>,
    audit: Arc<dyn AuditSink>,
    default_mode: PermissionMode,
    next_server_id: u64,
    next_session: u64,
    initialized: bool,
}

struct StdioGate<'a, R: Read, W: Write> {
    reader: &'a mut BufReader<R>,
    pending: &'a mut VecDeque<String>,
    writer: Rc<RefCell<W>>,
    next_server_id: &'a mut u64,
    session_id: String,
    cancelled: Arc<AtomicBool>,
}

impl<R: Read, W: Write> PermissionGate for StdioGate<'_, R, W> {
    fn ask(&mut self, kind: ToolKind, title: &str) -> bool {
        *self.next_server_id += 1;
        let id = format!("perm-{}", self.next_server_id);
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "session/request_permission",
            "params": {
                "sessionId": self.session_id,
                "toolCall": {
                    "toolCallId": id,
                    "title": title,
                    "kind": kind_str(kind),
                    "status": "pending"
                },
                "options": [
                    { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "reject_once", "name": "Reject", "kind": "reject_once" }
                ]
            }
        });
        if writeln!(self.writer.borrow_mut(), "{req}").is_err()
            || self.writer.borrow_mut().flush().is_err()
        {
            return false;
        }
        // Read until the matching response; stash anything else for the
        // main loop. A cancel for this session rejects immediately.
        loop {
            let mut line = String::new();
            match self.reader.read_line(&mut line) {
                Ok(0) | Err(_) => return false,
                Ok(_) => {}
            }
            let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
                continue;
            };
            if v.get("id").and_then(Value::as_str) == Some(id.as_str()) {
                let outcome = &v["result"]["outcome"];
                return outcome["outcome"].as_str() == Some("selected")
                    && outcome["optionId"]
                        .as_str()
                        .map(|o| o.starts_with("allow"))
                        .unwrap_or(false);
            }
            if v["method"].as_str() == Some("session/cancel")
                && v["params"]["sessionId"].as_str() == Some(self.session_id.as_str())
            {
                self.cancelled.store(true, Ordering::SeqCst);
                return false;
            }
            self.pending.push_back(line);
        }
    }
}

impl<R: Read, W: Write> AcpServer<R, W> {
    pub fn new(reader: R, writer: W, handler: Box<dyn PromptHandler>) -> Self {
        Self {
            reader: BufReader::new(reader),
            pending: VecDeque::new(),
            writer: Rc::new(RefCell::new(writer)),
            sessions: HashMap::new(),
            handler: Some(handler),
            audit: Arc::new(NullAudit),
            default_mode: PermissionMode::Ask,
            next_server_id: 0,
            next_session: 0,
            initialized: false,
        }
    }

    pub fn with_audit(mut self, audit: Arc<dyn AuditSink>) -> Self {
        self.audit = audit;
        self
    }

    pub fn with_default_mode(mut self, mode: PermissionMode) -> Self {
        self.default_mode = mode;
        self
    }

    fn send(&mut self, v: &Value) {
        let _ = writeln!(self.writer.borrow_mut(), "{v}");
        let _ = self.writer.borrow_mut().flush();
    }

    fn reply(&mut self, id: &Value, result: Value) {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn reply_err(&mut self, id: &Value, code: i64, message: &str) {
        self.send(&json!({
            "jsonrpc": "2.0", "id": id,
            "error": { "code": code, "message": message }
        }));
    }

    fn update(&mut self, session_id: &str, update: Value) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": session_id, "update": update }
        }));
    }

    /// Serve until EOF on the reader.
    pub fn run(&mut self) {
        loop {
            let line = match self.pending.pop_front() {
                Some(l) => l,
                None => {
                    let mut l = String::new();
                    match self.reader.read_line(&mut l) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => l,
                    }
                }
            };
            if line.trim().is_empty() {
                continue;
            }
            self.handle_line(&line);
        }
    }

    fn handle_line(&mut self, line: &str) {
        let v: Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(_) => {
                self.reply_err(&Value::Null, -32700, "parse error");
                return;
            }
        };
        let method = v["method"].as_str().unwrap_or("").to_string();
        let id = v.get("id").cloned();
        let params = v.get("params").cloned().unwrap_or_else(|| json!({}));
        match (method.as_str(), &id) {
            ("initialize", Some(id)) => self.on_initialize(id, &params),
            ("session/new", Some(id)) => self.on_session_new(id, &params),
            ("session/prompt", Some(id)) => self.on_prompt(id, &params),
            ("session/set_mode", Some(id)) => self.on_set_mode(id, &params),
            ("session/cancel", maybe_id) => {
                self.on_cancel(&params);
                if let Some(id) = maybe_id {
                    self.reply(id, json!({}));
                }
            }
            ("session/load", Some(id)) => self.reply_err(
                id,
                -32601,
                "session/load not supported (loadSession: false)",
            ),
            ("authenticate", Some(id)) => self.reply_err(id, -32601, "no auth methods advertised"),
            (_, Some(id)) => self.reply_err(id, -32601, &format!("method not found: {method}")),
            (_, None) => {} // unknown notification: ignore per JSON-RPC
        }
    }

    fn on_initialize(&mut self, id: &Value, params: &Value) {
        let client_version = params["protocolVersion"]
            .as_u64()
            .unwrap_or(PROTOCOL_VERSION);
        self.initialized = true;
        self.audit.record(AuditEvent::new(
            "acp.initialize",
            "-",
            format!("client protocolVersion={client_version}"),
        ));
        self.reply(
            id,
            json!({
                "protocolVersion": client_version.min(PROTOCOL_VERSION),
                "agentCapabilities": {
                    "loadSession": false,
                    "promptCapabilities": {
                        "image": false,
                        "audio": false,
                        "embeddedContext": true
                    },
                    "mcpCapabilities": { "http": false, "sse": false }
                },
                "authMethods": [],
                "agentInfo": {
                    "name": "muse-cli-bridge",
                    "title": "Muse CLI Bridge",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }),
        );
    }

    fn on_session_new(&mut self, id: &Value, params: &Value) {
        if !self.initialized {
            self.reply_err(id, -32600, "initialize must be called first");
            return;
        }
        let Some(cwd) = params["cwd"].as_str() else {
            self.reply_err(id, -32602, "session/new requires absolute cwd");
            return;
        };
        if !Path::new(cwd).is_absolute() {
            self.reply_err(id, -32602, "cwd must be absolute");
            return;
        }
        // mcpServers: accepted, never spawned (see module docs).
        let tools = match ConfinedTools::new(Path::new(cwd), self.default_mode) {
            Ok(t) => t,
            Err(e) => {
                self.reply_err(id, -32602, &e.to_string());
                return;
            }
        };
        self.next_session += 1;
        let session_id = format!("sess-{}-{}", std::process::id(), self.next_session);
        self.sessions.insert(
            session_id.clone(),
            Session {
                tools,
                cancelled: Arc::new(AtomicBool::new(false)),
                turns: 0,
            },
        );
        self.audit.record(AuditEvent::new(
            "acp.session_new",
            session_id.clone(),
            format!("mode={}", self.default_mode.as_str()),
        ));
        self.reply(
            id,
            json!({
                "sessionId": session_id,
                "modes": {
                    "currentModeId": self.default_mode.as_str(),
                    "availableModes": [
                        { "id": "read-only", "name": "Read only",
                          "description": "Reads allowed; writes/exec denied" },
                        { "id": "ask", "name": "Ask",
                          "description": "Writes/exec ask via session/request_permission" },
                        { "id": "auto", "name": "Auto",
                          "description": "Allowed inside session cwd without asking" }
                    ]
                }
            }),
        );
    }

    fn on_set_mode(&mut self, id: &Value, params: &Value) {
        let (Some(sid), Some(mode_id)) = (params["sessionId"].as_str(), params["modeId"].as_str())
        else {
            self.reply_err(id, -32602, "session/set_mode requires sessionId and modeId");
            return;
        };
        let Some(mode) = PermissionMode::parse(mode_id) else {
            self.reply_err(id, -32602, &format!("unknown mode: {mode_id}"));
            return;
        };
        match self.sessions.get_mut(sid) {
            Some(s) => {
                s.tools.mode = mode;
                self.audit
                    .record(AuditEvent::new("acp.set_mode", sid, mode.as_str()));
                self.reply(id, json!({}));
            }
            None => self.reply_err(id, -32602, "unknown sessionId"),
        }
    }

    fn on_cancel(&mut self, params: &Value) {
        if let Some(sid) = params["sessionId"].as_str() {
            if let Some(s) = self.sessions.get(sid) {
                s.cancelled.store(true, Ordering::SeqCst);
                self.audit.record(AuditEvent::new("acp.cancel", sid, ""));
            }
        }
    }

    fn on_prompt(&mut self, id: &Value, params: &Value) {
        let Some(sid) = params["sessionId"].as_str().map(str::to_string) else {
            self.reply_err(id, -32602, "session/prompt requires sessionId");
            return;
        };
        // Flatten ACP content blocks to text.
        let mut text = String::new();
        if let Some(blocks) = params["prompt"].as_array() {
            for b in blocks {
                match b["type"].as_str() {
                    Some("text") => {
                        if let Some(t) = b["text"].as_str() {
                            text.push_str(t);
                            text.push('\n');
                        }
                    }
                    Some("resource") => {
                        if let Some(t) = b["resource"]["text"].as_str() {
                            text.push_str(t);
                            text.push('\n');
                        }
                    }
                    Some("resource_link") => {
                        if let Some(uri) = b["uri"].as_str() {
                            text.push_str(&format!("[resource: {uri}]\n"));
                        }
                    }
                    _ => {} // image/audio/etc: not advertised, ignored
                }
            }
        }
        let text = text.trim_end().to_string();

        // Take session + handler out to satisfy the borrow checker while
        // the gate/emit closures borrow the transport.
        let Some(mut session) = self.sessions.remove(&sid) else {
            self.reply_err(id, -32602, "unknown sessionId");
            return;
        };
        if session.cancelled.swap(false, Ordering::SeqCst) {
            self.sessions.insert(sid.clone(), session);
            self.reply(id, json!({ "stopReason": "cancelled" }));
            return;
        }
        session.turns += 1;
        let turn = session.turns;
        let cancelled = session.cancelled.clone();
        let mut handler = self.handler.take().expect("handler present");
        let result = {
            let mut gate = StdioGate {
                reader: &mut self.reader,
                pending: &mut self.pending,
                writer: self.writer.clone(),
                next_server_id: &mut self.next_server_id,
                session_id: sid.clone(),
                cancelled: cancelled.clone(),
            };
            let writer = self.writer.clone();
            let sid_for_emit = sid.clone();
            let mut emit = |update: Value| {
                let frame = json!({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": { "sessionId": sid_for_emit, "update": update }
                });
                let _ = writeln!(writer.borrow_mut(), "{frame}");
                let _ = writer.borrow_mut().flush();
            };
            let mut ctx = PromptCtx {
                session_id: &sid,
                tools: &mut session.tools,
                gate: &mut gate,
                emit: &mut emit,
                cancelled: cancelled.clone(),
            };
            handler.prompt(&mut ctx, &text)
        };
        self.handler = Some(handler);
        let was_cancelled = cancelled.swap(false, Ordering::SeqCst);
        self.sessions.insert(sid.clone(), session);
        self.audit.record(AuditEvent::new(
            "acp.prompt",
            sid.clone(),
            format!(
                "turn={turn} cancelled={was_cancelled} ok={}",
                result.is_ok()
            ),
        ));
        match result {
            Ok(final_text) => {
                if !final_text.is_empty() {
                    self.update(
                        &sid,
                        json!({
                            "sessionUpdate": "agent_message_chunk",
                            "content": { "type": "text", "text": final_text }
                        }),
                    );
                }
                self.reply(
                    id,
                    json!({
                        "stopReason": if was_cancelled { "cancelled" } else { "end_turn" }
                    }),
                );
            }
            Err(e) => self.reply_err(id, -32603, &e),
        }
    }
}
