//! HTTP surface (parity: `server.py` + `adapters/openai.py` +
//! `adapters/anthropic.py`): `GET /v1/models`,
//! `POST /v1/chat/completions`, `POST /v1/messages`, loopback default
//! `127.0.0.1:8765`, optional `MUSE2API_ADMIN_KEY` auth on every route,
//! fixed secret-free error bodies, SSE streaming and buffered replies.
//! Bridge-anything: the admin key is stored only as a SHA-256 hash,
//! scoped per route class (`models` / `chat` / `health`).
//!
//! mitmproxy-inspired proxy layer (see `proxy.rs` + `docs/proxy.md`):
//! every request is a redacted flow (JSONL log + `GET /v1/proxy/flows`),
//! `GET /health` / `GET /v1/health` expose metrics, brain concurrency
//! is gated (queue with timeout, then a clear OpenAI-shaped 429), a
//! total deadline bounds each brain request (504), and debug-only
//! client replay lives at `POST /v1/proxy/replay/{flow_id}`.

use std::collections::VecDeque;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use axum::Router;
use futures::stream;
use futures::StreamExt;
use serde_json::{json, Map, Value};

use crate::proxy::{
    classify_error, dedicated_session_status, now_unix_ms, FlowCtx, FlowMeta, FlowRecord,
    ProxyOptions, ProxyState, SharedFlowMeta,
};
use crate::types::{ChatEngine, ChatRequest, ChunkKind, ChunkStream, EngineError};

pub const DEFAULT_MODEL: &str = "muse";
/// Single source of truth for `serve --http`'s loopback-only default bind.
pub const DEFAULT_BIND: &str = "127.0.0.1:8765";
const ADMIN_KEY_ENV: &str = "MUSE2API_ADMIN_KEY";
const ADMIN_KEY_SCOPES_ENV: &str = "MUSE2API_ADMIN_KEY_SCOPES";
const FIXED_AUTH_MESSAGE: &str = "authentication required";
const GENERIC_ERROR: &str = "engine error";

pub fn default_addr() -> SocketAddr {
    DEFAULT_BIND.parse().expect("static loopback bind parses")
}

#[derive(Clone)]
pub struct ServerState {
    engine: Arc<dyn ChatEngine>,
    /// SHA-256 of the admin key; the plaintext is never retained.
    admin_key_hash: Option<[u8; 32]>,
    /// Route-class scopes granted to the key: `models`, `chat`, `health`.
    admin_scopes: Vec<String>,
    /// mitmproxy-style proxy state: options, metrics, flows, brain gate.
    proxy: Arc<ProxyState>,
}

fn hash_key(key: &str) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::digest(key.as_bytes()).into()
}

fn parse_scopes(raw: Option<&str>) -> Vec<String> {
    match raw {
        None => vec![
            "models".to_string(),
            "chat".to_string(),
            "health".to_string(),
        ],
        Some(text) => text
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| matches!(s.as_str(), "models" | "chat" | "health"))
            .collect(),
    }
}

impl ServerState {
    /// Open surface (no admin key): local/offline use only.
    pub fn new(engine: Arc<dyn ChatEngine>) -> Self {
        Self {
            engine,
            admin_key_hash: None,
            admin_scopes: parse_scopes(None),
            proxy: Arc::new(ProxyState::new(ProxyOptions::default())),
        }
    }

    pub fn with_admin_key(engine: Arc<dyn ChatEngine>, admin_key: Option<String>) -> Self {
        Self::with_admin_key_scopes(engine, admin_key, None)
    }

    pub fn with_admin_key_scopes(
        engine: Arc<dyn ChatEngine>,
        admin_key: Option<String>,
        scopes: Option<&str>,
    ) -> Self {
        let admin_key_hash = admin_key.filter(|k| !k.is_empty()).map(|k| hash_key(&k));
        Self {
            engine,
            admin_key_hash,
            admin_scopes: parse_scopes(scopes),
            proxy: Arc::new(ProxyState::new(ProxyOptions::default())),
        }
    }

    /// Override proxy options (tests, explicit wiring). Production
    /// `serve --http` gets them from the environment via `from_env`.
    pub fn with_proxy_options(mut self, options: ProxyOptions) -> Self {
        self.proxy = Arc::new(ProxyState::new(options));
        self
    }

    /// Read `MUSE2API_ADMIN_KEY` once, at startup. Unset/empty = open.
    /// The key is never logged or echoed.
    pub fn from_env(engine: Arc<dyn ChatEngine>) -> Self {
        Self::with_admin_key_scopes(
            engine,
            std::env::var(ADMIN_KEY_ENV).ok(),
            std::env::var(ADMIN_KEY_SCOPES_ENV).ok().as_deref(),
        )
        .with_proxy_options(ProxyOptions::from_env())
    }

    pub fn auth_enabled(&self) -> bool {
        self.admin_key_hash.is_some()
    }
}

/// Bind `addr` and serve until the process stops. Callers pass
/// [`default_addr`] for the loopback default; no other bind is implied.
pub async fn serve_http(addr: SocketAddr, state: ServerState) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, router(state)).await
}

pub fn router(state: ServerState) -> Router {
    Router::new()
        .route("/v1/models", get(models))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/messages", post(messages))
        .route("/health", get(health))
        .route("/v1/health", get(health))
        .route("/v1/proxy/flows", get(list_flows))
        .route("/v1/proxy/replay/{flow_id}", post(replay_flow))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(state.clone(), auth_guard))
        .with_state(state)
}

async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, Json(json!({"detail": "Not Found"}))).into_response()
}

// -- auth -------------------------------------------------------------------

/// Constant-time byte comparison; never logs or echoes either value.
fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.is_empty() {
        return false;
    }
    let mut diff = (a.len() ^ b.len()) as u32;
    let len = a.len().max(b.len());
    for i in 0..len {
        let x = a.get(i).copied().unwrap_or(0) as u32;
        let y = b.get(i).copied().unwrap_or(0) as u32;
        diff |= x ^ y;
    }
    diff == 0
}

/// Bearer and x-api-key are accepted independently: one bad header cannot
/// veto the other.
fn authorized(headers: &HeaderMap, admin_key_hash: &[u8; 32]) -> bool {
    for value in headers.get_all(header::AUTHORIZATION) {
        if let Ok(value) = value.to_str() {
            let mut parts = value.splitn(2, char::is_whitespace);
            if let (Some(scheme), Some(token)) = (parts.next(), parts.next()) {
                if scheme.eq_ignore_ascii_case("bearer")
                    && ct_eq(&hash_key(token.trim()), admin_key_hash)
                {
                    return true;
                }
            }
        }
    }
    for value in headers.get_all("x-api-key") {
        if let Ok(value) = value.to_str() {
            if ct_eq(&hash_key(value.trim()), admin_key_hash) {
                return true;
            }
        }
    }
    false
}

fn unauthorized(path: &str) -> Response {
    let body = if path == "/v1/messages" {
        json!({"type": "error", "error": {"type": "authentication_error", "message": FIXED_AUTH_MESSAGE}})
    } else {
        json!({"error": {"message": FIXED_AUTH_MESSAGE, "type": "invalid_request_error"}})
    };
    (StatusCode::UNAUTHORIZED, Json(body)).into_response()
}

fn required_scope(path: &str) -> Option<&'static str> {
    match path {
        "/v1/models" | "/v1/proxy/flows" => Some("models"),
        "/v1/chat/completions" | "/v1/messages" => Some("chat"),
        "/health" | "/v1/health" => Some("health"),
        _ if path.starts_with("/v1/proxy/replay/") => Some("chat"),
        _ => None,
    }
}

/// The `health` scope is its own grant; a `models` key (the DeskDive
/// brain key already holds models+chat) may also read health, so
/// existing `serve.env` scope lists keep working unchanged.
fn scope_satisfied(granted: &[String], required: &str) -> bool {
    granted.iter().any(|s| s == required)
        || (required == "health" && granted.iter().any(|s| s == "models"))
}

/// Auth + flow middleware (mitmproxy flow lifecycle): assigns the flow
/// id, enforces key/scopes, then wraps the response body so the flow is
/// recorded exactly once when the body completes or the client drops
/// it — streaming duration/tool-calls are therefore real, and the
/// record holds metadata only (never body/prompt/key/cookie).
async fn auth_guard(
    State(state): State<ServerState>,
    mut request: Request,
    next: Next,
) -> Response {
    let started = std::time::Instant::now();
    let method = request.method().to_string();
    let path = request.uri().path().to_string();
    let request_id = request
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            v.chars()
                .filter(|c| c.is_ascii_alphanumeric() || "-_".contains(*c))
                .take(64)
                .collect::<String>()
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    let content_length = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let meta: SharedFlowMeta = Arc::new(std::sync::Mutex::new(FlowMeta {
        request_bytes: content_length,
        ..FlowMeta::default()
    }));
    request.extensions_mut().insert(FlowCtx {
        id: request_id.clone(),
        meta: meta.clone(),
    });
    state.proxy.flow_started();
    let response = match &state.admin_key_hash {
        None => next.run(request).await,
        Some(hash) if authorized(request.headers(), hash) => match required_scope(&path) {
            Some(scope) if !scope_satisfied(&state.admin_scopes, scope) => (
                StatusCode::FORBIDDEN,
                Json(json!({"error": {"message": "scope not granted", "type": "invalid_request_error"}})),
            )
                .into_response(),
            _ => next.run(request).await,
        },
        Some(_) => unauthorized(&path),
    };
    let (mut parts, body) = response.into_parts();
    if let Ok(value) = header::HeaderValue::from_str(&request_id) {
        parts.headers.insert("x-request-id", value.clone());
        parts.headers.insert("x-flow-id", value);
    }
    let guard = FlowGuard {
        proxy: state.proxy.clone(),
        flow_id: request_id,
        method,
        path,
        status: parts.status.as_u16(),
        started,
        meta,
        response_bytes: 0,
        recorded: false,
    };
    let counted = stream::unfold(
        (body.into_data_stream(), guard),
        |(mut inner, mut guard)| async move {
            match inner.next().await {
                Some(Ok(bytes)) => {
                    guard.response_bytes += bytes.len() as u64;
                    Some((Ok::<Bytes, std::io::Error>(bytes), (inner, guard)))
                }
                Some(Err(e)) => Some((Err(std::io::Error::other(e.to_string())), (inner, guard))),
                None => {
                    guard.record();
                    None
                }
            }
        },
    );
    Response::from_parts(parts, Body::from_stream(counted))
}

/// Records the flow once, on body completion or drop (disconnect).
struct FlowGuard {
    proxy: Arc<ProxyState>,
    flow_id: String,
    method: String,
    path: String,
    status: u16,
    started: std::time::Instant,
    meta: SharedFlowMeta,
    response_bytes: u64,
    recorded: bool,
}

impl FlowGuard {
    fn record(&mut self) {
        if self.recorded {
            return;
        }
        self.recorded = true;
        let (model, tool_calls, request_bytes, stream_flag) = match self.meta.lock() {
            Ok(m) => (m.model.clone(), m.tool_calls, m.request_bytes, m.stream),
            Err(_) => (None, 0, None, None),
        };
        let error = classify_error(self.status).map(str::to_string);
        let duration_ms = self.started.elapsed().as_millis() as u64;
        eprintln!(
            "bridge http request_id={} method={} path={} status={} duration_ms={} error={}",
            self.flow_id,
            self.method,
            self.path,
            self.status,
            duration_ms,
            error.as_deref().unwrap_or("-"),
        );
        self.proxy.record_flow(FlowRecord {
            ts_unix_ms: now_unix_ms(),
            flow_id: self.flow_id.clone(),
            method: self.method.clone(),
            path: self.path.clone(),
            status: self.status,
            duration_ms,
            request_bytes,
            response_bytes: self.response_bytes,
            model,
            tool_calls,
            stream: stream_flag,
            error,
        });
    }
}

impl Drop for FlowGuard {
    fn drop(&mut self) {
        self.record();
    }
}

// -- request translation ------------------------------------------------------

fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().map(|f| f != 0.0).unwrap_or(false),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn optional_string(body: &Value, key: &str) -> Option<String> {
    body.get(key)
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn tools_of(body: &Value) -> Option<Vec<Value>> {
    body.get("tools").and_then(Value::as_array).cloned()
}

/// Translate an OpenAI request body. `stream` defaults to true.
pub fn build_chat_request(body: &Value) -> ChatRequest {
    ChatRequest {
        messages: body
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default(),
        model: optional_string(body, "model"),
        stream: body.get("stream").map(truthy).unwrap_or(true),
        tools: tools_of(body),
        engine: optional_string(body, "engine"),
        workspace: optional_string(body, "workspace"),
        ..ChatRequest::default()
    }
}

/// Translate an Anthropic Messages body. `system` (string or text blocks)
/// becomes leading system message(s); `stream` defaults to false.
pub fn build_anthropic_request(body: &Value) -> ChatRequest {
    let mut messages: Vec<Value> = Vec::new();
    match body.get("system") {
        Some(Value::String(system)) if !system.is_empty() => {
            messages.push(json!({"role": "system", "content": system}));
        }
        Some(Value::Array(blocks)) => {
            for block in blocks {
                if block.get("type").and_then(Value::as_str) == Some("text") {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            messages.push(json!({"role": "system", "content": text}));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    if let Some(rest) = body.get("messages").and_then(Value::as_array) {
        messages.extend(rest.iter().cloned());
    }
    ChatRequest {
        messages,
        model: optional_string(body, "model"),
        stream: body.get("stream").map(truthy).unwrap_or(false),
        tools: tools_of(body),
        engine: optional_string(body, "engine"),
        workspace: optional_string(body, "workspace"),
        ..ChatRequest::default()
    }
}

// -- helpers ------------------------------------------------------------------

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn completion_id() -> String {
    format!(
        "chatcmpl-{}",
        &uuid::Uuid::new_v4().simple().to_string()[..24]
    )
}

fn message_id() -> String {
    format!("msg_{}", &uuid::Uuid::new_v4().simple().to_string()[..24])
}

fn sse_frame(payload: &Value) -> String {
    format!("data: {}\n\n", payload)
}

fn error_frame(message: &str) -> String {
    sse_frame(&json!({"error": {"message": message, "type": "server_error"}}))
}

fn openai_error(status: StatusCode, message: &str, kind: &str) -> Response {
    (
        status,
        Json(json!({"error": {"message": message, "type": kind}})),
    )
        .into_response()
}

fn openai_error_code(status: StatusCode, message: &str, kind: &str, code: &str) -> Response {
    (
        status,
        Json(json!({"error": {"message": message, "type": kind, "code": code}})),
    )
        .into_response()
}

fn anthropic_error(status: StatusCode, message: &str, kind: &str) -> Response {
    (
        status,
        Json(json!({"type": "error", "error": {"type": kind, "message": message}})),
    )
        .into_response()
}

fn status_of(code: u16) -> StatusCode {
    StatusCode::from_u16(code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

fn parse_body(bytes: &Bytes) -> Result<Value, &'static str> {
    let body: Value = serde_json::from_slice(bytes).map_err(|_| "invalid JSON body")?;
    if !body.is_object() {
        return Err("body must be an object");
    }
    Ok(body)
}

fn sse_response(frames: impl futures::Stream<Item = String> + Send + 'static) -> Response {
    let body = Body::from_stream(frames.map(|f| Ok::<Bytes, Infallible>(Bytes::from(f))));
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(body)
        .expect("static SSE headers are valid")
}

async fn models() -> Json<Value> {
    let created = now_secs();
    Json(json!({
        "object": "list",
        "data": [{"id": DEFAULT_MODEL, "object": "model", "created": created, "owned_by": "muse-cli-bridge"}],
    }))
}

// -- proxy: health, flows, replay, brain gate --------------------------------

type BrainPermit = tokio::sync::OwnedSemaphorePermit;

fn busy_response(anthropic: bool) -> Response {
    let message = "brain busy: another request is in flight, retry shortly";
    let mut response = if anthropic {
        anthropic_error(StatusCode::TOO_MANY_REQUESTS, message, "rate_limit_error")
    } else {
        openai_error_code(
            StatusCode::TOO_MANY_REQUESTS,
            message,
            "rate_limit_error",
            "brain_busy",
        )
    };
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, header::HeaderValue::from_static("2"));
    response
}

fn timeout_response(anthropic: bool) -> Response {
    let message = "brain timeout: total request deadline exceeded";
    if anthropic {
        anthropic_error(StatusCode::GATEWAY_TIMEOUT, message, "timeout_error")
    } else {
        openai_error_code(
            StatusCode::GATEWAY_TIMEOUT,
            message,
            "server_error",
            "brain_timeout",
        )
    }
}

/// Brain concurrency gate (DeskDive sends one request at a time):
/// queue up to `queue_timeout`, then a clear 429 instead of piling
/// onto the dedicated session. The permit is held for the whole
/// response, including SSE streaming (moved into the stream state).
async fn acquire_brain(state: &ServerState, anthropic: bool) -> Result<BrainPermit, Response> {
    let gate = state.proxy.gate();
    let queue = state.proxy.options().queue_timeout;
    match tokio::time::timeout(queue, gate.acquire_owned()).await {
        Ok(Ok(permit)) => Ok(permit),
        _ => Err(busy_response(anthropic)),
    }
}

/// Gate + engine start under the total deadline.
async fn start_engine(
    state: &ServerState,
    req: ChatRequest,
    deadline: tokio::time::Instant,
    anthropic: bool,
) -> Result<(BrainPermit, ChunkStream), Response> {
    let permit = acquire_brain(state, anthropic).await?;
    match tokio::time::timeout_at(deadline, state.engine.stream(req)).await {
        Err(_) => Err(timeout_response(anthropic)),
        Ok(Err(e)) => Err(if anthropic {
            anthropic_error(status_of(e.status_code), e.safe_message(), "server_error")
        } else {
            openai_error(status_of(e.status_code), e.safe_message(), "server_error")
        }),
        Ok(Ok(chunks)) => Ok((permit, chunks)),
    }
}

struct Collected {
    text: String,
    tool_calls: Vec<Value>,
    usage: Option<Value>,
    error: Option<EngineError>,
    timed_out: bool,
}

async fn collect_chunks(
    mut chunks: ChunkStream,
    deadline: tokio::time::Instant,
    meta: &SharedFlowMeta,
) -> Collected {
    let mut parts = String::new();
    let mut final_text = String::new();
    let mut usage: Option<Value> = None;
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut error: Option<EngineError> = None;
    let mut timed_out = false;
    loop {
        match tokio::time::timeout_at(deadline, chunks.next()).await {
            Err(_) => {
                timed_out = true;
                break;
            }
            Ok(None) => break,
            Ok(Some(Err(e))) => {
                error = Some(e);
                break;
            }
            Ok(Some(Ok(chunk))) => match chunk.kind {
                ChunkKind::TextDelta => parts.push_str(&chunk.text),
                ChunkKind::Final => final_text = chunk.text,
                ChunkKind::Usage => usage = Some(chunk.data),
                ChunkKind::ToolCall => {
                    let items = match chunk.data {
                        Value::Array(items) => items,
                        other => vec![other],
                    };
                    if let Ok(mut m) = meta.lock() {
                        m.tool_calls += items.len();
                    }
                    tool_calls.extend(items);
                }
                ChunkKind::Error => error = Some(EngineError::internal()),
                ChunkKind::Activity => {}
            },
        }
    }
    Collected {
        text: if parts.is_empty() { final_text } else { parts },
        tool_calls,
        usage,
        error,
        timed_out,
    }
}

fn openai_payload(model: &str, collected: Collected) -> Value {
    let mut message = json!({"role": "assistant", "content": collected.text});
    let mut finish = "stop";
    if !collected.tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(collected.tool_calls);
        finish = "tool_calls";
    }
    let mut payload = json!({
        "id": completion_id(),
        "object": "chat.completion",
        "created": now_secs(),
        "model": model,
        "choices": [{"index": 0, "message": message, "finish_reason": finish}],
    });
    if let Some(usage) = collected.usage {
        payload["usage"] = usage;
    }
    payload
}

fn note_flow(meta: &SharedFlowMeta, model: &str, stream: bool, request_bytes: usize) {
    if let Ok(mut m) = meta.lock() {
        m.model = Some(model.to_string());
        m.stream = Some(stream);
        m.request_bytes = Some(request_bytes as u64);
    }
}

/// `GET /health` + `GET /v1/health`: uptime, totals, latency avg/p95,
/// last classified error, dedicated-session indicator (configured +
/// persisted, never the id), engine health and proxy options. Auth:
/// `health` scope, or `models` for existing brain keys. The health
/// flow itself is recorded after its body completes, so totals lag
/// by the in-flight health request.
async fn health(State(state): State<ServerState>) -> Response {
    let engine_health =
        tokio::time::timeout(std::time::Duration::from_secs(2), state.engine.health()).await;
    let (engine_status, status_code) = match &engine_health {
        Ok(h) => (
            h.status.as_str(),
            match h.status {
                crate::types::HealthStatus::Ok | crate::types::HealthStatus::Degraded => {
                    StatusCode::OK
                }
                _ => StatusCode::SERVICE_UNAVAILABLE,
            },
        ),
        Err(_) => ("timeout", StatusCode::SERVICE_UNAVAILABLE),
    };
    let options = state.proxy.options();
    (
        status_code,
        Json(json!({
            "status": if status_code == StatusCode::OK { "ok" } else { "unavailable" },
            "engine": {"name": state.engine.name(), "status": engine_status},
            "dedicated_session": dedicated_session_status(),
            "proxy": {
                "debug": options.debug,
                "max_concurrent": options.max_concurrent,
                "timeout_secs": options.timeout.as_secs(),
                "queue_timeout_secs": options.queue_timeout.as_secs(),
                "flow_log": options.flow_log_path.is_some(),
                "replay_capture": options.replay_dir.is_some(),
            },
            "metrics": state.proxy.metrics_json(),
        })),
    )
        .into_response()
}

/// `GET /v1/proxy/flows?limit=N`: recent redacted flows, newest first
/// (mitmproxy flow list, metadata only). Scope: `models`.
async fn list_flows(
    State(state): State<ServerState>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> Json<Value> {
    let limit = params
        .get("limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(20)
        .clamp(1, 100);
    Json(json!({"flows": state.proxy.recent_flows(limit)}))
}

/// `POST /v1/proxy/replay/{flow_id}`: mitmproxy client replay, but
/// only for flows captured under explicit debug
/// (`MUSE_BRIDGE_PROXY_DEBUG=1`); otherwise a clear 409. Replays are
/// forced non-streaming, pass the same brain gate + deadline, and are
/// themselves recorded as redacted flows. Scope: `chat`.
async fn replay_flow(
    State(state): State<ServerState>,
    Extension(ctx): Extension<FlowCtx>,
    Path(flow_id): Path<String>,
) -> Response {
    let Some(capture) = state.proxy.load_replay(&flow_id) else {
        return openai_error_code(
            StatusCode::CONFLICT,
            "replay capture not available: enable MUSE_BRIDGE_PROXY_DEBUG=1 and re-send the original request first",
            "invalid_request_error",
            "replay_unavailable",
        );
    };
    let anthropic = capture.path == "/v1/messages";
    let mut req = if anthropic {
        build_anthropic_request(&capture.body)
    } else {
        build_chat_request(&capture.body)
    };
    req.stream = false;
    let model = req
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    note_flow(&ctx.meta, &model, false, 0);
    let deadline = tokio::time::Instant::now() + state.proxy.options().timeout;
    let (_permit, chunks) = match start_engine(&state, req, deadline, anthropic).await {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    let collected = collect_chunks(chunks, deadline, &ctx.meta).await;
    if collected.timed_out {
        return timeout_response(anthropic);
    }
    if let Some(e) = collected.error {
        return if anthropic {
            anthropic_error(status_of(e.status_code), e.safe_message(), "server_error")
        } else {
            openai_error(status_of(e.status_code), e.safe_message(), "server_error")
        };
    }
    let mut response = if anthropic {
        Json(anthropic_payload(&model, collected)).into_response()
    } else {
        Json(openai_payload(&model, collected)).into_response()
    };
    if let Ok(value) = header::HeaderValue::from_str(&flow_id) {
        response.headers_mut().insert("x-replay-of", value);
    }
    response
}

// -- OpenAI -------------------------------------------------------------------

struct OpenAiSse {
    chunks: ChunkStream,
    _permit: Option<BrainPermit>,
    deadline: tokio::time::Instant,
    meta: SharedFlowMeta,
    id: String,
    created: u64,
    model: String,
    next_index: i64,
    saw_tool_call: bool,
    queue: VecDeque<String>,
    done: bool,
}

impl OpenAiSse {
    fn chunk_frame(&self, delta: Value, finish: Option<&str>) -> String {
        sse_frame(&json!({
            "id": self.id,
            "object": "chat.completion.chunk",
            "created": self.created,
            "model": self.model,
            "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
        }))
    }
}

fn openai_sse(
    chunks: ChunkStream,
    model: String,
    permit: BrainPermit,
    deadline: tokio::time::Instant,
    meta: SharedFlowMeta,
) -> impl futures::Stream<Item = String> + Send {
    let state = OpenAiSse {
        chunks,
        _permit: Some(permit),
        deadline,
        meta,
        id: completion_id(),
        created: now_secs(),
        model,
        next_index: 0,
        saw_tool_call: false,
        queue: VecDeque::new(),
        done: false,
    };
    stream::unfold(state, |mut st| async move {
        loop {
            if let Some(frame) = st.queue.pop_front() {
                return Some((frame, st));
            }
            if st.done {
                return None;
            }
            match tokio::time::timeout_at(st.deadline, st.chunks.next()).await {
                Err(_) => {
                    st.done = true;
                    return Some((
                        error_frame("brain timeout: total request deadline exceeded"),
                        st,
                    ));
                }
                Ok(None) => {
                    st.done = true;
                    return Some(("data: [DONE]\n\n".to_string(), st));
                }
                Ok(Some(Err(e))) => {
                    st.done = true;
                    return Some((error_frame(e.safe_message()), st));
                }
                Ok(Some(Ok(chunk))) => match chunk.kind {
                    ChunkKind::TextDelta => {
                        let frame = st.chunk_frame(json!({"content": chunk.text}), None);
                        return Some((frame, st));
                    }
                    ChunkKind::ToolCall => {
                        st.saw_tool_call = true;
                        let raw: Vec<Value> = match chunk.data {
                            Value::Array(items) => items,
                            other => vec![other],
                        };
                        if let Ok(mut m) = st.meta.lock() {
                            m.tool_calls += raw.len();
                        }
                        let mut calls = Vec::new();
                        for item in raw {
                            let supplied = item.get("index").and_then(Value::as_i64);
                            let index = supplied.unwrap_or(st.next_index);
                            let mut call: Map<String, Value> = match item {
                                Value::Object(map) => map,
                                _ => Map::new(),
                            };
                            call.insert("index".into(), json!(index));
                            call.insert("type".into(), json!("function"));
                            calls.push(Value::Object(call));
                            st.next_index = index + 1;
                        }
                        let frame = st.chunk_frame(json!({"tool_calls": calls}), None);
                        return Some((frame, st));
                    }
                    ChunkKind::Usage => {
                        let frame = sse_frame(&json!({
                            "id": st.id,
                            "object": "chat.completion.chunk",
                            "created": st.created,
                            "model": st.model,
                            "choices": [],
                            "usage": chunk.data,
                        }));
                        return Some((frame, st));
                    }
                    ChunkKind::Final => {
                        let finish = if st.saw_tool_call {
                            "tool_calls"
                        } else {
                            "stop"
                        };
                        let frame = st.chunk_frame(json!({}), Some(finish));
                        return Some((frame, st));
                    }
                    ChunkKind::Error => {
                        return Some((error_frame(GENERIC_ERROR), st));
                    }
                    ChunkKind::Activity => continue,
                },
            }
        }
    })
}

async fn chat_completions(
    State(state): State<ServerState>,
    Extension(ctx): Extension<FlowCtx>,
    bytes: Bytes,
) -> Response {
    let deadline = tokio::time::Instant::now() + state.proxy.options().timeout;
    let body = match parse_body(&bytes) {
        Ok(b) => b,
        Err(msg) => return openai_error(StatusCode::BAD_REQUEST, msg, "invalid_request_error"),
    };
    let req = build_chat_request(&body);
    let model = req
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    let stream_requested = req.stream;
    note_flow(&ctx.meta, &model, stream_requested, bytes.len());
    state
        .proxy
        .capture_replay(&ctx.id, "POST", "/v1/chat/completions", &body);
    let (permit, chunks) = match start_engine(&state, req, deadline, false).await {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    if stream_requested {
        return sse_response(openai_sse(
            chunks,
            model,
            permit,
            deadline,
            ctx.meta.clone(),
        ));
    }
    let collected = collect_chunks(chunks, deadline, &ctx.meta).await;
    drop(permit);
    if collected.timed_out {
        return timeout_response(false);
    }
    if let Some(e) = collected.error {
        return openai_error(status_of(e.status_code), e.safe_message(), "server_error");
    }
    Json(openai_payload(&model, collected)).into_response()
}

// -- Anthropic ----------------------------------------------------------------

fn tool_fields(call: &Value) -> (String, String, String) {
    let function = call.get("function").filter(|f| f.is_object());
    let call_id = call
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let name = function
        .and_then(|f| f.get("name"))
        .or_else(|| call.get("name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let arguments = function
        .and_then(|f| f.get("arguments"))
        .or_else(|| call.get("input"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let partial_json = match arguments {
        Value::String(s) => s,
        other => other.to_string(),
    };
    (call_id, name, partial_json)
}

struct AnthropicSse {
    chunks: ChunkStream,
    _permit: Option<BrainPermit>,
    deadline: tokio::time::Instant,
    meta: SharedFlowMeta,
    model: String,
    started: bool,
    output_tokens: Value,
    next_index: u64,
    text_index: Option<u64>,
    saw_tool_call: bool,
    closed: bool,
    queue: VecDeque<String>,
    done: bool,
}

impl AnthropicSse {
    fn closing_frames(&mut self) {
        if let Some(index) = self.text_index.take() {
            self.queue.push_back(sse_frame(
                &json!({"type": "content_block_stop", "index": index}),
            ));
        }
        let stop_reason = if self.saw_tool_call {
            "tool_use"
        } else {
            "end_turn"
        };
        self.queue.push_back(sse_frame(&json!({
            "type": "message_delta",
            "delta": {"stop_reason": stop_reason, "stop_sequence": null},
            "usage": {"output_tokens": self.output_tokens},
        })));
        self.queue
            .push_back(sse_frame(&json!({"type": "message_stop"})));
        self.closed = true;
    }
}

fn anthropic_sse(
    chunks: ChunkStream,
    model: String,
    permit: BrainPermit,
    deadline: tokio::time::Instant,
    meta: SharedFlowMeta,
) -> impl futures::Stream<Item = String> + Send {
    let state = AnthropicSse {
        chunks,
        _permit: Some(permit),
        deadline,
        meta,
        model,
        started: false,
        output_tokens: json!(0),
        next_index: 0,
        text_index: None,
        saw_tool_call: false,
        closed: false,
        queue: VecDeque::new(),
        done: false,
    };
    stream::unfold(state, |mut st| async move {
        loop {
            if let Some(frame) = st.queue.pop_front() {
                return Some((frame, st));
            }
            if st.done {
                return None;
            }
            if !st.started {
                st.started = true;
                let frame = sse_frame(&json!({
                    "type": "message_start",
                    "message": {
                        "id": message_id(),
                        "type": "message",
                        "role": "assistant",
                        "model": st.model,
                        "content": [],
                        "stop_reason": null,
                        "stop_sequence": null,
                        "usage": {"input_tokens": 0, "output_tokens": 0},
                    },
                }));
                return Some((frame, st));
            }
            match tokio::time::timeout_at(st.deadline, st.chunks.next()).await {
                Err(_) => {
                    st.done = true;
                    return Some((
                        sse_frame(&json!({
                            "type": "error",
                            "error": {"type": "timeout_error", "message": "brain timeout: total request deadline exceeded"},
                        })),
                        st,
                    ));
                }
                Ok(None) => {
                    if !st.closed {
                        st.closing_frames();
                        continue;
                    }
                    return None;
                }
                Ok(Some(Err(e))) => {
                    st.done = true;
                    return Some((error_frame(e.safe_message()), st));
                }
                Ok(Some(Ok(chunk))) => match chunk.kind {
                    ChunkKind::TextDelta => {
                        if st.text_index.is_none() {
                            let index = st.next_index;
                            st.next_index += 1;
                            st.text_index = Some(index);
                            st.queue.push_back(sse_frame(&json!({
                                "type": "content_block_start",
                                "index": index,
                                "content_block": {"type": "text", "text": ""},
                            })));
                        }
                        let index = st.text_index.unwrap();
                        st.queue.push_back(sse_frame(&json!({
                            "type": "content_block_delta",
                            "index": index,
                            "delta": {"type": "text_delta", "text": chunk.text},
                        })));
                    }
                    ChunkKind::ToolCall => {
                        st.saw_tool_call = true;
                        if let Some(index) = st.text_index.take() {
                            st.queue.push_back(sse_frame(
                                &json!({"type": "content_block_stop", "index": index}),
                            ));
                        }
                        let raw: Vec<Value> = match chunk.data {
                            Value::Array(items) => items,
                            other => vec![other],
                        };
                        if let Ok(mut m) = st.meta.lock() {
                            m.tool_calls += raw.len();
                        }
                        for call in &raw {
                            let (call_id, name, partial_json) = tool_fields(call);
                            let index = st.next_index;
                            st.next_index += 1;
                            st.queue.push_back(sse_frame(&json!({
                                "type": "content_block_start",
                                "index": index,
                                "content_block": {"type": "tool_use", "id": call_id, "name": name, "input": {}},
                            })));
                            st.queue.push_back(sse_frame(&json!({
                                "type": "content_block_delta",
                                "index": index,
                                "delta": {"type": "input_json_delta", "partial_json": partial_json},
                            })));
                            st.queue.push_back(sse_frame(
                                &json!({"type": "content_block_stop", "index": index}),
                            ));
                        }
                    }
                    ChunkKind::Usage => {
                        if let Some(tokens) = chunk
                            .data
                            .get("output_tokens")
                            .or_else(|| chunk.data.get("completion_tokens"))
                        {
                            st.output_tokens = tokens.clone();
                        }
                    }
                    ChunkKind::Error => {
                        st.queue.push_back(sse_frame(&json!({
                            "type": "error",
                            "error": {"type": "server_error", "message": GENERIC_ERROR},
                        })));
                    }
                    ChunkKind::Final => {
                        if !st.closed {
                            st.closing_frames();
                        }
                    }
                    ChunkKind::Activity => {}
                },
            }
        }
    })
}

fn anthropic_usage(usage: Option<&Value>) -> Value {
    let get = |keys: &[&str]| -> Value {
        usage
            .and_then(|u| keys.iter().find_map(|k| u.get(k)))
            .cloned()
            .unwrap_or_else(|| json!(0))
    };
    json!({
        "input_tokens": get(&["input_tokens", "prompt_tokens"]),
        "output_tokens": get(&["output_tokens", "completion_tokens"]),
    })
}

fn anthropic_payload(model: &str, collected: Collected) -> Value {
    let mut content_blocks: Vec<Value> = Vec::new();
    for call in &collected.tool_calls {
        if !call.is_object() {
            continue;
        }
        let function = call.get("function").filter(|f| f.is_object());
        let name = function
            .and_then(|f| f.get("name"))
            .or_else(|| call.get("name"))
            .cloned()
            .unwrap_or_else(|| json!(""));
        let input = function
            .and_then(|f| f.get("arguments"))
            .or_else(|| call.get("input"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        content_blocks.push(json!({
            "type": "tool_use",
            "id": call.get("id").cloned().unwrap_or_else(|| json!("")),
            "name": name,
            "input": input,
        }));
    }
    let mut content: Vec<Value> = Vec::new();
    if !collected.text.is_empty() {
        content.push(json!({"type": "text", "text": collected.text}));
    }
    let stop_reason = if content_blocks.is_empty() {
        "end_turn"
    } else {
        "tool_use"
    };
    content.extend(content_blocks);
    json!({
        "id": message_id(),
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": content,
        "stop_reason": stop_reason,
        "stop_sequence": null,
        "usage": anthropic_usage(collected.usage.as_ref()),
    })
}

async fn messages(
    State(state): State<ServerState>,
    Extension(ctx): Extension<FlowCtx>,
    _uri: Uri,
    bytes: Bytes,
) -> Response {
    let deadline = tokio::time::Instant::now() + state.proxy.options().timeout;
    let body = match parse_body(&bytes) {
        Ok(b) => b,
        Err(msg) => return anthropic_error(StatusCode::BAD_REQUEST, msg, "invalid_request_error"),
    };
    let req = build_anthropic_request(&body);
    let model = req
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    let stream_requested = req.stream;
    note_flow(&ctx.meta, &model, stream_requested, bytes.len());
    state
        .proxy
        .capture_replay(&ctx.id, "POST", "/v1/messages", &body);
    let (permit, chunks) = match start_engine(&state, req, deadline, true).await {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    if stream_requested {
        return sse_response(anthropic_sse(
            chunks,
            model,
            permit,
            deadline,
            ctx.meta.clone(),
        ));
    }
    let collected = collect_chunks(chunks, deadline, &ctx.meta).await;
    drop(permit);
    if collected.timed_out {
        return timeout_response(true);
    }
    if let Some(e) = collected.error {
        return anthropic_error(status_of(e.status_code), e.safe_message(), "server_error");
    }
    Json(anthropic_payload(&model, collected)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Chunk, FakeEngine};
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    fn app(engine: FakeEngine) -> Router {
        router(ServerState::new(Arc::new(engine)))
    }

    async fn send(app: Router, req: HttpRequest<Body>) -> (StatusCode, HeaderMap, String) {
        let response = app.oneshot(req).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, String::from_utf8(bytes.to_vec()).unwrap())
    }

    fn post(path: &str, body: &str) -> HttpRequest<Body> {
        HttpRequest::builder()
            .method("POST")
            .uri(path)
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn models_route() {
        let req = HttpRequest::builder()
            .uri("/v1/models")
            .body(Body::empty())
            .unwrap();
        let (status, _, body) = send(app(FakeEngine::text("x")), req).await;
        assert_eq!(status, StatusCode::OK);
        let value: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(value["object"], "list");
        assert_eq!(value["data"][0]["id"], "muse");
        assert_eq!(value["data"][0]["owned_by"], "muse-cli-bridge");
    }

    #[tokio::test]
    async fn chat_buffered_and_streaming() {
        let body = r#"{"model":"muse","stream":false,"messages":[{"role":"user","content":"hi"}]}"#;
        let (status, _, text) = send(
            app(FakeEngine::text("hello")),
            post("/v1/chat/completions", body),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["object"], "chat.completion");
        assert_eq!(value["choices"][0]["message"]["content"], "hello");
        assert_eq!(value["choices"][0]["finish_reason"], "stop");

        let body = r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
        let (status, headers, text) = send(
            app(FakeEngine::text("hello")),
            post("/v1/chat/completions", body),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CONTENT_TYPE], "text/event-stream");
        assert!(text.contains("chat.completion.chunk"));
        assert!(text.contains("\"content\":\"hello\""));
        assert!(text.trim_end().ends_with("data: [DONE]"));
    }

    #[tokio::test]
    async fn messages_buffered_and_streaming_event_order() {
        let body = r#"{"model":"muse","messages":[{"role":"user","content":"hi"}]}"#;
        let (status, _, text) =
            send(app(FakeEngine::text("hello")), post("/v1/messages", body)).await;
        assert_eq!(status, StatusCode::OK);
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["type"], "message");
        assert_eq!(
            value["content"][0],
            json!({"type": "text", "text": "hello"})
        );
        assert_eq!(value["stop_reason"], "end_turn");
        assert_eq!(
            value["usage"],
            json!({"input_tokens": 0, "output_tokens": 0})
        );

        let body = r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
        let (_, _, text) = send(app(FakeEngine::text("hello")), post("/v1/messages", body)).await;
        let order: Vec<usize> = [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop",
        ]
        .iter()
        .map(|needle| {
            text.find(needle)
                .unwrap_or_else(|| panic!("missing {needle}: {text}"))
        })
        .collect();
        assert!(order.windows(2).all(|w| w[0] < w[1]), "{text}");
    }

    #[tokio::test]
    async fn tool_call_chunks_both_surfaces() {
        let engine = FakeEngine::new(vec![
            Chunk::tool_call(
                json!([{"id": "call_1", "function": {"name": "f", "arguments": "{}"}}]),
            ),
            Chunk::final_text(""),
        ]);
        let body = r#"{"stream":false,"messages":[]}"#;
        let (_, _, text) = send(app(engine.clone()), post("/v1/chat/completions", body)).await;
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["choices"][0]["finish_reason"], "tool_calls");
        let (_, _, text) = send(app(engine), post("/v1/messages", body)).await;
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["stop_reason"], "tool_use");
        assert_eq!(value["content"][0]["type"], "tool_use");
        assert_eq!(value["content"][0]["name"], "f");
    }

    #[tokio::test]
    async fn auth_guards_every_route_with_fixed_401() {
        let state = ServerState::with_admin_key(
            Arc::new(FakeEngine::text("ok")),
            Some("test-key".to_string()),
        );
        assert!(state.auth_enabled());
        // No credentials: OpenAI shape on models, Anthropic shape on messages.
        let req = HttpRequest::builder()
            .uri("/v1/models")
            .body(Body::empty())
            .unwrap();
        let (status, _, text) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({"error": {"message": "authentication required", "type": "invalid_request_error"}})
        );
        let (status, _, text) = send(router(state.clone()), post("/v1/messages", "{}")).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({"type": "error", "error": {"type": "authentication_error", "message": "authentication required"}})
        );
        // Unknown routes are guarded too.
        let req = HttpRequest::builder()
            .uri("/nope")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Bearer works.
        let req = HttpRequest::builder()
            .uri("/v1/models")
            .header("authorization", "Bearer test-key")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::OK);
        // Bad bearer cannot veto a good x-api-key.
        let req = HttpRequest::builder()
            .uri("/v1/models")
            .header("authorization", "Bearer wrong")
            .header("x-api-key", "test-key")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(router(state), req).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn invalid_bodies_and_engine_errors_are_fixed() {
        let (status, _, text) = send(
            app(FakeEngine::text("x")),
            post("/v1/chat/completions", "not json"),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(text.contains("invalid JSON body"));
        let (status, _, text) = send(app(FakeEngine::text("x")), post("/v1/messages", "[]")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(text.contains("body must be an object"));
        let body = r#"{"stream":false,"messages":[]}"#;
        let (status, _, text) = send(
            app(FakeEngine::failing(503)),
            post("/v1/chat/completions", body),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert!(text.contains("engine unavailable: authentication required"));
        let (status, _, text) =
            send(app(FakeEngine::failing(502)), post("/v1/messages", "{}")).await;
        assert_eq!(status.as_u16(), 502);
        assert!(text.contains("all engines failed"));
    }

    #[test]
    fn request_translation_defaults_and_system() {
        assert!(build_chat_request(&json!({})).stream);
        assert!(!build_anthropic_request(&json!({})).stream);
        let req = build_anthropic_request(&json!({
            "system": [{"type": "text", "text": "be terse"}],
            "messages": [{"role": "user", "content": "hi"}],
        }));
        assert_eq!(
            req.messages[0],
            json!({"role": "system", "content": "be terse"})
        );
        assert_eq!(req.messages.len(), 2);
        assert_eq!(default_addr().to_string(), "127.0.0.1:8765");
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"", b""));
        assert!(!ct_eq(b"abc", b"abcd"));
    }
    fn sse_frames(text: &str) -> Vec<Value> {
        text.lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .filter(|payload| *payload != "[DONE]")
            .map(|payload| serde_json::from_str(payload).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn golden_ids_and_sse_frame_shapes() {
        let body = r#"{"stream":false,"messages":[{"role":"user","content":"hi"}]}"#;
        let (_, _, text) = send(
            app(FakeEngine::text("hello")),
            post("/v1/chat/completions", body),
        )
        .await;
        let value: Value = serde_json::from_str(&text).unwrap();
        let id = value["id"].as_str().unwrap();
        assert!(id.starts_with("chatcmpl-") && id.len() == 9 + 24, "{id}");
        assert_eq!(value["model"], "muse", "default model");
        assert_eq!(
            value["choices"][0]["message"],
            json!({"role": "assistant", "content": "hello"})
        );
        let body = r#"{"stream":true,"messages":[]}"#;
        let (_, headers, text) = send(
            app(FakeEngine::text("hello")),
            post("/v1/chat/completions", body),
        )
        .await;
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        let frames = sse_frames(&text);
        assert_eq!(frames.len(), 2, "{text}");
        assert_eq!(frames[0]["object"], "chat.completion.chunk");
        assert_eq!(
            frames[0]["choices"][0]["delta"],
            json!({"content": "hello"})
        );
        assert_eq!(frames[0]["choices"][0]["finish_reason"], Value::Null);
        assert_eq!(frames[1]["id"], frames[0]["id"]);
        assert_eq!(frames[1]["choices"][0]["finish_reason"], "stop");
        assert!(text.trim_end().ends_with("data: [DONE]"));
        let (_, _, text) = send(app(FakeEngine::text("hello")), post("/v1/messages", "{}")).await;
        let value: Value = serde_json::from_str(&text).unwrap();
        let id = value["id"].as_str().unwrap();
        assert!(id.starts_with("msg_") && id.len() == 4 + 24, "{id}");
        let body = r#"{"stream":true,"messages":[]}"#;
        let (_, _, text) = send(app(FakeEngine::text("hello")), post("/v1/messages", body)).await;
        let frames = sse_frames(&text);
        let types: Vec<_> = frames.iter().map(|f| f["type"].as_str().unwrap()).collect();
        assert_eq!(
            types,
            vec![
                "message_start",
                "content_block_start",
                "content_block_delta",
                "content_block_stop",
                "message_delta",
                "message_stop"
            ]
        );
        assert!(frames[0]["message"]["id"]
            .as_str()
            .unwrap()
            .starts_with("msg_"));
        assert_eq!(
            frames[2]["delta"],
            json!({"type": "text_delta", "text": "hello"})
        );
        assert_eq!(frames[4]["delta"]["stop_reason"], "end_turn");
        let req = HttpRequest::builder()
            .uri("/v1/models")
            .body(Body::empty())
            .unwrap();
        let (_, _, text) = send(app(FakeEngine::text("x")), req).await;
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["data"].as_array().unwrap().len(), 1);
        assert_eq!(value["data"][0]["object"], "model");
        assert!(value["data"][0]["created"].as_u64().unwrap() > 0);
    }

    #[tokio::test]
    async fn auth_matrix_bearer_and_x_api_key_independent() {
        let state = ServerState::with_admin_key(
            Arc::new(FakeEngine::text("ok")),
            Some("test-key".to_string()),
        );
        let cases: Vec<(Vec<(&str, &str)>, StatusCode)> = vec![
            (vec![], StatusCode::UNAUTHORIZED),
            (vec![("authorization", "Bearer test-key")], StatusCode::OK),
            (vec![("authorization", "bearer test-key")], StatusCode::OK),
            (vec![("x-api-key", "test-key")], StatusCode::OK),
            (
                vec![("authorization", "Bearer wrong"), ("x-api-key", "test-key")],
                StatusCode::OK,
            ),
            (
                vec![("authorization", "Bearer test-key"), ("x-api-key", "wrong")],
                StatusCode::OK,
            ),
            (
                vec![("authorization", "Bearer wrong"), ("x-api-key", "wrong")],
                StatusCode::UNAUTHORIZED,
            ),
            (
                vec![("authorization", "Basic test-key")],
                StatusCode::UNAUTHORIZED,
            ),
            (vec![("authorization", "Bearer")], StatusCode::UNAUTHORIZED),
            (vec![("x-api-key", "")], StatusCode::UNAUTHORIZED),
        ];
        for (headers, expected) in cases {
            let mut builder = HttpRequest::builder().uri("/v1/models");
            for (name, value) in &headers {
                builder = builder.header(*name, *value);
            }
            let (status, _, text) =
                send(router(state.clone()), builder.body(Body::empty()).unwrap()).await;
            assert_eq!(status, expected, "{headers:?}");
            assert!(!text.contains("test-key"), "key never echoed");
        }
        // Scoped key: models-only key is refused on chat routes (403),
        // and the stored credential is a hash, never the plaintext.
        let scoped = ServerState::with_admin_key_scopes(
            Arc::new(FakeEngine::text("ok")),
            Some("test-key".to_string()),
            Some("models"),
        );
        assert_eq!(scoped.admin_key_hash, Some(hash_key("test-key")));
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer test-key")
            .body(Body::from("{}"))
            .unwrap();
        let (status, _, _) = send(router(scoped), req).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let open =
            ServerState::with_admin_key(Arc::new(FakeEngine::text("ok")), Some(String::new()));
        assert!(!open.auth_enabled());
        let req = HttpRequest::builder()
            .uri("/v1/models")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(router(open), req).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn fixed_error_bodies_both_surfaces_and_sse() {
        for (code, message) in [
            (503u16, "engine unavailable: authentication required"),
            (502, "all engines failed"),
            (500, "internal error"),
        ] {
            let body = r#"{"stream":false,"messages":[]}"#;
            let (status, _, text) = send(
                app(FakeEngine::failing(code)),
                post("/v1/chat/completions", body),
            )
            .await;
            assert_eq!(status.as_u16(), code);
            assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap(),
                json!({"error": {"message": message, "type": "server_error"}})
            );
            let (status, _, text) =
                send(app(FakeEngine::failing(code)), post("/v1/messages", "{}")).await;
            assert_eq!(status.as_u16(), code);
            assert_eq!(
                serde_json::from_str::<Value>(&text).unwrap(),
                json!({"type": "error", "error": {"type": "server_error", "message": message}})
            );
        }
        let engine = FakeEngine::new(vec![Chunk::text_delta("hi"), Chunk::error()]);
        let body = r#"{"stream":true,"messages":[]}"#;
        let (_, _, text) = send(app(engine), post("/v1/chat/completions", body)).await;
        assert!(
            text.contains(r#"{"error":{"message":"engine error","type":"server_error"}}"#),
            "{text}"
        );
        let req = HttpRequest::builder()
            .uri("/nope")
            .body(Body::empty())
            .unwrap();
        let (status, _, text) = send(app(FakeEngine::text("x")), req).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({"detail": "Not Found"})
        );
    }

    #[tokio::test]
    async fn loopback_bind_real_tcp_and_explicit_bind_honored() {
        assert!(default_addr().ip().is_loopback());
        assert_eq!(DEFAULT_BIND, "127.0.0.1:8765");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(addr.ip().is_loopback());
        let state = ServerState::new(Arc::new(FakeEngine::text("ok")));
        let server = tokio::spawn(async move { axum::serve(listener, router(state)).await });
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
        conn.write_all(b"GET /v1/models HTTP/1.0\r\nhost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut raw = String::new();
        conn.read_to_string(&mut raw).await.unwrap();
        assert!(raw.contains("200"), "{raw}");
        assert!(raw.contains("\"id\":\"muse\""), "{raw}");
        server.abort();
    }

    #[tokio::test]
    async fn disconnect_drops_engine_stream() {
        use std::sync::atomic::{AtomicBool, Ordering};
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        struct NeverEngine(Arc<AtomicBool>);
        #[async_trait::async_trait]
        impl crate::types::ChatEngine for NeverEngine {
            async fn stream(
                &self,
                _req: ChatRequest,
            ) -> Result<crate::types::ChunkStream, EngineError> {
                let flag = DropFlag(self.0.clone());
                Ok(Box::pin(futures::stream::poll_fn(move |_| {
                    let _ = &flag;
                    std::task::Poll::Pending
                })))
            }
        }
        let dropped = Arc::new(AtomicBool::new(false));
        let app = router(ServerState::new(Arc::new(NeverEngine(dropped.clone()))));
        let body = r#"{"stream":true,"messages":[]}"#;
        let response = app
            .oneshot(post("/v1/chat/completions", body))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!dropped.load(Ordering::SeqCst));
        drop(response);
        assert!(
            dropped.load(Ordering::SeqCst),
            "engine stream dropped on disconnect"
        );
    }

    #[test]
    fn request_translation_passthrough_fields() {
        let req = build_chat_request(
            &json!({"model": "m1", "engine": "noise", "workspace": "/tmp", "tools": [{"type": "function"}], "messages": [{"role": "user", "content": "hi"}]}),
        );
        assert_eq!(req.model.as_deref(), Some("m1"));
        assert_eq!(req.engine.as_deref(), Some("noise"));
        assert_eq!(req.workspace.as_deref(), Some("/tmp"));
        assert_eq!(req.tools.unwrap().len(), 1);
        assert!(req.stream, "OpenAI stream defaults true");
        let req = build_anthropic_request(
            &json!({"system": "be terse", "stream": true, "messages": [{"role": "user", "content": "hi"}]}),
        );
        assert_eq!(
            req.messages[0],
            json!({"role": "system", "content": "be terse"})
        );
        assert!(req.stream);
        assert!(
            !build_anthropic_request(&json!({})).stream,
            "Anthropic defaults false"
        );
    }

    #[tokio::test]
    async fn health_flows_and_metrics_redacted() {
        let engine = FakeEngine::new(vec![
            Chunk::tool_call(
                json!([{"id": "call_1", "function": {"name": "f", "arguments": "{}"}}]),
            ),
            Chunk::final_text(""),
        ]);
        let state = ServerState::with_admin_key_scopes(
            Arc::new(engine),
            Some("test-key".to_string()),
            Some("models,chat"),
        );
        // Unauthenticated health is a fixed OpenAI-shaped 401.
        let req = HttpRequest::builder()
            .uri("/health")
            .body(Body::empty())
            .unwrap();
        let (status, _, text) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert!(text.contains("invalid_request_error"));
        // A chat flow with a marker prompt that must never be recorded.
        let body = r#"{"model":"muse","stream":false,"messages":[{"role":"user","content":"SECRET-PROMPT-MARKER"}]}"#;
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("authorization", "Bearer test-key")
            .header("x-request-id", "flowtest1")
            .body(Body::from(body))
            .unwrap();
        let (status, headers, _) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["x-flow-id"], "flowtest1");
        // models scope may read health (existing serve.env scopes).
        let req = HttpRequest::builder()
            .uri("/v1/health")
            .header("authorization", "Bearer test-key")
            .body(Body::empty())
            .unwrap();
        let (status, _, text) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["status"], "ok");
        assert!(value["metrics"]["requests_total"].as_u64().unwrap() >= 2);
        assert_eq!(value["metrics"]["last_error"]["class"], "auth");
        assert!(value["dedicated_session"]["configured"].is_boolean());
        assert!(!text.contains("SECRET-PROMPT-MARKER"));
        assert!(!text.contains("test-key"));
        // Flow list: model + tool_calls recorded, prompt absent.
        let req = HttpRequest::builder()
            .uri("/v1/proxy/flows?limit=10")
            .header("authorization", "Bearer test-key")
            .body(Body::empty())
            .unwrap();
        let (status, _, text) = send(router(state), req).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!text.contains("SECRET-PROMPT-MARKER"), "{text}");
        let value: Value = serde_json::from_str(&text).unwrap();
        let flow = value["flows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["flow_id"] == "flowtest1")
            .expect("chat flow recorded")
            .clone();
        assert_eq!(flow["model"], "muse");
        assert_eq!(flow["tool_calls"], 1);
        assert_eq!(flow["status"], 200);
        assert!(flow["request_bytes"].as_u64().unwrap() > 0);
        assert!(flow["response_bytes"].as_u64().unwrap() > 0);
        assert_eq!(flow["error"], Value::Null);
    }

    struct PendingEngine;
    #[async_trait::async_trait]
    impl crate::types::ChatEngine for PendingEngine {
        async fn stream(
            &self,
            _req: ChatRequest,
        ) -> Result<crate::types::ChunkStream, EngineError> {
            Ok(Box::pin(futures::stream::poll_fn(|_| {
                std::task::Poll::Pending
            })))
        }
    }

    #[tokio::test]
    async fn brain_busy_429_and_total_timeout_504() {
        // Busy: first streaming request holds the single permit;
        // the concurrent one queues briefly then gets a clear 429.
        let state = ServerState::new(Arc::new(PendingEngine)).with_proxy_options(ProxyOptions {
            queue_timeout: std::time::Duration::from_millis(50),
            timeout: std::time::Duration::from_secs(30),
            ..ProxyOptions::default()
        });
        let app = router(state);
        let first = app
            .clone()
            .oneshot(post(
                "/v1/chat/completions",
                r#"{"stream":true,"messages":[]}"#,
            ))
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK);
        let (status, headers, text) = send(
            app,
            post("/v1/chat/completions", r#"{"stream":false,"messages":[]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
        assert_eq!(headers[header::RETRY_AFTER], "2");
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["error"]["code"], "brain_busy");
        assert_eq!(value["error"]["type"], "rate_limit_error");
        drop(first);
        // Timeout: buffered request past the total deadline -> 504.
        let state = ServerState::new(Arc::new(PendingEngine)).with_proxy_options(ProxyOptions {
            timeout: std::time::Duration::from_millis(50),
            ..ProxyOptions::default()
        });
        let (status, _, text) = send(
            router(state),
            post("/v1/chat/completions", r#"{"stream":false,"messages":[]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT, "{text}");
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["error"]["code"], "brain_timeout");
    }

    #[tokio::test]
    async fn replay_requires_debug_capture() {
        // Debug off: clear 409, nothing captured.
        let (status, _, text) = send(
            app(FakeEngine::text("hello")),
            post("/v1/proxy/replay/whatever1", "{}"),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{text}");
        assert!(text.contains("replay_unavailable"));
        // Debug on: capture then replay the same flow id.
        let dir = std::env::temp_dir().join(format!("bridge-http-replay-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let state = ServerState::new(Arc::new(FakeEngine::text("hello"))).with_proxy_options(
            ProxyOptions {
                debug: true,
                replay_dir: Some(dir.clone()),
                ..ProxyOptions::default()
            },
        );
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("x-request-id", "replayme1")
            .body(Body::from(
                r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#,
            ))
            .unwrap();
        let (status, _, _) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::OK);
        let (status, headers, text) =
            send(router(state), post("/v1/proxy/replay/replayme1", "{}")).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert_eq!(headers["x-replay-of"], "replayme1");
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["choices"][0]["message"]["content"], "hello");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
