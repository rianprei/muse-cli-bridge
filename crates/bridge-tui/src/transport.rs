//! JSON-lines transport to the bridge process (`muse-tui/src/bridge.ts`).
//!
//! One JSON object per line in each direction: request
//! `{id, method, params}`, reply `{id, result|error}`, unsolicited event
//! `{event, data}`. [`BridgeClient`] correlates replies, queues events and
//! enforces timeouts. [`crate::fake::FakeTransport`] is the in-memory test
//! double; [`crate::spawn::SpawnTransport`] runs the bridge binary.

use crate::protocol::BridgeError;
use async_trait::async_trait;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

/// Upper bound for one protocol line (1MiB; bridge events cap at 64KB).
pub const MAX_LINE_BYTES: usize = 1_048_576;
const MAX_STDERR_LINE_BYTES: usize = 8_192;
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(120_000);

#[derive(Debug, Clone)]
pub enum TransportEvent {
    Line(String),
    Closed(Option<i32>),
}

/// A line-oriented channel to a bridge: child process or in-memory fake.
#[async_trait]
pub trait Transport: Send + Sync {
    async fn send_line(&self, line: String) -> Result<(), BridgeError>;
    /// Taken once by [`BridgeClient`]; later calls return `None`.
    fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<TransportEvent>>;
    async fn close(&self);
}

/// Redact credential shapes from one stderr line before it reaches a log:
/// Bearer tokens, `key=value` secrets, JWTs, known key prefixes, long hex.
pub fn redact_stderr(text: &str) -> String {
    let capped: String = text.chars().take(MAX_STDERR_LINE_BYTES).collect();
    let mut out = String::with_capacity(capped.len());
    for token in capped.split_inclusive(|c: char| c.is_whitespace()) {
        out.push_str(&redact_token(token));
    }
    redact_bearer(&out)
}

fn redact_bearer(text: &str) -> String {
    let lower = text.to_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut rest_lower = lower.as_str();
    while let Some(at) = rest_lower.find("bearer ") {
        let value_start = at + "bearer ".len();
        let value = &rest[value_start..];
        let value_len = value
            .find(|c: char| c.is_whitespace())
            .unwrap_or(value.len());
        if value_len < 8 {
            break;
        }
        out.push_str(&rest[..value_start]);
        out.push_str("[REDACTED]");
        rest = &rest[value_start + value_len..];
        rest_lower = &rest_lower[value_start + value_len..];
    }
    out.push_str(rest);
    out
}

fn redact_token(token: &str) -> String {
    let trimmed = token.trim_end();
    let suffix = &token[trimmed.len()..];
    let lower = trimmed.to_lowercase();
    for key in [
        "token",
        "secret",
        "password",
        "passwd",
        "api_key",
        "api-key",
        "apikey",
        "authorization",
        "cookie",
        "credential",
        "credentials",
        "private_key",
        "access_key",
        "refresh_token",
    ] {
        if lower.starts_with(key) {
            let after = &trimmed[key.len()..];
            let after_trim = after.trim_start();
            if after_trim.starts_with('=') || after_trim.starts_with(':') {
                let sep_len = trimmed.len() - after_trim.len() + 1;
                return format!("{}[REDACTED]{suffix}", &trimmed[..sep_len]);
            }
        }
    }
    if trimmed.starts_with("eyJ") && trimmed.matches('.').count() >= 2 && trimmed.len() > 24 {
        return format!("[REDACTED]{suffix}");
    }
    for prefix in [
        "sk-", "sk_", "pk-", "ghp_", "gho_", "ghu_", "ghs_", "ghr_", "xoxb-", "xoxp-", "AIza",
    ] {
        if trimmed.starts_with(prefix) && trimmed.len() >= prefix.len() + 12 {
            return format!("[REDACTED]{suffix}");
        }
    }
    if trimmed.len() >= 48 && trimmed.chars().all(|c| c.is_ascii_hexdigit()) {
        return format!("[REDACTED]{suffix}");
    }
    token.to_string()
}

type Pending = HashMap<u64, oneshot::Sender<Result<Value, BridgeError>>>;

struct ClientInner {
    transport: Arc<dyn Transport>,
    next_id: AtomicU64,
    pending: Mutex<Pending>,
    events_tx: mpsc::UnboundedSender<(String, Value)>,
    events_rx: tokio::sync::Mutex<Option<mpsc::UnboundedReceiver<(String, Value)>>>,
    closed: AtomicBool,
    started: AtomicBool,
}

/// Correlating JSON-lines client. Cheap to clone; requests run
/// concurrently, so an approval decision never queues behind a long send.
#[derive(Clone)]
pub struct BridgeClient {
    inner: Arc<ClientInner>,
}

impl BridgeClient {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        BridgeClient {
            inner: Arc::new(ClientInner {
                transport,
                next_id: AtomicU64::new(1),
                pending: Mutex::new(HashMap::new()),
                events_tx,
                events_rx: tokio::sync::Mutex::new(Some(events_rx)),
                closed: AtomicBool::new(false),
                started: AtomicBool::new(false),
            }),
        }
    }

    fn ensure_started(&self) {
        if self.inner.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(mut rx) = self.inner.transport.take_receiver() else {
            return;
        };
        let inner = self.inner.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                match event {
                    TransportEvent::Line(line) => handle_line(&inner, &line),
                    TransportEvent::Closed(code) => {
                        inner.closed.store(true, Ordering::SeqCst);
                        fail_pending(&inner);
                        let _ = inner.events_tx.send((
                            "exit".to_string(),
                            json!({"code": code, "reason": if code == Some(0) { "closed" } else { "crashed" }}),
                        ));
                        break;
                    }
                }
            }
        });
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, BridgeError> {
        self.ensure_started();
        if self.is_closed() {
            return Err(BridgeError::stopped());
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.inner.pending.lock().unwrap().insert(id, tx);
        let frame = json!({"id": id, "method": method, "params": params});
        if let Err(e) = self.inner.transport.send_line(frame.to_string()).await {
            self.inner.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        if timeout.is_zero() {
            return rx.await.unwrap_or_else(|_| Err(BridgeError::stopped()));
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(BridgeError::stopped()),
            Err(_) => {
                self.inner.pending.lock().unwrap().remove(&id);
                Err(BridgeError::new(
                    "timeout",
                    format!("{method} took longer than {} s", timeout.as_secs()),
                ))
            }
        }
    }

    /// Runtime-selected method (the command palette holds strings).
    pub async fn call(&self, method: &str, params: Value) -> Result<Value, BridgeError> {
        self.request(method, params, DEFAULT_TIMEOUT).await
    }

    pub async fn call_timeout(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, BridgeError> {
        self.request(method, params, timeout).await
    }

    /// Next unsolicited bridge event (single consumer: run loop or tests).
    pub async fn next_event(&self) -> Option<(String, Value)> {
        self.ensure_started();
        let mut guard = self.inner.events_rx.lock().await;
        match guard.as_mut() {
            Some(rx) => rx.recv().await,
            None => None,
        }
    }

    /// Drain already-queued events without blocking.
    pub fn poll_events(&self) -> Vec<(String, Value)> {
        self.ensure_started();
        let Ok(mut guard) = self.inner.events_rx.try_lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(rx) = guard.as_mut() {
            while let Ok(event) = rx.try_recv() {
                out.push(event);
            }
        }
        out
    }

    /// Best-effort shutdown frame, then close the transport.
    pub async fn close(&self) {
        if !self.inner.closed.swap(true, Ordering::SeqCst) {
            fail_pending(&self.inner);
            let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
            let frame = json!({"id": id, "method": "shutdown", "params": {}});
            let _ = self.inner.transport.send_line(frame.to_string()).await;
        }
        self.inner.transport.close().await;
    }
}

fn fail_pending(inner: &ClientInner) {
    let pending: Pending = std::mem::take(&mut *inner.pending.lock().unwrap());
    for (_, tx) in pending {
        let _ = tx.send(Err(BridgeError::stopped()));
    }
}

fn handle_line(inner: &ClientInner, raw: &str) {
    let line = raw.trim_start_matches('\u{feff}').trim();
    if line.is_empty() || line.len() > MAX_LINE_BYTES {
        return;
    }
    let Ok(msg) = serde_json::from_str::<Value>(line) else {
        return;
    };
    if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
        if let Some(tx) = inner.pending.lock().unwrap().remove(&id) {
            let result = match msg.get("error") {
                Some(error) if !error.is_null() => Err(BridgeError::from_value(error)),
                _ => Ok(msg.get("result").cloned().unwrap_or(Value::Null)),
            };
            let _ = tx.send(result);
        }
        return;
    }
    if let Some(event) = msg.get("event").and_then(|v| v.as_str()) {
        if !event.is_empty() {
            let data = msg.get("data").cloned().unwrap_or(Value::Null);
            let _ = inner.events_tx.send((event.to_string(), data));
        }
    }
}
