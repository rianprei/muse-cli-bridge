//! Controller: bridge events -> store, and every user action -> bridge
//! call (`muse-tui/src/controller.ts`). Cloneable; all methods take
//! `&self` so background polls and the key handler can run concurrently.

use crate::clipboard::{copy_text, CopyResult};
use crate::format::*;
use crate::labels::{web, INVALID_WORKSPACE_PATH, WORKSPACE_ROOT_FORBIDDEN};
use crate::methods::{approval_detail, is_mutating_method, INVALID_JSON_PARAMS};
use crate::protocol::*;
use crate::store::*;
use crate::transport::BridgeClient;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const HISTORY_LIMIT: u64 = 60;
const COPY_OK: &str = "Copied to clipboard";
const COPY_FILE_OK: &str = "Copied to clipboard.txt in ~/.config/muse-cli";
const COPY_FAIL: &str = "Couldn't copy. Nothing was saved.";
const COPY_EMPTY: &str = "Nothing to copy yet.";
const REPLY_POLL_FAILED: &str =
    "The reply reached the server but couldn't be shown here. Reopen this chat to see it.";

pub type CopyFn = Arc<dyn Fn(&str) -> CopyResult + Send + Sync>;

#[derive(Default)]
struct Inner {
    toast_id: u64,
    pending_counter: u64,
    surfaced_approvals: HashMap<String, i64>,
    last_device_approval: Option<String>,
    chat_generation: u64,
    mode_known: bool,
    archived: Option<(String, i64)>,
    decided_approvals: HashSet<String>,
}

#[derive(Clone)]
pub struct Controller {
    pub bridge: BridgeClient,
    pub store: Store,
    copy: CopyFn,
    inner: Arc<Mutex<Inner>>,
}

impl Controller {
    pub fn new(bridge: BridgeClient, store: Store) -> Self {
        Controller::with_copy(bridge, store, Arc::new(copy_text))
    }

    pub fn with_copy(bridge: BridgeClient, store: Store, copy: CopyFn) -> Self {
        Controller {
            bridge,
            store,
            copy,
            inner: Arc::new(Mutex::new(Inner::default())),
        }
    }

    pub fn state(&self) -> State {
        self.store.snapshot()
    }

    pub fn toast(&self, text: impl Into<String>, level: ToastLevel) {
        let id = {
            let mut inner = self.inner.lock().unwrap();
            inner.toast_id += 1;
            inner.toast_id
        };
        let toast = Toast {
            id,
            text: text.into(),
            level,
            at_ms: now_ms(),
        };
        self.store.update(|s| {
            s.toasts.push(toast);
            if s.toasts.len() > 4 {
                s.toasts.drain(..s.toasts.len() - 4);
            }
        });
    }

    /// Drop expired toasts (3.5s, errors 6s). Called from the run loop.
    pub fn expire_toasts(&self) {
        let now = now_ms();
        self.store.update(|s| {
            s.toasts.retain(|t| {
                let ttl = if t.level == ToastLevel::Error {
                    6000
                } else {
                    3500
                };
                now - t.at_ms < ttl
            });
        });
    }

    pub fn set_overlay(&self, overlay: Option<Overlay>) {
        self.store.update(|s| s.overlay = overlay);
    }

    pub fn on_quit(&self) {
        self.store.update(|s| s.should_quit = true);
    }

    fn is_active(&self, session_id: Option<&str>) -> bool {
        self.store.get().chat.session_id.as_deref() == session_id
    }

    // ------------------------------------------------------------------
    // Bridge events
    // ------------------------------------------------------------------

    /// Apply one unsolicited bridge event. Some events schedule follow-up
    /// reads (reconnect refresh); those run on spawned tasks when a tokio
    /// runtime is present.
    pub fn handle_event(&self, event: &str, data: &Value) {
        match event {
            "ready" => {
                let version = data
                    .get("version")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let demo = data.get("demo").and_then(|v| v.as_bool()).unwrap_or(false);
                self.store.update(|s| {
                    s.version = version;
                    s.demo = demo;
                });
            }
            "connection" => self.on_connection(data),
            "message" => {
                if self.is_active(data.get("session_id").and_then(|v| v.as_str())) {
                    if let Some(m) = parse_message(data.get("message")) {
                        self.receive(m, None);
                    }
                }
            }
            "draft" => {
                if self.is_active(data.get("session_id").and_then(|v| v.as_str())) {
                    if let Some(m) = parse_message(data.get("message")) {
                        self.store.update(|s| {
                            s.draft = Some(m);
                            s.thinking_since_ms = None;
                            s.awaiting = true;
                            s.follow_bottom = true;
                        });
                    }
                }
            }
            "thinking" => {
                if self.is_active(data.get("session_id").and_then(|v| v.as_str())) {
                    let since = data
                        .get("since_ms")
                        .and_then(|v| v.as_i64())
                        .unwrap_or_else(now_ms);
                    self.store.update(|s| {
                        s.thinking_since_ms = Some(if since == 0 { now_ms() } else { since });
                        s.awaiting = true;
                    });
                }
            }
            "activity" => self.on_activity(data),
            "trace" => self.on_trace(data),
            "idle" => {
                if self.is_active(data.get("session_id").and_then(|v| v.as_str())) {
                    let replied = data
                        .get("replied")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    let had_draft = self.store.get().draft.is_some();
                    self.store.update(|s| {
                        s.awaiting = false;
                        s.thinking_since_ms = None;
                        s.draft = None;
                    });
                    if !replied && !had_draft {
                        self.toast(
                            "No reply yet. Your Muse may answer later; it will show up here.",
                            ToastLevel::Info,
                        );
                    }
                }
            }
            "unread" => {
                if let Some(n) = count_unread(data) {
                    let changed = self.store.get().unread != n;
                    self.store.update(|s| s.unread = n);
                    if changed && self.store.get().phase == BootPhase::Ready {
                        self.spawn_refresh_sessions();
                    }
                }
            }
            "device.approval" => self.on_device_approval(data),
            "device.status" => {
                let online = data.get("online").and_then(|v| v.as_bool());
                let enrolled = data.get("enrolled").and_then(|v| v.as_bool());
                let mode = data.get("mode");
                self.store.update(|s| {
                    if online.is_some() {
                        s.device_online = online;
                    }
                    if let Some(e) = enrolled {
                        s.device_enrolled = e;
                    }
                    if mode.is_some() {
                        s.approval_mode = ApprovalMode::parse(mode);
                    }
                });
            }
            "device.linked" => {
                let online = data
                    .get("online")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                self.store.update(|s| s.device_online = Some(online));
            }
            "device.unpaired" => {
                self.store.update(|s| {
                    s.device_online = Some(false);
                    s.device_enrolled = false;
                });
            }
            "device.error" => {
                // Fixed daemon failure code only; never exception text.
                let code = data
                    .get("code")
                    .and_then(|v| v.as_str())
                    .unwrap_or("unknown");
                self.toast(
                    format!("Device link error: {}", safe_detail(code, 60)),
                    ToastLevel::Error,
                );
            }
            "log" => {
                let text = data.get("text").and_then(|v| v.as_str()).unwrap_or("");
                if !text.is_empty() {
                    let level = if data.get("level").and_then(|v| v.as_str()) == Some("error") {
                        ToastLevel::Error
                    } else {
                        ToastLevel::Info
                    };
                    self.toast(safe_detail(text, 300), level);
                }
            }
            "exit" => {
                self.store.update(|s| {
                    s.phase = BootPhase::Fatal;
                    s.phase_detail =
                        "The muse-cli bridge stopped. See ~/.config/muse-cli/tui.log.".to_string();
                });
            }
            _ => {}
        }
    }

    fn on_connection(&self, data: &Value) {
        let state = ConnectionState::parse(
            data.get("state")
                .and_then(|v| v.as_str())
                .unwrap_or("connecting"),
        );
        let detail = data
            .get("detail")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let was = self.store.get().connection;
        self.store.update(|s| {
            s.connection = state;
            s.connection_detail = detail;
        });
        if state == ConnectionState::AuthNeeded && was != ConnectionState::AuthNeeded {
            self.ask_login();
            return;
        }
        if self.store.get().phase != BootPhase::Ready {
            return;
        }
        if state == ConnectionState::Offline && was != ConnectionState::Offline {
            self.toast("Lost the connection. Reconnecting…", ToastLevel::Error);
        }
        if state == ConnectionState::Online && was == ConnectionState::Offline {
            self.toast("Back online", ToastLevel::Success);
            self.spawn_refresh_sessions();
            let ctl = self.clone();
            spawn(async move {
                ctl.load_approval_mode().await;
                ctl.refresh_device_approvals().await;
            });
        }
    }

    fn on_activity(&self, data: &Value) {
        if !self.is_active(data.get("session_id").and_then(|v| v.as_str())) {
            return;
        }
        let Some(a) = data.get("activity") else {
            return;
        };
        let kind = str_field(a, "type", 40);
        let title = str_field(a, "title", 300);
        let at_ms = a
            .get("at_ms")
            .and_then(|v| {
                v.as_i64()
                    .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
            })
            .unwrap_or_else(now_ms);
        let item = ActivityItem {
            key: format!("{kind}|{title}|{at_ms}"),
            kind,
            title,
            status_title: str_field(a, "status_title", 200),
            status: str_field(a, "status", 40),
            at_ms,
        };
        self.store.update(|s| {
            if !s.activities.iter().any(|x| x.key == item.key) {
                s.activities.push(item);
                if s.activities.len() > 20 {
                    s.activities.drain(..s.activities.len() - 20);
                }
            }
        });
    }

    fn on_trace(&self, data: &Value) {
        let source = if data.get("source").and_then(|v| v.as_str()) == Some("device") {
            "device"
        } else {
            "gateway"
        };
        let Some(row) = data.get("row").and_then(|v| v.as_object()) else {
            return;
        };
        let event = ["event", "type", "event_name"]
            .iter()
            .find_map(|k| row.get(*k).and_then(|v| v.as_str()))
            .unwrap_or("event")
            .chars()
            .take(60)
            .collect::<String>();
        let detail = row
            .iter()
            .filter(|(k, _)| {
                !["event", "type", "event_name", "seq", "ts_ms", "at"].contains(&k.as_str())
            })
            .take(5)
            .map(|(k, v)| {
                let value = match v {
                    Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                format!("{k}={}", safe_detail(&value, 80))
            })
            .collect::<Vec<_>>()
            .join(" · ");
        let at_ms = now_ms();
        let row = TraceRow {
            key: format!("{source}-{event}-{at_ms}"),
            source: source.to_string(),
            event,
            detail: detail.chars().take(300).collect(),
            at_ms,
        };
        self.store.update(|s| {
            s.trace_rows.push(row);
            if s.trace_rows.len() > 300 {
                s.trace_rows.drain(..s.trace_rows.len() - 300);
            }
        });
    }

    fn on_device_approval(&self, data: &Value) {
        if self.store.get().approval_mode == ApprovalMode::Auto {
            self.toast(web::AUTO_MODE_APPROVAL, ToastLevel::Info);
            return;
        }
        let id = data
            .get("approval_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string());
        self.inner.lock().unwrap().last_device_approval = id;
        self.surface_device_approval(data, true);
        let ctl = self.clone();
        spawn(async move {
            ctl.refresh_device_approvals().await;
        });
    }

    /// Tell the user about a pending device request once per 30s; the
    /// first surface opens the Aprovações panel, reminders never force it.
    fn surface_device_approval(&self, row: &Value, reopen: bool) {
        let Some(id) = row
            .get("approval_id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
        else {
            return;
        };
        let now = now_ms();
        let first = {
            let mut inner = self.inner.lock().unwrap();
            match inner.surfaced_approvals.get(id) {
                Some(last) if now - last < 30_000 => return,
                Some(_) => {
                    inner.surfaced_approvals.insert(id.to_string(), now);
                    false
                }
                None => {
                    inner.surfaced_approvals.insert(id.to_string(), now);
                    true
                }
            }
        };
        let detail = safe_detail(
            row.get("detail").and_then(|v| v.as_str()).unwrap_or(""),
            140,
        );
        if detail.is_empty() {
            self.toast(web::APPROVAL_NEEDED_FALLBACK, ToastLevel::Info);
        } else {
            self.toast(
                format!("{}: {detail}", web::APPROVAL_NEEDED),
                ToastLevel::Info,
            );
        }
        if reopen && first {
            self.store.update(|s| {
                s.right_panel_open = true;
                s.right_panel_section = PanelSection::Aprovacoes;
            });
        }
    }

    /// Drain queued bridge events into the store (tests / sync callers).
    pub fn poll_bridge_events(&self) {
        for (event, data) in self.bridge.poll_events() {
            self.handle_event(&event, &data);
        }
    }

    fn receive(&self, m: Message, retire_key: Option<&str>) {
        self.store.update(|s| {
            if m.role == Role::User {
                let got = m.text.trim();
                if let Some(i) = s.pending.iter().position(|p| {
                    let sent = p.text.trim();
                    got == sent
                        || (got.starts_with(sent)
                            && got[sent.len()..].starts_with(|c: char| c.is_whitespace()))
                }) {
                    s.pending.remove(i);
                }
            }
            let reply_landed = m.role == Role::Assistant && !m.push && !m.widget;
            if reply_landed {
                s.pending.clear();
            } else if let Some(key) = retire_key {
                s.pending.retain(|p| p.key != key);
            }
            if s.draft
                .as_ref()
                .is_some_and(|d| d.seq == m.seq || d.id == m.id || reply_landed)
            {
                s.draft = None;
            }
            s.messages = merge_messages(&s.messages, std::slice::from_ref(&m));
            if reply_landed {
                s.thinking_since_ms = None;
                s.awaiting = false;
            }
            s.follow_bottom = true;
        });
    }

    // ------------------------------------------------------------------
    // Clipboard
    // ------------------------------------------------------------------

    fn copy_and_report(&self, text: &str) -> CopyResult {
        let res = (self.copy)(text);
        self.store.update(|s| {
            s.last_copied = Some((text.to_string(), res.via.clone(), now_ms()));
        });
        if !res.ok {
            self.toast(COPY_FAIL, ToastLevel::Error);
        } else if res.via == "file" {
            self.toast(COPY_FILE_OK, ToastLevel::Success);
        } else {
            self.toast(COPY_OK, ToastLevel::Success);
        }
        res
    }

    pub fn copy_message(&self, m: &Message) -> Option<CopyResult> {
        if m.text.trim().is_empty() {
            return None;
        }
        Some(self.copy_and_report(&m.text))
    }

    pub fn copy_last_reply(&self) -> Option<CopyResult> {
        let text = self
            .store
            .get()
            .messages
            .iter()
            .rev()
            .find(|m| m.role == Role::Assistant && !m.widget && !m.text.trim().is_empty())
            .map(|m| m.text.clone());
        match text {
            Some(text) => Some(self.copy_and_report(&text)),
            None => {
                self.toast(COPY_EMPTY, ToastLevel::Info);
                None
            }
        }
    }

    pub fn copy_transcript(&self) -> Option<CopyResult> {
        let text = transcript_markdown(&self.store.get().messages);
        if text.is_empty() {
            self.toast(COPY_EMPTY, ToastLevel::Info);
            return None;
        }
        Some(self.copy_and_report(&text))
    }

    // ------------------------------------------------------------------
    // Boot / login / sessions
    // ------------------------------------------------------------------

    pub async fn boot(&self) {
        self.store.update(|s| {
            s.phase = BootPhase::Connecting;
            s.phase_detail = "Signing in to muse.ai".to_string();
        });
        match self
            .bridge
            .call_timeout("connect", json!({}), Duration::from_millis(90_000))
            .await
        {
            Ok(res) => {
                let chat: Chat =
                    serde_json::from_value(res.get("chat").cloned().unwrap_or_else(|| json!({})))
                        .unwrap_or_default();
                self.store.update(|s| {
                    s.vm_id = res
                        .get("vm_id")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    s.identity = res.get("identity").cloned().unwrap_or(Value::Null);
                    s.phase_detail = "Opening your chat".to_string();
                });
                if let Err(e) = self.open_chat(chat, true).await {
                    self.boot_failed(&e);
                    return;
                }
                self.store.update(|s| {
                    s.phase = BootPhase::Ready;
                    if s.connection == ConnectionState::Connecting {
                        s.connection = ConnectionState::Online;
                    }
                });
                self.spawn_refresh_sessions();
                let ctl = self.clone();
                spawn(async move {
                    ctl.load_approval_mode().await;
                    ctl.refresh_device_approvals().await;
                    ctl.refresh_device_status().await;
                    ctl.load_workspaces().await;
                });
            }
            Err(e) => self.boot_failed(&e),
        }
    }

    fn boot_failed(&self, e: &BridgeError) {
        if e.kind == "auth" {
            self.store.update(|s| {
                s.phase = BootPhase::Auth;
                s.phase_detail = e.message.clone();
            });
        } else {
            self.store.update(|s| {
                s.phase = BootPhase::Fatal;
                s.phase_detail = e.message.clone();
            });
        }
    }

    pub async fn login(&self) {
        if self.store.get().login_busy {
            return;
        }
        self.store.update(|s| {
            s.login_busy = true;
            s.phase_detail = "Reading your muse.ai login from the browser…".to_string();
        });
        match self
            .bridge
            .call_timeout("login", json!({}), Duration::from_millis(180_000))
            .await
        {
            Ok(res) if res.get("ok").and_then(|v| v.as_bool()) == Some(true) => {
                self.toast("Signed in", ToastLevel::Success);
                self.store.update(|s| {
                    s.login_busy = false;
                    s.overlay = None;
                });
                if self.store.get().phase != BootPhase::Ready {
                    self.boot().await;
                }
            }
            Ok(res) => {
                let log = res.get("log").and_then(|v| v.as_str()).unwrap_or("");
                let first: Vec<&str> = log
                    .lines()
                    .filter(|l| !l.trim().is_empty())
                    .take(3)
                    .collect();
                self.store.update(|s| {
                    s.login_busy = false;
                    s.phase_detail = if first.is_empty() {
                        "Could not read a muse.ai login.".to_string()
                    } else {
                        safe_detail(&first.join(" "), 300)
                    };
                });
                self.toast(
                    "Sign-in failed. Log in at muse.ai in your browser, then try again.",
                    ToastLevel::Error,
                );
            }
            Err(e) => {
                self.store.update(|s| {
                    s.login_busy = false;
                    s.phase_detail = e.message.clone();
                });
            }
        }
    }

    pub fn ask_login(&self) {
        self.set_overlay(Some(Overlay::Confirm {
            title: "Your muse.ai login expired".to_string(),
            body: "Read a fresh login from your browser now? Log in at muse.ai first if you signed out there.".to_string(),
            confirm: "Sign in".to_string(),
            danger: false,
            action: ConfirmAction::Login,
        }));
    }

    pub fn open_sign_in(&self) {
        let detail = self.store.get().phase_detail.clone();
        self.set_overlay(Some(Overlay::SignIn { detail }));
    }

    fn spawn_refresh_sessions(&self) {
        let ctl = self.clone();
        spawn(async move { ctl.refresh_sessions().await });
    }

    pub async fn refresh_sessions(&self) {
        self.store.update(|s| {
            if s.sessions.data.is_none() {
                s.sessions.status = LoadStatus::Loading;
            }
        });
        match self
            .bridge
            .call("sessions", json!({"archived": false}))
            .await
        {
            Ok(res) => {
                let sessions: Vec<Session> = serde_json::from_value(
                    res.get("sessions").cloned().unwrap_or_else(|| json!([])),
                )
                .unwrap_or_default();
                self.store.update(|s| {
                    let idx = sessions
                        .iter()
                        .position(|x| x.session_id == s.chat.session_id)
                        .unwrap_or(0);
                    if s.focus != Focus::Sidebar {
                        s.sidebar_index = idx;
                    } else {
                        s.sidebar_index = s.sidebar_index.min(sessions.len().saturating_sub(1));
                    }
                    s.sessions = Loadable::ready(sessions, now_ms());
                });
            }
            Err(e) => {
                self.store.update(|s| {
                    s.sessions.status = LoadStatus::Error;
                    s.sessions.error = Some(e.message.clone());
                });
            }
        }
    }

    pub async fn open_chat(&self, chat: Chat, quiet: bool) -> Result<(), BridgeError> {
        let chat = if chat.session_id.is_none() {
            Chat::main()
        } else {
            chat
        };
        let same = {
            let s = self.store.get();
            s.chat.session_id == chat.session_id && !s.messages.is_empty()
        };
        self.inner.lock().unwrap().chat_generation += 1;
        self.store.update(|s| {
            s.chat = chat.clone();
            s.history_loading = !same;
            if !same {
                s.messages.clear();
            }
            s.draft = None;
            s.thinking_since_ms = None;
            s.awaiting = false;
            s.pending.clear();
            s.files = Loadable::default();
            s.view = View::Chat;
            s.focus = Focus::Composer;
            s.follow_bottom = true;
        });
        let params = json!({
            "session_id": chat.session_id,
            "title": chat.title,
            "limit": HISTORY_LIMIT,
        });
        match self.bridge.call("open", params).await {
            Ok(res) => {
                let opened: Chat =
                    serde_json::from_value(res.get("chat").cloned().unwrap_or_else(|| json!({})))
                        .unwrap_or_else(|_| chat.clone());
                if self.store.get().chat.session_id != opened.session_id {
                    return Ok(()); // a newer switch won
                }
                let messages = parse_messages(res.get("messages"));
                self.store.update(|s| {
                    s.messages = merge_messages(&s.messages, &messages);
                    s.chat = opened.clone();
                    s.history_loading = false;
                    if let Some(sessions) = &mut s.sessions.data {
                        if let Some(row) = sessions
                            .iter_mut()
                            .find(|x| x.session_id == opened.session_id)
                        {
                            row.unread = 0;
                        }
                        if let Some(idx) = sessions
                            .iter()
                            .position(|x| x.session_id == opened.session_id)
                        {
                            s.sidebar_index = idx;
                        }
                    }
                });
                Ok(())
            }
            Err(e) => {
                self.store.update(|s| s.history_loading = false);
                if e.kind == "not_found" && chat.session_id.is_some() {
                    self.toast(
                        format!("\"{}\" was deleted. Back to your main chat.", chat.title),
                        ToastLevel::Error,
                    );
                    let _ = Box::pin(self.open_chat(Chat::main(), false)).await;
                    self.spawn_refresh_sessions();
                    return Ok(());
                }
                if quiet {
                    Err(e)
                } else {
                    self.toast(e.message.clone(), ToastLevel::Error);
                    Ok(())
                }
            }
        }
    }

    pub async fn load_older(&self) {
        let first_seq = {
            let s = self.store.get();
            if s.history_loading {
                return;
            }
            s.messages.first().map(|m| m.seq)
        };
        let Some(first_seq) = first_seq else { return };
        self.store.update(|s| s.history_loading = true);
        let params = json!({"limit": HISTORY_LIMIT, "before_seq": first_seq});
        match self.bridge.call("history", params).await {
            Ok(res) => {
                let messages = parse_messages(res.get("messages"));
                let empty = messages.is_empty();
                self.store.update(|s| {
                    s.messages = merge_messages(&s.messages, &messages);
                    s.history_loading = false;
                    s.follow_bottom = false;
                });
                if empty {
                    self.toast("That's the beginning of this chat.", ToastLevel::Info);
                }
            }
            Err(e) => {
                self.store.update(|s| s.history_loading = false);
                self.toast(e.message, ToastLevel::Error);
            }
        }
    }

    pub async fn new_chat(&self, title: Option<String>) {
        let params = match &title {
            Some(t) if !t.is_empty() => json!({"title": t}),
            _ => json!({}),
        };
        match self.bridge.call("new_chat", params).await {
            Ok(res) => {
                let chat: Chat =
                    serde_json::from_value(res.get("chat").cloned().unwrap_or_else(|| json!({})))
                        .unwrap_or_default();
                self.toast(format!("Started \"{}\"", chat.title), ToastLevel::Success);
                let _ = self.open_chat(chat, false).await;
                self.spawn_refresh_sessions();
            }
            Err(e) => self.toast(e.message, ToastLevel::Error),
        }
    }

    pub fn can_undo(&self) -> bool {
        self.inner
            .lock()
            .unwrap()
            .archived
            .as_ref()
            .is_some_and(|(_, until)| now_ms() < *until)
    }

    pub async fn undo_archive(&self) {
        let sid = {
            let mut inner = self.inner.lock().unwrap();
            match inner.archived.take() {
                Some((sid, until)) if now_ms() < until => Some(sid),
                _ => None,
            }
        };
        if let Some(sid) = sid {
            self.apply_session_op("unarchive", &sid, None).await;
        }
    }

    /// Delete goes through the approval modal; the rest apply directly.
    pub async fn session_op(&self, op: &str, session_id: &str, title: Option<String>) {
        if op == "delete" {
            self.request_approval(
                "session_op",
                json!({"op": "delete", "session_id": session_id}),
                Some("Delete this chat?"),
                None,
            );
            return;
        }
        self.apply_session_op(op, session_id, title).await;
    }

    async fn apply_session_op(&self, op: &str, session_id: &str, title: Option<String>) {
        let mut params = json!({"op": op, "session_id": session_id});
        if let Some(title) = &title {
            params["title"] = json!(title);
        }
        match self.bridge.call("session_op", params).await {
            Ok(_) => {
                if op == "archive" {
                    self.inner.lock().unwrap().archived =
                        Some((session_id.to_string(), now_ms() + 10_000));
                    self.toast("Archived. Press Ctrl+Z to undo.", ToastLevel::Success);
                } else {
                    let verb = match op {
                        "rename" => "Renamed",
                        "pin" => "Pinned",
                        "unpin" => "Unpinned",
                        "unarchive" => "Restored",
                        "delete" => "Deleted",
                        _ => "Done",
                    };
                    self.toast(verb, ToastLevel::Success);
                }
                let current = self.store.get().chat.session_id.clone();
                if (op == "delete" || op == "archive") && current.as_deref() == Some(session_id) {
                    let _ = self.open_chat(Chat::main(), false).await;
                } else if op == "rename" && current.as_deref() == Some(session_id) {
                    if let Some(title) = title {
                        self.store.update(|s| s.chat.title = title);
                    }
                }
                self.spawn_refresh_sessions();
            }
            Err(e) => self.toast(e.message, ToastLevel::Error),
        }
    }

    pub fn add_attachment(&self, raw_path: &str) {
        let path: String = raw_path.trim().chars().take(500).collect();
        if path.is_empty() {
            return;
        }
        self.store.update(|s| {
            if !s.attachments.contains(&path) {
                s.attachments.push(path);
                s.attachments.truncate(20);
            }
        });
    }

    pub fn remove_attachment(&self, index: usize) {
        self.store.update(|s| {
            if index < s.attachments.len() {
                s.attachments.remove(index);
            }
        });
    }

    /// Slash commands typed in the composer. Returns true when handled;
    /// async follow-ups run on spawned tasks.
    pub fn run_slash(&self, line: &str) -> bool {
        let mut parts = line[1..].split_whitespace();
        let cmd = parts.next().unwrap_or("").to_lowercase();
        let arg = parts.collect::<Vec<_>>().join(" ");
        if let Some((view, ..)) = VIEWS.iter().find(|(v, label, ..)| {
            v.id() == cmd || label.to_lowercase() == cmd || (cmd == "email" && *v == View::Mail)
        }) {
            let view = *view;
            let ctl = self.clone();
            spawn(async move { ctl.go(view).await });
            return true;
        }
        match cmd.as_str() {
            "new" => {
                if arg.is_empty() {
                    self.set_overlay(Some(new_chat_prompt()));
                } else {
                    let ctl = self.clone();
                    spawn(async move { ctl.new_chat(Some(arg)).await });
                }
                true
            }
            "main" => {
                let ctl = self.clone();
                spawn(async move {
                    let _ = ctl.open_chat(Chat::main(), false).await;
                });
                true
            }
            "chats" => {
                self.store.update(|s| {
                    s.sidebar_peek = true;
                    s.focus = Focus::Sidebar;
                });
                true
            }
            "rename" => {
                let (sid, title) = {
                    let s = self.store.get();
                    (s.chat.session_id.clone(), s.chat.title.clone())
                };
                match sid {
                    None => self.toast("The main chat can't be renamed.", ToastLevel::Info),
                    Some(sid) if !arg.is_empty() => {
                        let ctl = self.clone();
                        spawn(async move { ctl.session_op("rename", &sid, Some(arg)).await });
                    }
                    Some(sid) => self.set_overlay(Some(Overlay::Prompt {
                        title: "Rename chat".to_string(),
                        placeholder: "New title".to_string(),
                        input: title,
                        action: PromptAction::Rename,
                        target: Some(sid),
                    })),
                }
                true
            }
            "login" => {
                let ctl = self.clone();
                spawn(async move { ctl.login().await });
                true
            }
            "help" | "?" => {
                self.set_overlay(Some(Overlay::Help));
                true
            }
            "quit" | "exit" => {
                self.on_quit();
                true
            }
            "history" => {
                let ctl = self.clone();
                spawn(async move { ctl.load_older().await });
                true
            }
            "copy" => {
                self.copy_last_reply();
                true
            }
            _ => false,
        }
    }

    pub async fn send(&self, raw: &str, attachments: &[String]) {
        let text = raw.trim_end();
        if text.trim().is_empty() {
            return;
        }
        if text.starts_with('/') && self.run_slash(text) {
            return;
        }
        let refs: Vec<String> = attachments
            .iter()
            .filter(|p| !p.trim().is_empty())
            .take(20)
            .cloned()
            .collect();
        let wire_text = if refs.is_empty() {
            text.to_string()
        } else {
            format!("{text}\n\n[local attachments: {}]", refs.join(", "))
        };
        let key = {
            let mut inner = self.inner.lock().unwrap();
            inner.pending_counter += 1;
            format!("p{}-{}", now_ms(), inner.pending_counter)
        };
        let session_id = self.store.get().chat.session_id.clone();
        let generation = self.inner.lock().unwrap().chat_generation;
        self.store.update(|s| {
            s.pending.push(Pending {
                key: key.clone(),
                text: text.to_string(),
                at_ms: now_ms(),
                failed: false,
            });
            s.thinking_since_ms = Some(now_ms());
            s.awaiting = true;
            s.activities.clear();
            s.follow_bottom = true;
        });
        let baseline = self.capture_baseline().await;
        let params = json!({"text": wire_text, "attachments": refs});
        match self.bridge.call("send", params).await {
            Ok(res) => {
                // Defensive fallback for bridges that reply inline instead
                // of pushing message/draft/idle events.
                let settled = !self.store.get().pending.iter().any(|p| p.key == key);
                if !settled {
                    if let (Some(reply), Some(seq)) = (
                        res.get("text").and_then(|v| v.as_str()),
                        res.get("seq").and_then(|v| v.as_i64()),
                    ) {
                        let at = now_ms();
                        self.receive(Message::new(seq, Role::User, wire_text.clone(), at), None);
                        self.receive(
                            Message::new(seq + 1, Role::Assistant, reply.to_string(), at + 1),
                            None,
                        );
                        self.store.update(|s| {
                            s.awaiting = false;
                            s.thinking_since_ms = None;
                            s.draft = None;
                            s.pending.retain(|p| p.key != key);
                        });
                    }
                }
            }
            Err(e) if e.kind == "timeout" => {
                // The server may still be answering; poll history below.
            }
            Err(e) => {
                self.store.update(|s| {
                    for p in &mut s.pending {
                        if p.key == key {
                            p.failed = true;
                        }
                    }
                    s.thinking_since_ms = None;
                    s.awaiting = false;
                });
                if e.kind == "auth" {
                    self.ask_login();
                } else if e.kind == "not_found" {
                    self.toast(
                        "This chat was deleted. Back to your main chat.",
                        ToastLevel::Error,
                    );
                    let _ = self.open_chat(Chat::main(), false).await;
                } else {
                    self.toast(format!("Not sent: {}", e.message), ToastLevel::Error);
                }
                return;
            }
        }
        if self.store.get().awaiting {
            let ctl = self.clone();
            spawn(async move {
                ctl.poll_for_reply(&key, baseline, session_id.as_deref(), generation)
                    .await;
            });
        }
    }

    pub async fn retry_pending(&self, key: &str) {
        let text = {
            let mut s = self.store.get();
            let found = s
                .pending
                .iter()
                .find(|p| p.key == key)
                .map(|p| p.text.clone());
            s.pending.retain(|p| p.key != key);
            found
        };
        if let Some(text) = text {
            self.send(&text, &[]).await;
        }
    }

    async fn capture_baseline(&self) -> i64 {
        let mut baseline = self
            .store
            .get()
            .messages
            .iter()
            .map(|m| m.seq)
            .max()
            .unwrap_or(0);
        if let Ok(res) = self
            .bridge
            .call_timeout(
                "history",
                json!({"limit": 1}),
                Duration::from_millis(10_000),
            )
            .await
        {
            for m in parse_messages(res.get("messages")) {
                baseline = baseline.max(m.seq);
            }
        }
        baseline
    }

    /// History is the source of truth when live events were dropped.
    /// Bound to the chat+generation that started the send.
    async fn poll_for_reply(
        &self,
        key: &str,
        baseline: i64,
        session_id: Option<&str>,
        generation: u64,
    ) {
        let started = now_ms();
        let mut failures = 0u32;
        loop {
            if now_ms() - started >= 300_000 {
                break;
            }
            if generation != self.inner.lock().unwrap().chat_generation
                || !self.is_active(session_id)
            {
                return;
            }
            if !self.store.get().awaiting {
                return;
            }
            tokio::time::sleep(Duration::from_millis(3000)).await;
            match self.bridge.call("history", json!({"limit": 20})).await {
                Ok(res) => {
                    failures = 0;
                    for m in parse_messages(res.get("messages")) {
                        if m.role == Role::Assistant
                            && !m.push
                            && !m.widget
                            && m.r#final
                            && m.seq > baseline
                        {
                            self.receive(m, Some(key));
                        }
                    }
                    if !self.store.get().awaiting {
                        return;
                    }
                }
                Err(_) => failures += 1,
            }
        }
        if generation != self.inner.lock().unwrap().chat_generation {
            return;
        }
        if failures > 0 {
            self.toast(REPLY_POLL_FAILED, ToastLevel::Error);
        }
        self.store.update(|s| {
            s.awaiting = false;
            s.thinking_since_ms = None;
            s.draft = None;
            s.pending.retain(|p| p.key != key);
        });
    }

    // ------------------------------------------------------------------
    // Workspaces + approval mode + device approvals
    // ------------------------------------------------------------------

    pub async fn load_workspaces(&self) -> Vec<String> {
        match self.bridge.call("device.workspaces", json!({})).await {
            Ok(res) => {
                let roots = read_workspace_roots(res.get("roots"));
                self.store.update(|s| {
                    s.workspaces = roots.clone();
                    s.workspaces_loaded = true;
                });
                roots
            }
            Err(_) => self.store.get().workspaces.clone(),
        }
    }

    pub fn open_workspace_input(&self) {
        self.set_overlay(Some(Overlay::Workspace {
            input: String::new(),
            error: None,
        }));
    }

    pub async fn add_workspace(&self, raw: &str) -> bool {
        let path = raw.trim();
        if path.is_empty() {
            self.set_overlay(Some(Overlay::Workspace {
                input: raw.to_string(),
                error: Some(INVALID_WORKSPACE_PATH.to_string()),
            }));
            return false;
        }
        match self
            .bridge
            .call("device.workspaces.add", json!({"path": path}))
            .await
        {
            Ok(res) => {
                let roots = read_workspace_roots(res.get("roots"));
                self.store.update(|s| {
                    s.workspaces = roots;
                    s.workspaces_loaded = true;
                    s.overlay = None;
                });
                self.toast(web::ADD_WORKSPACE, ToastLevel::Success);
                true
            }
            Err(e) => {
                // Never echo the rejected path back into the UI.
                let message = if e.message == WORKSPACE_ROOT_FORBIDDEN {
                    WORKSPACE_ROOT_FORBIDDEN
                } else {
                    INVALID_WORKSPACE_PATH
                };
                self.set_overlay(Some(Overlay::Workspace {
                    input: raw.to_string(),
                    error: Some(message.to_string()),
                }));
                self.toast(message, ToastLevel::Error);
                false
            }
        }
    }

    pub async fn remove_workspace(&self, path: &str) {
        if path.is_empty() {
            return;
        }
        match self
            .bridge
            .call("device.workspaces.remove", json!({"path": path}))
            .await
        {
            Ok(res) => {
                let roots = read_workspace_roots(res.get("roots"));
                self.store.update(|s| {
                    s.workspaces = roots;
                    s.workspaces_loaded = true;
                });
            }
            Err(_) => {
                self.toast(INVALID_WORKSPACE_PATH, ToastLevel::Error);
                self.load_workspaces().await;
            }
        }
    }

    pub async fn load_approval_mode(&self) -> ApprovalMode {
        match self.bridge.call("device.mode", json!({})).await {
            Ok(res) => {
                let mode = ApprovalMode::parse(res.get("mode"));
                let changed = {
                    let mut inner = self.inner.lock().unwrap();
                    let changed = inner.mode_known && self.store.get().approval_mode != mode;
                    inner.mode_known = true;
                    changed
                };
                self.store.update(|s| s.approval_mode = mode);
                if changed {
                    self.toast(
                        format!("{}: {}", web::APPROVAL_MODE_CHANGED, mode.as_str()),
                        ToastLevel::Info,
                    );
                }
                mode
            }
            Err(_) => self.store.get().approval_mode,
        }
    }

    pub async fn toggle_approval_mode(&self) -> ApprovalMode {
        let next = self.store.get().approval_mode.next();
        match self
            .bridge
            .call("device.mode", json!({"mode": next.as_str()}))
            .await
        {
            Ok(res) => {
                let mode = ApprovalMode::parse(res.get("mode"));
                self.inner.lock().unwrap().mode_known = true;
                self.store.update(|s| s.approval_mode = mode);
                let level = if mode == ApprovalMode::OnRequest {
                    ToastLevel::Success
                } else {
                    ToastLevel::Info
                };
                self.toast(mode.toast(), level);
                mode
            }
            Err(_) => {
                self.toast(web::APPROVAL_MODE_FAILED, ToastLevel::Error);
                self.store.get().approval_mode
            }
        }
    }

    pub async fn refresh_device_status(&self) {
        if let Ok(res) = self.bridge.call("device_status", json!({})).await {
            self.store.update(|s| {
                s.device_enrolled = res
                    .get("enrolled")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                s.device_online = res.get("online").and_then(|v| v.as_bool());
            });
        }
    }

    pub async fn refresh_status(&self) {
        if let Ok(res) = self.bridge.call("status", json!({})).await {
            self.store.update(|s| {
                if let Some(vm) = res.get("vm_id").and_then(|v| v.as_str()) {
                    s.vm_id = vm.to_string();
                }
                if let Some(n) = res.get("unread").and_then(count_unread) {
                    s.unread = n;
                }
            });
        }
        if let Ok(res) = self.bridge.call("unread", json!({})).await {
            if let Some(n) = count_unread(&res) {
                self.store.update(|s| s.unread = n);
            }
        }
    }

    /// Re-read the pending device queue (the bridge is the source of truth;
    /// unsolicited events can be missed). Returns false on bridge failure
    /// so the caller can back off without erasing visible rows.
    pub async fn refresh_device_approvals(&self) -> bool {
        let res = match self.bridge.call("device_approvals", json!({})).await {
            Ok(res) => res,
            Err(_) => return false,
        };
        let decided = self.inner.lock().unwrap().decided_approvals.clone();
        let rows = normalize_approvals(&res, &decided, MAX_VISIBLE_APPROVALS);
        {
            let mut inner = self.inner.lock().unwrap();
            let ids: HashSet<&str> = rows.iter().map(|r| r.approval_id.as_str()).collect();
            inner
                .surfaced_approvals
                .retain(|id, _| ids.contains(id.as_str()));
            inner.last_device_approval = rows.first().map(|r| r.approval_id.clone());
        }
        for row in rows.iter().take(20) {
            self.surface_device_approval(
                &json!({"approval_id": row.approval_id, "detail": row.detail}),
                true,
            );
        }
        self.store.update(|s| {
            s.approval_selected = clamp_index(s.approval_selected as i64, rows.len());
            s.device_approvals = rows;
        });
        true
    }

    /// Decide one pending device approval by exact id (panel buttons/keys).
    pub async fn decide_device_approval(&self, approval_id: &str, decision: &str) -> bool {
        self.inner
            .lock()
            .unwrap()
            .decided_approvals
            .insert(approval_id.to_string());
        self.store.update(|s| {
            s.device_approvals = without_approval(&s.device_approvals, approval_id);
            s.approval_selected = clamp_index(s.approval_selected as i64, s.device_approvals.len());
        });
        let params = json!({"approval_id": approval_id, "decision": decision});
        let ok = match self.bridge.call("device_approve", params).await {
            Ok(res) => {
                let status = res.get("status").and_then(|v| v.as_str()).unwrap_or("");
                !matches!(status, "error" | "unknown" | "pending")
            }
            Err(_) => false,
        };
        if ok {
            self.toast(
                if decision == "approve" {
                    "Device request approved"
                } else {
                    "Device request denied"
                },
                ToastLevel::Success,
            );
        } else {
            self.inner
                .lock()
                .unwrap()
                .decided_approvals
                .remove(approval_id);
            self.toast("Could not record that decision.", ToastLevel::Error);
        }
        self.refresh_device_approvals().await;
        ok
    }

    /// Ctrl+G / Ctrl+Shift+G: decide the oldest pending device request.
    pub async fn decide_next_device_approval(&self, decision: &str) {
        let event_id = self.inner.lock().unwrap().last_device_approval.take();
        if let Some(id) = event_id {
            if self.decide_device_approval(&id, decision).await {
                return;
            }
            // Stale event id: fall through to the live queue.
        }
        if !self.refresh_device_approvals().await {
            self.toast("Could not record that decision.", ToastLevel::Error);
            return;
        }
        let next = self
            .store
            .get()
            .device_approvals
            .first()
            .map(|r| r.approval_id.clone());
        match next {
            Some(id) => {
                self.decide_device_approval(&id, decision).await;
            }
            None => self.toast("No pending device approval.", ToastLevel::Info),
        }
    }

    // ------------------------------------------------------------------
    // Palette dispatch + local approval gate
    // ------------------------------------------------------------------

    /// Submit JSON params from the palette overlay (fixed parse error).
    pub fn submit_method_params(&self, method: &str, source: &str) -> bool {
        let parsed: Result<Value, _> = serde_json::from_str(source);
        match parsed {
            Ok(Value::Object(map)) => {
                self.set_overlay(None);
                let ctl = self.clone();
                let method = method.to_string();
                spawn(async move {
                    ctl.dispatch_method(&method, Value::Object(map)).await;
                });
                true
            }
            _ => {
                self.toast(INVALID_JSON_PARAMS, ToastLevel::Error);
                false
            }
        }
    }

    /// Single dispatch path for runtime-selected methods. Mutating
    /// methods open the approval modal and dispatch nothing yet.
    pub async fn dispatch_method(&self, method: &str, params: Value) {
        if is_mutating_method(method, &params) {
            self.request_approval(method, params, None, None);
            return;
        }
        let _ = self.bridge.call(method, params).await;
    }

    pub fn request_approval(
        &self,
        method: &str,
        params: Value,
        label: Option<&str>,
        timeout_ms: Option<u64>,
    ) {
        self.store.update(|s| {
            s.active_tool = method.to_string();
            s.overlay = Some(Overlay::Approve {
                action: format!("bridge:{method}"),
                label: label.map(|l| l.to_string()),
                detail: approval_detail(method, &params),
                method: method.to_string(),
                params,
                timeout_ms,
            });
        });
    }

    /// Settle the approval modal. Deny is a true no-op: nothing dispatched.
    pub async fn decide_approval(&self, decision: &str) {
        let overlay = {
            let mut s = self.store.get();
            match s.overlay.take() {
                Some(o @ Overlay::Approve { .. }) => {
                    s.active_tool.clear();
                    Some(o)
                }
                other => {
                    s.overlay = other;
                    None
                }
            }
        };
        let Some(Overlay::Approve {
            method,
            params,
            timeout_ms,
            ..
        }) = overlay
        else {
            return;
        };
        if decision != "approve" {
            return;
        }
        let timeout = timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(crate::transport::DEFAULT_TIMEOUT);
        let result = self
            .bridge
            .call_timeout(&method, params.clone(), timeout)
            .await;
        match result {
            Ok(mut result) => {
                // The bridge binds mutating requests to a request-specific
                // id: settle that exact approval, retry once with its id.
                if result.get("status").and_then(|v| v.as_str()) == Some("pending") {
                    if let Some(id) = result
                        .get("approval_id")
                        .and_then(|v| v.as_str())
                        .map(|s| s.to_string())
                    {
                        let settled = self
                            .bridge
                            .call("approve", json!({"approval_id": id, "decision": "approve"}))
                            .await;
                        if let Ok(settled) = settled {
                            if settled.get("status").and_then(|v| v.as_str()) == Some("approved") {
                                let mut retry = params.clone();
                                retry["approval_id"] = json!(id);
                                if let Ok(r) =
                                    self.bridge.call_timeout(&method, retry, timeout).await
                                {
                                    result = r;
                                }
                            }
                        }
                    }
                }
                self.after_approved(&method, &params, &result).await;
            }
            Err(e) => {
                self.toast(
                    format!("Couldn't run {method}: {}", e.message),
                    ToastLevel::Error,
                );
            }
        }
    }

    async fn after_approved(&self, method: &str, params: &Value, result: &Value) {
        match method {
            "session_op" if params.get("op").and_then(|v| v.as_str()) == Some("delete") => {
                self.toast("Deleted", ToastLevel::Success);
                let sid = params.get("session_id").and_then(|v| v.as_str());
                if self.store.get().chat.session_id.as_deref() == sid {
                    let _ = self.open_chat(Chat::main(), false).await;
                }
                self.spawn_refresh_sessions();
            }
            "idea_exec" => {
                self.toast("Your Muse is on it", ToastLevel::Success);
                self.go(View::Chat).await;
            }
            "download" => {
                let row = result
                    .get("rows")
                    .and_then(|v| v.as_array())
                    .and_then(|r| r.first());
                match row {
                    Some(row) if row.get("error").is_some() => {
                        let error = row.get("error").and_then(|v| v.as_str()).unwrap_or("");
                        self.toast(
                            format!("Download failed: {}", safe_detail(error, 120)),
                            ToastLevel::Error,
                        );
                    }
                    Some(row) if row.get("skipped").is_some() => {
                        let file = row.get("file").and_then(|v| v.as_str()).unwrap_or("");
                        self.toast(format!("Already saved: {file}"), ToastLevel::Info);
                    }
                    Some(row) => {
                        let file = row.get("file").and_then(|v| v.as_str()).unwrap_or("");
                        self.toast(format!("Saved {file}"), ToastLevel::Success);
                    }
                    None => {}
                }
            }
            _ => {}
        }
    }

    pub fn toggle_theme(&self) {
        self.store.update(|s| s.theme_mode = s.theme_mode.next());
    }

    pub fn run_idea(&self, id: &str) {
        self.request_approval(
            "idea_exec",
            json!({"id": id}),
            Some("Ask your Muse to do this?"),
            None,
        );
    }

    /// Open a card/link URL in the system browser (`openUrl` in the Bun
    /// controller). Only http(s) URLs are handed to the opener, as argv
    /// (never a shell), and the toast never echoes the URL back.
    pub fn open_url(&self, url: &str) {
        if !(url.starts_with("https://") || url.starts_with("http://")) {
            return;
        }
        let mut command = if cfg!(target_os = "macos") {
            let mut c = std::process::Command::new("open");
            c.arg(url);
            c
        } else if cfg!(target_os = "windows") {
            let mut c = std::process::Command::new("cmd");
            c.args(["/c", "start", "", url]);
            c
        } else if cfg!(target_os = "android") {
            // Termux:API browser bridge; no xdg-open on Android.
            let mut c = std::process::Command::new("termux-open-url");
            c.arg(url);
            c
        } else {
            let mut c = std::process::Command::new("xdg-open");
            c.arg(url);
            c
        };
        let launched = match command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(_) => true,
            // Termux without the Termux:API package: try xdg-open (X11).
            Err(_) if cfg!(target_os = "android") => std::process::Command::new("xdg-open")
                .arg(url)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .is_ok(),
            Err(_) => false,
        };
        if launched {
            self.toast("Opened in your browser", ToastLevel::Info);
        } else {
            self.toast("Couldn't open a browser.", ToastLevel::Error);
        }
    }

    pub fn download(&self, path: &str) {
        self.request_approval(
            "download",
            json!({"path": path}),
            Some("Download this file?"),
            Some(300_000),
        );
    }

    // ------------------------------------------------------------------
    // Views (feed/goals/ideas/tasks/mail/files) + right-panel data
    // ------------------------------------------------------------------

    pub async fn go(&self, view: View) {
        self.store.update(|s| {
            s.view = view;
            s.focus = if view == View::Chat {
                Focus::Composer
            } else {
                Focus::List
            };
            s.overlay = None;
            s.list_scroll = 0;
        });
        if view != View::Chat {
            self.load_view(view, false).await;
        }
    }

    pub async fn load_view(&self, view: View, force: bool) {
        if view == View::Chat {
            return;
        }
        if !force {
            let s = self.store.get();
            let (status, at) = match view {
                View::Feed => (s.feed.status, s.feed.at_ms),
                View::Goals => (s.goals.status, s.goals.at_ms),
                View::Ideas => (s.ideas.status, s.ideas.at_ms),
                View::Tasks => (s.tasks.status, s.tasks.at_ms),
                View::Mail => (s.mail.status, s.mail.at_ms),
                View::Files => (s.files.status, s.files.at_ms),
                View::Chat => (LoadStatus::Idle, 0),
            };
            if status == LoadStatus::Ready && at != 0 && now_ms() - at < 60_000 {
                return;
            }
        }
        self.set_view_loading(view);
        let result: Result<Value, BridgeError> = match view {
            View::Feed => self.bridge.call("feed", json!({"limit": 50})).await,
            View::Goals => self.bridge.call("goals", json!({})).await,
            View::Ideas => self.bridge.call("ideas", json!({})).await,
            View::Tasks => {
                let tasks = self.bridge.call("tasks", json!({})).await;
                match tasks {
                    Ok(t) => {
                        let runs = self
                            .bridge
                            .call("task_runs", json!({"limit": 10}))
                            .await
                            .unwrap_or_else(|_| json!({"runs": []}));
                        Ok(
                            json!({"tasks": t.get("tasks").cloned().unwrap_or_else(|| json!([])),
                                  "runs": runs.get("runs").cloned().unwrap_or_else(|| json!([]))}),
                        )
                    }
                    Err(e) => Err(e),
                }
            }
            View::Mail => self.bridge.call("email", json!({})).await,
            View::Files => self.bridge.call("files", json!({"limit": 200})).await,
            View::Chat => unreachable!(),
        };
        match result {
            Ok(res) => self.set_view_ready(view, &res),
            Err(e) => {
                let off = e
                    .code
                    .as_deref()
                    .is_some_and(|c| c.ends_with("_not_enabled"));
                self.set_view_error(view, e.message.clone(), off);
                if e.kind == "auth" {
                    self.ask_login();
                }
            }
        }
    }

    fn set_view_loading(&self, view: View) {
        self.store.update(|s| match view {
            View::Feed => s.feed.status = LoadStatus::Loading,
            View::Goals => s.goals.status = LoadStatus::Loading,
            View::Ideas => s.ideas.status = LoadStatus::Loading,
            View::Tasks => s.tasks.status = LoadStatus::Loading,
            View::Mail => s.mail.status = LoadStatus::Loading,
            View::Files => s.files.status = LoadStatus::Loading,
            View::Chat => {}
        });
    }

    fn set_view_ready(&self, view: View, res: &Value) {
        let now = now_ms();
        self.store.update(|s| match view {
            View::Feed => {
                s.feed = Loadable::ready(parse_list(res.get("units")), now);
            }
            View::Goals => s.goals = Loadable::ready(parse_list(res.get("goals")), now),
            View::Ideas => s.ideas = Loadable::ready(parse_list(res.get("ideas")), now),
            View::Tasks => {
                s.tasks = Loadable::ready(
                    TasksData {
                        tasks: parse_list(res.get("tasks")),
                        runs: parse_list(res.get("runs")),
                    },
                    now,
                );
            }
            View::Mail => {
                s.mail = Loadable::ready(
                    MailData {
                        mailbox: res.get("mailbox").cloned().unwrap_or(Value::Null),
                        threads: parse_list(res.get("threads")),
                    },
                    now,
                );
            }
            View::Files => s.files = Loadable::ready(parse_list(res.get("files")), now),
            View::Chat => {}
        });
    }

    fn set_view_error(&self, view: View, error: String, off: bool) {
        self.store.update(|s| {
            macro_rules! set {
                ($field:ident) => {{
                    s.$field.status = LoadStatus::Error;
                    s.$field.error = Some(error.clone());
                    s.$field.off = off;
                }};
            }
            match view {
                View::Feed => set!(feed),
                View::Goals => set!(goals),
                View::Ideas => set!(ideas),
                View::Tasks => set!(tasks),
                View::Mail => set!(mail),
                View::Files => set!(files),
                View::Chat => {}
            }
        });
    }

    pub async fn react(&self, unit: &str, reaction: &str) {
        let prev = self.store.get().feed.data.as_ref().and_then(|units| {
            units
                .iter()
                .find(|u| u.id == unit)
                .and_then(|u| u.reaction.clone())
        });
        let mark = |ctl: &Controller, value: Option<String>| {
            ctl.store.update(|s| {
                if let Some(units) = &mut s.feed.data {
                    for u in units.iter_mut() {
                        if u.id == unit {
                            u.reaction = value.clone();
                        }
                    }
                }
            });
        };
        mark(self, Some(reaction.to_string()));
        match self
            .bridge
            .call("feed_react", json!({"unit": unit, "reaction": reaction}))
            .await
        {
            Ok(_) => {
                let text = match reaction {
                    "love" => "Loved it ♥",
                    "like" => "Liked",
                    _ => "Got it, less like this",
                };
                self.toast(text, ToastLevel::Success);
            }
            Err(e) => {
                mark(self, prev);
                self.toast(e.message, ToastLevel::Error);
            }
        }
    }

    pub async fn open_mail_thread(&self, id: &str) {
        self.store.update(|s| {
            s.mail_thread.status = LoadStatus::Loading;
            s.mail_thread_id = Some(id.to_string());
        });
        match self.bridge.call("email_thread", json!({"id": id})).await {
            Ok(res) => {
                let messages = parse_list(res.get("messages"));
                self.store.update(|s| {
                    s.mail_thread = Loadable::ready(messages, now_ms());
                });
            }
            Err(e) => {
                self.store.update(|s| {
                    s.mail_thread.status = LoadStatus::Error;
                    s.mail_thread.error = Some(e.message.clone());
                });
            }
        }
    }

    /// Load the Atividade event log through `replay`.
    pub async fn load_events(&self) {
        if let Ok(res) = self.bridge.call("replay", json!({})).await {
            let events: Vec<EventRow> = parse_list(res.get("events"));
            self.store.update(|s| s.events = events);
        }
    }

    /// Record a ui.replay in the audited log, then re-read after `seq`.
    pub async fn replay_from(&self, seq: i64) {
        let _ = self
            .bridge
            .call(
                "event_log",
                json!({"kind": "ui.replay", "payload": {"after_seq": seq}}),
            )
            .await;
        if let Ok(res) = self.bridge.call("replay", json!({"after_seq": seq})).await {
            let incoming: Vec<EventRow> = parse_list(res.get("events"));
            self.store.update(|s| {
                let mut by_seq: std::collections::HashMap<i64, EventRow> =
                    s.events.iter().map(|e| (e.seq, e.clone())).collect();
                for e in incoming {
                    by_seq.insert(e.seq, e);
                }
                let mut merged: Vec<EventRow> = by_seq.into_values().collect();
                merged.sort_by_key(|e| e.seq);
                s.events = merged;
            });
        }
    }

    /// Configurações heartbeat via the raw feed.status route (read-only).
    pub async fn load_heartbeat(&self) {
        let params = json!({"method": "feed.status", "body": {}, "params": {}, "timeout": 5});
        let detail = match self.bridge.call("raw", params).await {
            Ok(res) => heartbeat_detail(&res),
            Err(_) => None,
        };
        self.store.update(|s| s.heartbeat = detail);
    }

    /// Background refresh loops (status 30s, device 5s, workspaces/mode
    /// 15s, approvals 2s with backoff). Spawned once by the run loop.
    pub fn start_background(&self) {
        let ctl = self.clone();
        spawn(async move {
            let mut failures = 0u32;
            loop {
                tokio::time::sleep(Duration::from_millis(approval_poll_delay_ms(failures))).await;
                if ctl.store.get().phase == BootPhase::Ready {
                    failures = if ctl.refresh_device_approvals().await {
                        0
                    } else {
                        failures + 1
                    };
                }
            }
        });
        let ctl = self.clone();
        spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(5000)).await;
                if ctl.store.get().phase == BootPhase::Ready {
                    ctl.refresh_device_status().await;
                }
            }
        });
        let ctl = self.clone();
        spawn(async move {
            let mut tick = 0u64;
            loop {
                tokio::time::sleep(Duration::from_millis(15_000)).await;
                if ctl.store.get().phase == BootPhase::Ready {
                    ctl.load_approval_mode().await;
                    ctl.load_workspaces().await;
                    tick += 1;
                    if tick.is_multiple_of(2) {
                        ctl.refresh_status().await;
                    }
                }
            }
        });
    }
}

pub fn new_chat_prompt() -> Overlay {
    Overlay::Prompt {
        title: "New chat".to_string(),
        placeholder: "What's it about?".to_string(),
        input: String::new(),
        action: PromptAction::NewChat,
        target: None,
    }
}

fn str_field(value: &Value, key: &str, max: usize) -> String {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .chars()
        .take(max)
        .collect()
}

fn parse_message(value: Option<&Value>) -> Option<Message> {
    value.and_then(|v| serde_json::from_value(v.clone()).ok())
}

fn parse_messages(value: Option<&Value>) -> Vec<Message> {
    parse_list(value)
}

fn parse_list<T: serde::de::DeserializeOwned>(value: Option<&Value>) -> Vec<T> {
    value
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default()
}

/// Spawn when a runtime exists; in sync unit tests the follow-up is
/// dropped instead of panicking (the direct call path still works).
pub fn spawn<F>(future: F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    if tokio::runtime::Handle::try_current().is_ok() {
        tokio::spawn(future);
    }
}
