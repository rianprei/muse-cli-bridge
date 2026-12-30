//! HTTP surface (parity: `server.py` + `adapters/openai.py` +
//! `adapters/anthropic.py`): `GET /v1/models` (+ `/{id}`),
//! `POST /v1/chat/completions`, `POST /v1/messages`, OpenAI media
//! (`POST /v1/images/generations|edits`, `POST|GET|DELETE /v1/videos`,
//! `GET /v1/media/{id}`; injected `MediaEngine`, in-memory store only,
//! plus `POST /v1/panel` best-of-N + judge and the `/v1/tasks` video
//! task API with terminal webhooks, see `panel.rs`),
//! outside the brain gate), loopback default
//! `127.0.0.1:8765`, optional `MUSE2API_ADMIN_KEY` auth on every route,
//! fixed secret-free error bodies, SSE streaming and buffered replies.
//! Bridge-anything: the admin key is stored only as a SHA-256 hash,
//! scoped per route class (`models` / `chat` / `health`).
//!
//! Per-client keys (see `client_keys.rs`, muse2api pattern): each
//! client key has its own scopes, an optional daily request limit
//! (UTC day, enforced at admission) and persisted usage. Client keys
//! never reach `/admin/*`; key management requires the admin key or
//! the local `keys` CLI. The surface is loopback-only: `serve_http`
//! refuses a non-loopback bind outright. Key material is never
//! logged; flows/audit carry only the key id.
//!
//! mitmproxy-inspired proxy layer (see `proxy.rs` + `docs/proxy.md`):
//! every request is a redacted flow (JSONL log + `GET /v1/proxy/flows`),
//! `GET /health` / `GET /v1/health` expose metrics, brain concurrency
//! is gated (queue with timeout, then a clear OpenAI-shaped 429), a
//! total deadline bounds each brain request (504), and debug-only
//! client replay lives at `POST /v1/proxy/replay/{flow_id}`.
//!
//! Gateway resilience layer (see `gateway.rs` + `PROXY.md`), inside the
//! proxy layer above: circuit breaker + bulkhead (a second concurrency
//! cap, 503) checked before the brain gate so an open breaker fails
//! fast instead of queueing, retry only on pre-accept 503 with budget
//! and backoff, first-byte/idle timeouts inside the total deadline,
//! SSE heartbeat, a turn-flow ring (`GET /v1/flows`, same flow id as
//! the HTTP flow) with synthetic server replay
//! (`POST /v1/flows/{id}/replay`), and `GET /healthz` + Prometheus
//! `GET /metrics`. Effective concurrency is the tighter of the brain
//! gate and the bulkhead; the effective total bound is the earlier of
//! the proxy deadline and the gateway total timeout.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::body::{Body, Bytes};
use axum::extract::{Extension, Path, Query, Request, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, patch, post};
use axum::Router;
use futures::stream;
use futures::StreamExt;
use serde_json::{json, Map, Value};

use crate::client_keys::{now_secs as key_now_secs, AdmitError, ClientKeyStore};
use crate::gateway::{backoff, now_secs as flow_now_secs, Flow, GateError, ProxyConfig, ProxyCore};
use crate::panel::{
    deliver_webhook, judge_messages, parse_judge, parse_panel_request, validate_webhook_url,
    PanelConfig, WEBHOOK_SECRET_ENV,
};
use crate::proxy::{
    classify_error, dedicated_session_status, now_unix_ms, FlowCtx, FlowMeta, FlowRecord,
    ProxyOptions, ProxyState, SharedFlowMeta,
};
use crate::spend_guard::{MediaSpendGuard, MediaSpendGuardConfig};
use crate::types::{
    ChatEngine, ChatRequest, ChunkKind, ChunkStream, EngineError, MediaAsset, MediaEngine,
    MediaKind, MediaReference, MediaRequest,
};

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
    /// Gateway resilience core: bulkhead, breaker, retry budget,
    /// turn flows. Distinct from `proxy` (HTTP flow log + brain gate).
    gateway: Arc<ProxyCore>,
    /// Optional media engine (images/videos). `None` = media creation
    /// routes answer 503 `media_unavailable`; reads still serve the
    /// (empty) in-memory stores below.
    media: Option<Arc<dyn MediaEngine>>,
    /// Bounded in-memory asset store backing `/v1/media/{id}` and video
    /// content. Nothing media-related is written to disk.
    media_store: MediaStore,
    video_tasks: VideoTasks,
    /// Caps simultaneous video generations at 2; excess tasks stay
    /// `queued` inside their spawn. Media never takes the brain gate.
    video_slots: Arc<tokio::sync::Semaphore>,
    /// Opt-in media spend guard (attempt cap + anti-repeat), checked
    /// immediately before generation. Disabled unless configured.
    media_guard: MediaSpendGuard,
    /// Per-client keys with daily limits + usage (hash-only store).
    client_keys: Arc<ClientKeyStore>,
    /// Best-of-N panel config; multi-account fan-out is OFF unless
    /// explicitly enabled (env or builder) AND accounts are injected.
    panel: PanelConfig,
    /// Optional extra accounts for the panel: (label, engine). Empty
    /// by default; the binary crate injects real per-account engines.
    panel_accounts: Vec<(String, Arc<dyn ChatEngine>)>,
    /// Optional webhook HMAC secret, memory only, never logged/echoed.
    webhook_secret: Option<std::sync::Arc<str>>,
}

/// Who admitted a request. Carried in extensions; handlers use it to
/// scope the conversation identity and to keep client keys out of the
/// dedicated brain session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Principal {
    Open,
    Admin,
    Client { key_id: String, name: String },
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
            gateway: Arc::new(ProxyCore::new(ProxyConfig::default())),
            media: None,
            media_store: MediaStore::new(),
            video_tasks: VideoTasks::new(),
            video_slots: Arc::new(tokio::sync::Semaphore::new(VIDEO_MAX_CONCURRENT)),
            media_guard: MediaSpendGuard::default(),
            client_keys: Arc::new(ClientKeyStore::in_memory()),
            panel: PanelConfig::default(),
            panel_accounts: Vec::new(),
            webhook_secret: None,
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
            gateway: Arc::new(ProxyCore::new(ProxyConfig::default())),
            media: None,
            media_store: MediaStore::new(),
            video_tasks: VideoTasks::new(),
            video_slots: Arc::new(tokio::sync::Semaphore::new(VIDEO_MAX_CONCURRENT)),
            media_guard: MediaSpendGuard::default(),
            client_keys: Arc::new(ClientKeyStore::in_memory()),
            panel: PanelConfig::default(),
            panel_accounts: Vec::new(),
            webhook_secret: None,
        }
    }

    /// Inject the media engine (images/videos). Without it the media
    /// creation routes answer 503 `media_unavailable`.
    pub fn with_media(mut self, media: Arc<dyn MediaEngine>) -> Self {
        self.media = Some(media);
        self
    }

    /// Configure the media spend guard (tests, explicit wiring).
    /// Production `serve --http` opts in via `MUSE_BRIDGE_MEDIA_SPEND`
    /// (see `spend_guard.rs`); the default is disabled.
    pub fn with_media_spend_guard(mut self, config: MediaSpendGuardConfig) -> Self {
        self.media_guard = MediaSpendGuard::new(config);
        self
    }

    /// Inject the per-client key store (tests, explicit wiring).
    pub fn with_client_keys(mut self, store: Arc<ClientKeyStore>) -> Self {
        self.client_keys = store;
        self
    }

    pub fn client_keys(&self) -> Arc<ClientKeyStore> {
        self.client_keys.clone()
    }

    /// Panel config (multi-account fan-out stays off unless this
    /// enables it and accounts are injected below).
    pub fn with_panel_config(mut self, panel: PanelConfig) -> Self {
        self.panel = panel;
        self
    }

    /// Inject extra panel accounts. Only used when multi-account is
    /// enabled; labels are what `accounts: [...]` selects by.
    pub fn with_panel_accounts(mut self, accounts: Vec<(String, Arc<dyn ChatEngine>)>) -> Self {
        self.panel_accounts = accounts;
        self
    }

    /// Webhook HMAC secret (memory only; never logged or echoed).
    pub fn with_webhook_secret(mut self, secret: Option<String>) -> Self {
        self.webhook_secret = secret.filter(|s| !s.is_empty()).map(|s| s.into());
        self
    }

    /// Override proxy options (tests, explicit wiring). Production
    /// `serve --http` gets them from the environment via `from_env`.
    pub fn with_proxy_options(mut self, options: ProxyOptions) -> Self {
        self.proxy = Arc::new(ProxyState::new(options));
        self
    }

    /// Override the gateway core (tests, explicit wiring). Production
    /// `serve --http` gets it from `MUSE_PROXY_*` via `from_env`.
    pub fn with_gateway(mut self, gateway: ProxyCore) -> Self {
        self.gateway = Arc::new(gateway);
        self
    }

    /// Read `MUSE2API_ADMIN_KEY` once, at startup, and load the
    /// per-client key store (`MUSE_BRIDGE_CLIENT_KEYS_FILE` or
    /// `~/.config/muse-cli-bridge/client-keys.json`). Unset admin key
    /// and no client keys = open loopback surface (legacy). A malformed
    /// or loose-permission keys file fails closed: client keys are
    /// unavailable and the surface requires the admin key (a fixed,
    /// secret-free line is logged; the file is never echoed).
    pub fn from_env(engine: Arc<dyn ChatEngine>) -> Self {
        let state = Self::with_admin_key_scopes(
            engine,
            std::env::var(ADMIN_KEY_ENV).ok(),
            std::env::var(ADMIN_KEY_SCOPES_ENV).ok().as_deref(),
        )
        .with_proxy_options(ProxyOptions::from_env())
        .with_gateway(ProxyCore::from_env())
        .with_media_spend_guard(MediaSpendGuardConfig::from_env())
        .with_panel_config(PanelConfig::from_env())
        .with_webhook_secret(std::env::var(WEBHOOK_SECRET_ENV).ok());
        match ClientKeyStore::from_env() {
            Ok(store) => state.with_client_keys(Arc::new(store)),
            Err(reason) => {
                eprintln!("bridge http client keys unavailable: {reason}");
                // Fail closed: without a readable store, an unset
                // admin key must not reopen the surface.
                let mut state = state;
                if state.admin_key_hash.is_none() {
                    state.admin_key_hash = Some(hash_key(&uuid::Uuid::new_v4().to_string()));
                }
                state
            }
        }
    }

    pub fn auth_enabled(&self) -> bool {
        self.admin_key_hash.is_some() || !self.client_keys.is_empty()
    }
}

/// Bind `addr` and serve until the process stops. Loopback only:
/// this surface carries the operator's Muse session and per-client
/// keys, so a non-loopback bind is refused outright rather than
/// warned about. Callers pass [`default_addr`] (`127.0.0.1:8765`).
pub async fn serve_http(addr: SocketAddr, state: ServerState) -> std::io::Result<()> {
    if !addr.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "http surface is loopback-only",
        ));
    }
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let gateway = state.gateway.clone();
    axum::serve(listener, router(state))
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            gateway.begin_drain();
        })
        .await
}

pub fn router(state: ServerState) -> Router {
    Router::new()
        .route("/v1/models", get(models))
        .route("/v1/models/{id}", get(model_by_id))
        .route("/v1/images/generations", post(images_generations))
        .route("/v1/images/edits", post(images_edits))
        .route("/v1/media/{id}", get(media_get))
        .route("/v1/videos", post(videos_create).get(videos_list))
        .route("/v1/videos/{id}", get(videos_get).delete(videos_delete))
        .route("/v1/videos/{id}/content", get(videos_content))
        .route("/v1/panel", post(panel))
        .route("/v1/best-of-n", post(panel))
        .route("/v1/tasks", post(tasks_create).get(tasks_list))
        .route("/v1/tasks/{id}", get(tasks_get).delete(tasks_delete))
        .route("/v1/chat/completions", post(chat_completions))
        .route("/v1/messages", post(messages))
        .route("/health", get(health))
        .route("/v1/health", get(health))
        .route("/v1/proxy/flows", get(list_flows))
        .route("/v1/proxy/replay/{flow_id}", post(replay_flow))
        .route("/healthz", get(healthz))
        .route("/metrics", get(metrics))
        .route("/v1/flows", get(flows))
        .route("/v1/flows/{id}/replay", post(synthetic_replay))
        .route("/v1/usage", get(own_usage))
        .route("/admin/keys", get(admin_list_keys).post(admin_create_key))
        .route("/admin/keys/usage", get(admin_keys_usage))
        .route(
            "/admin/keys/{id}",
            patch(admin_update_key).delete(admin_delete_key),
        )
        .fallback(not_found)
        // Auth layer added last = outermost: unauthenticated requests
        // get the fixed 401 before the body cap is ever consulted.
        .layer(axum::extract::DefaultBodyLimit::max(
            state.gateway.config.body_cap_bytes,
        ))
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

/// Every presented credential (Bearer tokens and x-api-key values),
/// independently: one bad header cannot veto another.
fn presented_keys(headers: &HeaderMap) -> Vec<String> {
    let mut out = Vec::new();
    for value in headers.get_all(header::AUTHORIZATION) {
        if let Ok(value) = value.to_str() {
            let mut parts = value.splitn(2, char::is_whitespace);
            if let (Some(scheme), Some(token)) = (parts.next(), parts.next()) {
                if scheme.eq_ignore_ascii_case("bearer") && !token.trim().is_empty() {
                    out.push(token.trim().to_string());
                }
            }
        }
    }
    for value in headers.get_all("x-api-key") {
        if let Ok(value) = value.to_str() {
            if !value.trim().is_empty() {
                out.push(value.trim().to_string());
            }
        }
    }
    out
}

fn is_admin(headers: &HeaderMap, admin_key_hash: &[u8; 32]) -> bool {
    presented_keys(headers)
        .iter()
        .any(|k| ct_eq(&hash_key(k), admin_key_hash))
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
        "/v1/models" | "/v1/proxy/flows" | "/v1/flows" | "/v1/usage" => Some("models"),
        // Media creation/reads are the `chat` class, so existing keys
        // with chat keep working; model lookup stays `models`.
        "/v1/chat/completions"
        | "/v1/messages"
        | "/v1/images/generations"
        | "/v1/images/edits"
        | "/v1/panel"
        | "/v1/best-of-n"
        | "/v1/tasks"
        | "/v1/videos" => Some("chat"),
        // healthz/metrics join the health class: a `models` key (the
        // existing DeskDive brain key) satisfies it via scope_satisfied.
        "/health" | "/v1/health" | "/healthz" | "/metrics" => Some("health"),
        _ if path.starts_with("/v1/models/") => Some("models"),
        _ if path.starts_with("/v1/videos/")
            || path.starts_with("/v1/tasks/")
            || path.starts_with("/v1/media/") =>
        {
            Some("chat")
        }
        _ if path.starts_with("/v1/proxy/replay/") => Some("chat"),
        _ if path.starts_with("/v1/flows/") && path.ends_with("/replay") => Some("chat"),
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

fn forbidden_scope() -> Response {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"error": {"message": "scope not granted", "type": "invalid_request_error"}})),
    )
        .into_response()
}

/// Daily-limit 429: OpenAI-shaped, with Retry-After to UTC midnight.
/// Carries no key material, only the limit numbers.
fn daily_limit_response(path: &str, limit: u64, retry_after_secs: u64) -> Response {
    let message = "daily request limit reached for this api key";
    let body = if path == "/v1/messages" {
        json!({"type": "error", "error": {"type": "rate_limit_error", "message": message}})
    } else {
        json!({"error": {"message": message, "type": "rate_limit_error", "code": "daily_limit_reached"}})
    };
    let mut response = (StatusCode::TOO_MANY_REQUESTS, Json(body)).into_response();
    let headers = response.headers_mut();
    if let Ok(v) = header::HeaderValue::from_str(&retry_after_secs.to_string()) {
        headers.insert(header::RETRY_AFTER, v);
    }
    if let Ok(v) = header::HeaderValue::from_str(&limit.to_string()) {
        headers.insert("x-ratelimit-limit-requests", v);
    }
    headers.insert(
        "x-ratelimit-remaining-requests",
        header::HeaderValue::from_static("0"),
    );
    response
}

/// Paths that consume a client key's daily budget: every admitted
/// client request except health probes and the usage read itself
/// (checking your quota must not spend it). Admin/open traffic is
/// never metered.
fn consumes_daily_budget(path: &str) -> bool {
    !matches!(
        path,
        "/health" | "/v1/health" | "/healthz" | "/metrics" | "/v1/usage"
    )
}

/// Auth + flow middleware (mitmproxy flow lifecycle): assigns the flow
/// id, enforces admin/client key + scopes + daily limit, then wraps
/// the response body so the flow is recorded exactly once when the
/// body completes or the client drops it — streaming
/// duration/tool-calls are therefore real, and the record holds
/// metadata only (never body/prompt/key/cookie; key id only).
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

    // Resolve the principal. Admin wins over client when a presented
    // key somehow matches both; a client key never reaches /admin/*.
    let presented = presented_keys(request.headers());
    let admin = state
        .admin_key_hash
        .as_ref()
        .is_some_and(|hash| is_admin(request.headers(), hash));
    let client = if admin {
        None
    } else {
        presented.iter().find_map(|k| state.client_keys.verify(k))
    };
    let auth_configured = state.admin_key_hash.is_some() || !state.client_keys.is_empty();
    let is_admin_route = path.starts_with("/admin/");

    let mut principal = Principal::Open;
    let mut rate_headers: Vec<(&'static str, String)> = Vec::new();
    let response = if is_admin_route {
        if admin {
            principal = Principal::Admin;
            request.extensions_mut().insert(principal.clone());
            next.run(request).await
        } else {
            // Even in open mode /admin/* stays closed: key management
            // needs the admin key or the local `keys` CLI.
            unauthorized(&path)
        }
    } else if admin {
        match required_scope(&path) {
            Some(scope) if !scope_satisfied(&state.admin_scopes, scope) => forbidden_scope(),
            _ => {
                principal = Principal::Admin;
                request.extensions_mut().insert(principal.clone());
                next.run(request).await
            }
        }
    } else if let Some((key_id, scopes)) = client {
        match required_scope(&path) {
            Some(scope) if !scope_satisfied(&scopes, scope) => forbidden_scope(),
            _ if consumes_daily_budget(&path) => {
                match state.client_keys.admit(&key_id, key_now_secs()) {
                    Ok(admission) => {
                        if let Some(limit) = admission.daily_limit {
                            rate_headers.push(("x-ratelimit-limit-requests", limit.to_string()));
                            rate_headers.push((
                                "x-ratelimit-remaining-requests",
                                limit.saturating_sub(admission.requests_today).to_string(),
                            ));
                        }
                        principal = Principal::Client {
                            key_id: admission.key_id,
                            name: admission.name,
                        };
                        request.extensions_mut().insert(principal.clone());
                        next.run(request).await
                    }
                    Err(AdmitError::DailyLimit {
                        retry_after_secs,
                        limit,
                    }) => {
                        principal = Principal::Client {
                            key_id,
                            name: String::new(),
                        };
                        daily_limit_response(&path, limit, retry_after_secs)
                    }
                    Err(AdmitError::StoreUnavailable) => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error": {"message": "key store unavailable", "type": "server_error"}})),
                    )
                        .into_response(),
                }
            }
            _ => {
                // Health/usage read: authenticated, not metered. The
                // name is resolved for the principal extension only.
                let name = state
                    .client_keys
                    .get_public(&key_id, key_now_secs())
                    .and_then(|v| v["name"].as_str().map(str::to_string))
                    .unwrap_or_default();
                principal = Principal::Client { key_id, name };
                request.extensions_mut().insert(principal.clone());
                next.run(request).await
            }
        }
    } else if auth_configured {
        unauthorized(&path)
    } else {
        request.extensions_mut().insert(principal.clone());
        next.run(request).await
    };
    let (mut parts, body) = response.into_parts();
    if let Ok(value) = header::HeaderValue::from_str(&request_id) {
        parts.headers.insert("x-request-id", value.clone());
        parts.headers.insert("x-flow-id", value);
    }
    for (name, value) in rate_headers {
        if let Ok(value) = header::HeaderValue::from_str(&value) {
            parts.headers.insert(name, value);
        }
    }
    let key_id = match &principal {
        Principal::Client { key_id, .. } => Some(key_id.clone()),
        _ => None,
    };
    let guard = FlowGuard {
        proxy: state.proxy.clone(),
        client_keys: state.client_keys.clone(),
        key_id,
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
    client_keys: Arc<ClientKeyStore>,
    key_id: Option<String>,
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
            "bridge http request_id={} method={} path={} status={} duration_ms={} error={} key_id={}",
            self.flow_id,
            self.method,
            self.path,
            self.status,
            duration_ms,
            error.as_deref().unwrap_or("-"),
            self.key_id.as_deref().unwrap_or("-"),
        );
        if let Some(key_id) = &self.key_id {
            self.client_keys
                .record_outcome(key_id, self.status, key_now_secs());
        }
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
            key_id: self.key_id.clone(),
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
        user: optional_string(body, "user"),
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
        user: body
            .get("metadata")
            .and_then(|m| m.get("user_id"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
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
        .header(header::CACHE_CONTROL, "no-cache, no-transform")
        .header("x-accel-buffering", "no")
        .body(body)
        .expect("static SSE headers are valid")
}

/// Alias id listed beside [`DEFAULT_MODEL`] (the underlying model name
/// clients probe for); both ids route to the same engine.
const MODEL_ALIAS: &str = "muse-spark-1.3";

fn model_object(id: &str) -> Value {
    json!({"id": id, "object": "model", "created": now_secs(), "owned_by": "muse-cli-bridge"})
}

async fn models() -> Json<Value> {
    Json(json!({
        "object": "list",
        "data": [model_object(DEFAULT_MODEL), model_object(MODEL_ALIAS)],
    }))
}

/// Parity with the reference gateway: any id gets a model object (the
/// chat routes likewise accept any model name); no 404 probing oracle.
async fn model_by_id(Path(id): Path<String>) -> Json<Value> {
    Json(model_object(&id))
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
    let message = "brain timeout: deadline exceeded";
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

/// Breaker/bulkhead, then brain gate, then engine start (pre-accept
/// retry) — all under the total deadline. Breaker first so an open
/// circuit fails fast (503) instead of queueing behind the brain
/// gate; every early exit releases the bulkhead slot and clears a
/// half-open probe exactly once. A dedicated-session failure arrives
/// as an error chunk, not a 503, so open_turn never retries it.
/// `engine`/`brain_gate` exist for the panel: multi-account candidates
/// run on their own account engine without the primary brain gate
/// (separate account, separate session); every other caller passes
/// the primary engine with the gate on, exactly as before.
#[allow(clippy::too_many_arguments)]
async fn start_engine(
    state: &ServerState,
    engine: &Arc<dyn ChatEngine>,
    brain_gate: bool,
    req: ChatRequest,
    deadline: tokio::time::Instant,
    anthropic: bool,
    route: &str,
    model: &str,
    stream: bool,
    flow_id: &str,
) -> Result<(Option<BrainPermit>, ChunkStream), Response> {
    let gateway_permit = match tokio::time::timeout_at(deadline, state.gateway.acquire()).await {
        Err(_) => return Err(timeout_response(anthropic)),
        Ok(Err(e)) => return Err(gate_error_response(e, anthropic)),
        Ok(Ok(permit)) => permit,
    };
    let release_gateway = |state: &ServerState, neutral: bool| {
        if neutral {
            state.gateway.record_neutral();
        } else {
            state.gateway.record_transport_failure();
        }
        state.gateway.release();
    };
    let permit = if brain_gate {
        match tokio::time::timeout_at(deadline, acquire_brain(state, anthropic)).await {
            Ok(Ok(permit)) => Some(permit),
            Ok(Err(response)) => {
                release_gateway(state, true);
                drop(gateway_permit);
                return Err(response);
            }
            Err(_) => {
                release_gateway(state, true);
                drop(gateway_permit);
                return Err(timeout_response(anthropic));
            }
        }
    } else {
        None
    };
    let (chunks, retries) =
        match tokio::time::timeout_at(deadline, open_turn(state, engine, &req)).await {
            Ok(Ok(pair)) => pair,
            Ok(Err(e)) => {
                release_gateway(state, e.status_code != 503);
                drop(gateway_permit);
                return Err(if anthropic {
                    anthropic_error(status_of(e.status_code), e.safe_message(), "server_error")
                } else {
                    openai_error(status_of(e.status_code), e.safe_message(), "server_error")
                });
            }
            Err(_) => {
                release_gateway(state, false);
                drop(gateway_permit);
                return Err(timeout_response(anthropic));
            }
        };
    let chunks = guard_chunks(
        chunks,
        state,
        gateway_permit,
        route.to_string(),
        model.to_string(),
        stream,
        retries,
        flow_id.to_string(),
        deadline,
    );
    Ok((permit, chunks))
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
                // Gateway first-byte/idle/total timeout: keep the
                // brain_timeout code on buffered replies.
                if e.status_code == 504 {
                    timed_out = true;
                } else {
                    error = Some(e);
                }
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

/// Scope a chat request to its principal: the conversation identity
/// (`user`) is prefixed with the client key id so two keys sending
/// the same `user` never share a pooled session/connection, and
/// client-key traffic can never fall into the dedicated brain
/// session. Admin/open keep the legacy identity (brain included).
fn scope_request_to_principal(req: &mut ChatRequest, principal: &Principal) {
    match principal {
        Principal::Client { key_id, .. } => {
            req.user = Some(format!(
                "key:{key_id}:{}",
                req.user.as_deref().unwrap_or_default()
            ));
            req.dedicated_ok = false;
        }
        Principal::Admin => {
            if let Some(user) = &req.user {
                req.user = Some(format!("admin:{user}"));
            }
        }
        Principal::Open => {}
    }
}

// -- per-client keys: admin CRUD + usage (muse2api pattern) ------------------

fn key_body(bytes: &Bytes) -> Result<Value, Response> {
    parse_body(bytes)
        .map_err(|msg| openai_error(StatusCode::BAD_REQUEST, msg, "invalid_request_error"))
}

fn daily_limit_of(body: &Value) -> Result<Option<Option<u64>>, Response> {
    match body.get("daily_limit") {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(v) => match v.as_u64() {
            Some(n) => Ok(Some(Some(n))),
            None => Err(openai_error(
                StatusCode::BAD_REQUEST,
                "daily_limit must be a non-negative integer or null",
                "invalid_request_error",
            )),
        },
    }
}

fn scopes_of(body: &Value) -> Option<Vec<String>> {
    body.get("scopes").and_then(Value::as_array).map(|items| {
        items
            .iter()
            .filter_map(|v| v.as_str().map(str::to_string))
            .collect()
    })
}

async fn admin_list_keys(State(state): State<ServerState>) -> Json<Value> {
    Json(json!({ "data": state.client_keys.list_public(key_now_secs()) }))
}

async fn admin_keys_usage(State(state): State<ServerState>) -> Json<Value> {
    Json(state.client_keys.usage_public(key_now_secs()))
}

/// Create a client key. The plaintext is returned exactly once, in
/// this response, and is never logged or persisted.
async fn admin_create_key(State(state): State<ServerState>, bytes: Bytes) -> Response {
    let body = match key_body(&bytes) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let name = body.get("name").and_then(Value::as_str).unwrap_or("");
    let daily_limit = match daily_limit_of(&body) {
        Ok(v) => v.flatten(),
        Err(r) => return r,
    };
    match state
        .client_keys
        .create(name, scopes_of(&body).unwrap_or_default(), daily_limit)
    {
        Ok((key, plaintext)) => (
            StatusCode::CREATED,
            Json(json!({ "key": key, "api_key": plaintext })),
        )
            .into_response(),
        Err(msg) => openai_error(StatusCode::BAD_REQUEST, &msg, "invalid_request_error"),
    }
}

async fn admin_update_key(
    State(state): State<ServerState>,
    Path(id): Path<String>,
    bytes: Bytes,
) -> Response {
    let body = match key_body(&bytes) {
        Ok(b) => b,
        Err(r) => return r,
    };
    let daily_limit = match daily_limit_of(&body) {
        Ok(v) => v,
        Err(r) => return r,
    };
    match state.client_keys.update(
        &id,
        body.get("name").and_then(Value::as_str),
        body.get("revoked").and_then(Value::as_bool),
        daily_limit,
        scopes_of(&body),
    ) {
        Ok(Some(key)) => Json(json!({ "key": key })).into_response(),
        Ok(None) => openai_error(
            StatusCode::NOT_FOUND,
            "key not found",
            "invalid_request_error",
        ),
        Err(msg) => openai_error(StatusCode::BAD_REQUEST, &msg, "invalid_request_error"),
    }
}

async fn admin_delete_key(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    match state.client_keys.delete(&id) {
        Ok(true) => Json(json!({ "deleted": id })).into_response(),
        Ok(false) => openai_error(
            StatusCode::NOT_FOUND,
            "key not found",
            "invalid_request_error",
        ),
        Err(msg) => openai_error(StatusCode::BAD_REQUEST, &msg, "invalid_request_error"),
    }
}

/// `GET /v1/usage`: a client key reads its own usage; the admin key
/// reads every key's usage. Open mode has nothing to report.
async fn own_usage(
    State(state): State<ServerState>,
    Extension(principal): Extension<Principal>,
) -> Response {
    match principal {
        Principal::Client { key_id, .. } => {
            match state.client_keys.get_public(&key_id, key_now_secs()) {
                Some(key) => Json(json!({ "key": key })).into_response(),
                None => unauthorized("/v1/usage"),
            }
        }
        Principal::Admin => Json(state.client_keys.usage_public(key_now_secs())).into_response(),
        Principal::Open => Json(json!({ "data": [] })).into_response(),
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
            "gateway": state.gateway.health_json(),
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
    let (_permit, chunks) = match start_engine(
        &state,
        &state.engine.clone(),
        true,
        req,
        deadline,
        anthropic,
        &capture.path,
        &model,
        false,
        &ctx.id,
    )
    .await
    {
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

// -- gateway wiring (gateway.rs): healthz/metrics/flows, breaker, retry --
async fn healthz(State(state): State<ServerState>) -> Json<Value> {
    let mut value = state.gateway.health_json();
    if let Some(obj) = value.as_object_mut() {
        obj.insert("dedicated_session".into(), dedicated_session_status());
    }
    Json(value)
}
async fn metrics(State(state): State<ServerState>) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/plain; version=0.0.4")
        .body(Body::from(metrics_body(&state)))
        .expect("static metrics headers")
}
fn metrics_body(state: &ServerState) -> String {
    let mut text = state.gateway.metrics_text();
    let m = state.proxy.metrics_json();
    let get = |k: &str| m.get(k).and_then(Value::as_u64).unwrap_or(0);
    text.push_str(&format!(
        "muse_http_requests_total {}\nmuse_http_errors_total {}\nmuse_http_inflight {}\nmuse_http_latency_p95_ms {}\n",
        get("requests_total"), get("requests_error"), get("in_flight"), get("latency_p95_ms")
    ));
    text
}
async fn flows(State(state): State<ServerState>) -> Json<Value> {
    Json(state.gateway.flows_json())
}
/// mitmproxy server-replay: deterministic synthetic SSE from the recorded
/// chunk-kind shape. No content was ever stored, so none can leak.
async fn synthetic_replay(
    State(state): State<ServerState>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let Some(flow) = state.gateway.flow_by_id(&id) else {
        return openai_error(
            StatusCode::NOT_FOUND,
            "flow not found",
            "invalid_request_error",
        );
    };
    let frames: Vec<String> = flow
        .chunk_kinds
        .iter()
        .map(|kind| sse_frame(&json!({"replay": true, "flow": flow.id, "kind": kind})))
        .chain(["data: [DONE]\n\n".to_string()])
        .collect();
    sse_response(stream::iter(frames))
}
fn gate_error_response(err: GateError, anthropic: bool) -> Response {
    let (msg, retry_after) = match err {
        GateError::Overloaded => ("proxy overloaded", 5),
        GateError::CircuitOpen { retry_after_secs } => ("upstream circuit open", retry_after_secs),
    };
    let mut resp = if anthropic {
        anthropic_error(StatusCode::SERVICE_UNAVAILABLE, msg, "overloaded_error")
    } else {
        openai_error(StatusCode::SERVICE_UNAVAILABLE, msg, "server_error")
    };
    if let Ok(v) = header::HeaderValue::from_str(&retry_after.to_string()) {
        resp.headers_mut().insert(header::RETRY_AFTER, v);
    }
    resp
}
/// Open a turn with retry ONLY on pre-accept 503 (connect/unavailable
/// class), bounded by max_retries + Envoy retry budget + jitter backoff.
/// After any chunk exists this is never called again: no replay, ever.
async fn open_turn(
    state: &ServerState,
    engine: &Arc<dyn ChatEngine>,
    req: &ChatRequest,
) -> Result<(ChunkStream, u32), EngineError> {
    let mut attempt = 0u32;
    loop {
        match engine.stream(req.clone()).await {
            Ok(chunks) => return Ok((chunks, attempt)),
            Err(e)
                if e.status_code == 503
                    && attempt < state.gateway.config.max_retries
                    && state.gateway.retry_allowed() =>
            {
                state
                    .gateway
                    .retries
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                tokio::time::sleep(backoff(attempt)).await;
                attempt += 1;
            }
            Err(e) => return Err(e),
        }
    }
}
fn kind_name(kind: ChunkKind) -> &'static str {
    match kind {
        ChunkKind::TextDelta => "text_delta",
        ChunkKind::ToolCall => "tool_call",
        ChunkKind::Usage => "usage",
        ChunkKind::Activity => "activity",
        ChunkKind::Final => "final",
        ChunkKind::Error => "error",
    }
}
struct GuardState {
    chunks: ChunkStream,
    gateway: Arc<ProxyCore>,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    flow_id: String,
    deadline: tokio::time::Instant,
    started: std::time::Instant,
    first_at: Option<std::time::Instant>,
    last_at: std::time::Instant,
    route: String,
    model: String,
    stream: bool,
    retries: u32,
    count: u64,
    tool_calls: u64,
    kinds: Vec<String>,
    pending_error: bool,
    done: bool,
}
impl GuardState {
    fn finish(&mut self, status: u16, error_class: Option<&str>) {
        if self.done {
            return;
        }
        self.done = true;
        // 5xx = transport failure, <400 = success; 4xx/499 (client/
        // scope/cancel) counts as neither but clears a half-open probe.
        if status >= 500 {
            self.gateway.record_transport_failure();
        } else if status < 400 {
            self.gateway.record_success();
        } else {
            self.gateway.record_neutral();
        }
        self.gateway.record_flow(Flow {
            id: self.flow_id.clone(),
            ts_secs: flow_now_secs(),
            route: self.route.clone(),
            model: self.model.clone(),
            stream: self.stream,
            status,
            ttft_ms: self
                .first_at
                .map(|t| t.duration_since(self.started).as_millis() as u64),
            duration_ms: self.started.elapsed().as_millis() as u64,
            chunks: self.count,
            tool_calls: self.tool_calls,
            retries: self.retries,
            error_class: error_class.map(str::to_string),
            chunk_kinds: std::mem::take(&mut self.kinds),
        });
        self.permit.take();
        self.gateway.release();
    }
}
impl Drop for GuardState {
    /// Disconnect / outer deadline dropping the stream still releases
    /// the bulkhead slot, clears a probe and records the turn once.
    fn drop(&mut self) {
        if self.done {
            return;
        }
        if tokio::time::Instant::now() >= self.deadline {
            self.finish(504, Some("timeout"));
        } else {
            self.finish(499, Some("client_closed"));
        }
    }
}
/// Timeout taxonomy (HAProxy/NGINX): first-byte, idle-between-chunks and
/// total are separate clocks; idle measures silence, not duration.
#[allow(clippy::too_many_arguments)]
fn guard_chunks(
    chunks: ChunkStream,
    state: &ServerState,
    permit: tokio::sync::OwnedSemaphorePermit,
    route: String,
    model: String,
    stream: bool,
    retries: u32,
    flow_id: String,
    deadline: tokio::time::Instant,
) -> ChunkStream {
    let cfg = state.gateway.config.clone();
    let init = GuardState {
        chunks,
        gateway: state.gateway.clone(),
        permit: Some(permit),
        flow_id,
        deadline,
        started: std::time::Instant::now(),
        first_at: None,
        last_at: std::time::Instant::now(),
        route,
        model,
        stream,
        retries,
        count: 0,
        tool_calls: 0,
        kinds: Vec::new(),
        pending_error: false,
        done: false,
    };
    Box::pin(stream::unfold(init, move |mut st| {
        let cfg = cfg.clone();
        async move {
            if st.done {
                return None;
            }
            let now = std::time::Instant::now();
            let total_left = cfg
                .total_timeout
                .saturating_sub(now.duration_since(st.started));
            let phase_left = if st.first_at.is_none() {
                cfg.first_byte_timeout
                    .saturating_sub(now.duration_since(st.started))
            } else {
                cfg.idle_timeout
                    .saturating_sub(now.duration_since(st.last_at))
            };
            let wait = total_left.min(phase_left);
            match tokio::time::timeout(wait, st.chunks.next()).await {
                Err(_) => {
                    st.finish(504, Some("timeout"));
                    Some((Err(EngineError::with_status(504)), st))
                }
                Ok(None) => {
                    if st.pending_error {
                        st.finish(500, Some("engine"));
                    } else {
                        st.finish(200, None);
                    }
                    None
                }
                Ok(Some(Err(e))) => {
                    st.finish(e.status_code, Some("engine"));
                    Some((Err(e), st))
                }
                Ok(Some(Ok(chunk))) => {
                    if st.first_at.is_none() {
                        st.first_at = Some(std::time::Instant::now());
                    }
                    st.last_at = std::time::Instant::now();
                    st.count += 1;
                    if chunk.kind == ChunkKind::ToolCall {
                        st.tool_calls += 1;
                    }
                    if chunk.kind == ChunkKind::Error {
                        st.pending_error = true;
                    }
                    if st.kinds.len() < 512 {
                        st.kinds.push(kind_name(chunk.kind).to_string());
                    }
                    Some((Ok(chunk), st))
                }
            }
        }
    }))
}
/// SSE heartbeat `: ping` while the agent thinks; idle timeout in
/// guard_chunks still kills a dead upstream (ping never masks it).
fn with_heartbeat(
    frames: impl futures::Stream<Item = String> + Send + 'static,
    every: std::time::Duration,
) -> impl futures::Stream<Item = String> + Send {
    let frames = Box::pin(frames);
    stream::unfold((frames, false), move |(mut frames, done)| async move {
        if done {
            return None;
        }
        match tokio::time::timeout(every, frames.next()).await {
            Ok(Some(frame)) => Some((frame, (frames, false))),
            Ok(None) => None,
            Err(_) => Some((": ping\n\n".to_string(), (frames, false))),
        }
    })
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
    permit: Option<BrainPermit>,
    deadline: tokio::time::Instant,
    meta: SharedFlowMeta,
) -> impl futures::Stream<Item = String> + Send {
    let state = OpenAiSse {
        chunks,
        _permit: permit,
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
                    return Some((error_frame("brain timeout: deadline exceeded"), st));
                }
                Ok(None) => {
                    st.done = true;
                    return Some(("data: [DONE]\n\n".to_string(), st));
                }
                Ok(Some(Err(e))) => {
                    st.done = true;
                    let msg = if e.status_code == 504 {
                        "brain timeout: deadline exceeded"
                    } else {
                        e.safe_message()
                    };
                    return Some((error_frame(msg), st));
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
    Extension(principal): Extension<Principal>,
    bytes: Bytes,
) -> Response {
    let deadline = tokio::time::Instant::now() + state.proxy.options().timeout;
    let body = match parse_body(&bytes) {
        Ok(b) => b,
        Err(msg) => return openai_error(StatusCode::BAD_REQUEST, msg, "invalid_request_error"),
    };
    let mut req = build_chat_request(&body);
    scope_request_to_principal(&mut req, &principal);
    let model = req
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    let stream_requested = req.stream;
    note_flow(&ctx.meta, &model, stream_requested, bytes.len());
    state
        .proxy
        .capture_replay(&ctx.id, "POST", "/v1/chat/completions", &body);
    let (permit, chunks) = match start_engine(
        &state,
        &state.engine.clone(),
        true,
        req,
        deadline,
        false,
        "/v1/chat/completions",
        &model,
        stream_requested,
        &ctx.id,
    )
    .await
    {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    if stream_requested {
        return sse_response(with_heartbeat(
            openai_sse(chunks, model, permit, deadline, ctx.meta.clone()),
            state.gateway.config.heartbeat,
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

// -- panel: best-of-N + judge (panel.rs) ------------------------------------
//
// Shape inspired by kenxyzt/musemux (MIT), reimplemented: one prompt to
// N candidates (1..=4), then a judge grades them (scores, winner,
// reasoning, revision notes). Multi-account fan-out is OFF by default:
// candidates run sequentially on the primary engine (brain gate on,
// one ephemeral session id each). Only when the operator enabled it
// (`MUSE_BRIDGE_PANEL_MULTI_ACCOUNT=1`) AND the binary injected
// per-account engines do candidates run in parallel, one account each,
// without the primary brain gate. Asking for `accounts` while it is
// off is a clear 409, never a silent single-account fake.

struct PanelCandidate {
    index: usize,
    account: Option<String>,
    text: String,
    error: Option<String>,
}

/// One buffered panel turn (candidate or judge) through the same
/// breaker/bulkhead/deadline path as chat. Errors collapse to fixed,
/// secret-free strings so one dead candidate cannot kill the panel.
#[allow(clippy::too_many_arguments)]
async fn run_panel_turn(
    state: &ServerState,
    engine: Arc<dyn ChatEngine>,
    brain_gate: bool,
    messages: Vec<Value>,
    model: &str,
    session_id: String,
    flow_id: &str,
    meta: &SharedFlowMeta,
) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + state.proxy.options().timeout;
    // Candidate identity rides in `user` (conversation key), never
    // `session_id`: that field is a gateway session id and a made-up
    // panel id is rejected live ("invalid session origin").
    let req = ChatRequest {
        messages,
        model: Some(model.to_string()),
        stream: false,
        user: Some(session_id),
        dedicated_ok: false,
        ..ChatRequest::default()
    };
    let (permit, chunks) = start_engine(
        state,
        &engine,
        brain_gate,
        req,
        deadline,
        false,
        "/v1/panel",
        model,
        false,
        flow_id,
    )
    .await
    .map_err(|response| format!("engine unavailable ({})", response.status().as_u16()))?;
    let collected = collect_chunks(chunks, deadline, meta).await;
    drop(permit);
    if collected.timed_out {
        return Err("brain timeout: deadline exceeded".to_string());
    }
    if let Some(error) = collected.error {
        return Err(error.safe_message().to_string());
    }
    if collected.text.trim().is_empty() {
        return Err("empty candidate answer".to_string());
    }
    Ok(collected.text)
}

async fn panel(
    State(state): State<ServerState>,
    Extension(ctx): Extension<FlowCtx>,
    bytes: Bytes,
) -> Response {
    let body = match parse_body(&bytes) {
        Ok(body) => body,
        Err(msg) => return openai_error(StatusCode::BAD_REQUEST, msg, "invalid_request_error"),
    };
    let req = match parse_panel_request(&body) {
        Ok(req) => req,
        Err(msg) => {
            return openai_error_code(
                StatusCode::BAD_REQUEST,
                msg,
                "invalid_request_error",
                "invalid_panel_request",
            )
        }
    };
    let model = req
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    note_flow(&ctx.meta, &model, false, bytes.len());

    let multi_available = state.panel.multi_account && !state.panel_accounts.is_empty();
    if !req.accounts.is_empty() && !state.panel.multi_account {
        return openai_error_code(
            StatusCode::CONFLICT,
            "multi-account panel is disabled on this server",
            "invalid_request_error",
            "multi_account_disabled",
        );
    }
    if !req.accounts.is_empty() && !multi_available {
        return openai_error_code(
            StatusCode::SERVICE_UNAVAILABLE,
            "multi-account panel is enabled but no accounts are configured",
            "server_error",
            "multi_account_unavailable",
        );
    }
    // Resolve one (label, engine, brain_gate) slot per candidate.
    let mut slots: Vec<(Option<String>, Arc<dyn ChatEngine>, bool)> = Vec::new();
    if multi_available {
        for index in 0..req.n {
            let label = if req.accounts.is_empty() {
                state.panel_accounts[index % state.panel_accounts.len()]
                    .0
                    .clone()
            } else {
                req.accounts[index % req.accounts.len()].clone()
            };
            let Some((_, engine)) = state.panel_accounts.iter().find(|(name, _)| *name == label)
            else {
                return openai_error_code(
                    StatusCode::BAD_REQUEST,
                    "unknown panel account label",
                    "invalid_request_error",
                    "unknown_account",
                );
            };
            slots.push((Some(label), engine.clone(), false));
        }
    } else {
        for _ in 0..req.n {
            slots.push((None, state.engine.clone(), true));
        }
    }

    let run_id = uuid::Uuid::new_v4().simple().to_string();
    let run_candidate =
        |index: usize, account: Option<String>, engine: Arc<dyn ChatEngine>, brain_gate: bool| {
            let state = state.clone();
            let messages = req.messages.clone();
            let model = model.clone();
            let flow_id = ctx.id.clone();
            let meta = ctx.meta.clone();
            let session_id = format!("panel-{run_id}-{index}");
            async move {
                match run_panel_turn(
                    &state, engine, brain_gate, messages, &model, session_id, &flow_id, &meta,
                )
                .await
                {
                    Ok(text) => PanelCandidate {
                        index,
                        account,
                        text,
                        error: None,
                    },
                    Err(error) => PanelCandidate {
                        index,
                        account,
                        text: String::new(),
                        error: Some(error),
                    },
                }
            }
        };
    let mut candidates: Vec<PanelCandidate> =
        if multi_available {
            futures::future::join_all(slots.into_iter().enumerate().map(
                |(index, (account, engine, gate))| run_candidate(index, account, engine, gate),
            ))
            .await
        } else {
            let mut done = Vec::new();
            for (index, (account, engine, gate)) in slots.into_iter().enumerate() {
                done.push(run_candidate(index, account, engine, gate).await);
            }
            done
        };
    candidates.sort_by_key(|candidate| candidate.index);

    let candidate_json: Vec<Value> = candidates
        .iter()
        .map(|candidate| {
            json!({
                "index": candidate.index,
                "account": candidate.account,
                "content": if candidate.error.is_none() {
                    Value::String(candidate.text.clone())
                } else {
                    Value::Null
                },
                "error": candidate.error,
            })
        })
        .collect();
    let successes: Vec<(usize, &str)> = candidates
        .iter()
        .filter(|candidate| candidate.error.is_none())
        .map(|candidate| (candidate.index, candidate.text.as_str()))
        .collect();
    if successes.is_empty() {
        return (
            StatusCode::BAD_GATEWAY,
            Json(json!({
                "error": {"message": "all panel candidates failed", "type": "server_error", "code": "panel_failed"},
                "candidates": candidate_json,
            })),
        )
            .into_response();
    }

    let verdict = if !req.judge {
        None
    } else if successes.len() == 1 {
        Some(crate::panel::JudgeVerdict {
            scores: vec![(successes[0].0, 10.0)],
            winner_index: successes[0].0,
            reasoning: "only one candidate succeeded".to_string(),
            revision_notes: String::new(),
            source: "single",
        })
    } else {
        let judge_text = run_panel_turn(
            &state,
            state.engine.clone(),
            true,
            judge_messages(&req.prompt_text, req.rubric.as_deref(), &successes),
            &model,
            format!("panel-{run_id}-judge"),
            &ctx.id,
            &ctx.meta,
        )
        .await
        .unwrap_or_default();
        Some(parse_judge(&judge_text, &successes))
    };
    let winner_index = verdict
        .as_ref()
        .map(|verdict| verdict.winner_index)
        .unwrap_or(successes[0].0);
    let winner_text = candidates
        .iter()
        .find(|candidate| candidate.index == winner_index)
        .map(|candidate| candidate.text.clone())
        .unwrap_or_default();

    Json(json!({
        "id": format!("panel_{}", &run_id[..24]),
        "object": "panel",
        "created": now_secs(),
        "model": model,
        "n": req.n,
        "multi_account": multi_available,
        "candidates": candidate_json,
        "judge": verdict.as_ref().map(|verdict| json!({
            "scores": verdict.scores.iter()
                .map(|(index, score)| json!({"index": index, "score": score}))
                .collect::<Vec<_>>(),
            "winner_index": verdict.winner_index,
            "reasoning": verdict.reasoning,
            "revision_notes": verdict.revision_notes,
            "source": verdict.source,
        })),
        "winner": {"index": winner_index, "content": winner_text},
    }))
    .into_response()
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
    permit: Option<BrainPermit>,
    deadline: tokio::time::Instant,
    meta: SharedFlowMeta,
) -> impl futures::Stream<Item = String> + Send {
    let state = AnthropicSse {
        chunks,
        _permit: permit,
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
                            "error": {"type": "timeout_error", "message": "brain timeout: deadline exceeded"},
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
                    let msg = if e.status_code == 504 {
                        "brain timeout: deadline exceeded"
                    } else {
                        e.safe_message()
                    };
                    return Some((error_frame(msg), st));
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
    Extension(principal): Extension<Principal>,
    _uri: Uri,
    bytes: Bytes,
) -> Response {
    let deadline = tokio::time::Instant::now() + state.proxy.options().timeout;
    let body = match parse_body(&bytes) {
        Ok(b) => b,
        Err(msg) => return anthropic_error(StatusCode::BAD_REQUEST, msg, "invalid_request_error"),
    };
    let mut req = build_anthropic_request(&body);
    scope_request_to_principal(&mut req, &principal);
    let model = req
        .model
        .clone()
        .unwrap_or_else(|| DEFAULT_MODEL.to_string());
    let stream_requested = req.stream;
    note_flow(&ctx.meta, &model, stream_requested, bytes.len());
    state
        .proxy
        .capture_replay(&ctx.id, "POST", "/v1/messages", &body);
    let (permit, chunks) = match start_engine(
        &state,
        &state.engine.clone(),
        true,
        req,
        deadline,
        true,
        "/v1/messages",
        &model,
        stream_requested,
        &ctx.id,
    )
    .await
    {
        Ok(pair) => pair,
        Err(response) => return response,
    };
    if stream_requested {
        return sse_response(with_heartbeat(
            anthropic_sse(chunks, model, permit, deadline, ctx.meta.clone()),
            state.gateway.config.heartbeat,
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

// -- media: OpenAI images/videos ---------------------------------------------
//
// Behavior parity with the muse-app gateway media routes, reimplemented:
// generation runs on the injected `MediaEngine` (its own ephemeral
// session), deliberately NOT behind the brain gate / gateway bulkhead
// that serialize the chat brain. Video concurrency is capped separately
// (2) inside the spawn; excess tasks stay `queued`. Assets live only in
// the bounded in-memory store below (TTL 1h, 128 entries, 256MB total,
// oldest evicted first); nothing is written to disk.

const MEDIA_TTL_SECS: u64 = 60 * 60;
const MEDIA_MAX_ENTRIES: usize = 128;
const MEDIA_MAX_BYTES: usize = 256 * 1024 * 1024;
const MEDIA_PROMPT_MAX_CHARS: usize = 8_000;
const MEDIA_MAX_REFERENCES: usize = 8;
const MEDIA_MAX_SIDE: u64 = 8192;
const MEDIA_MAX_PIXELS: u64 = 64_000_000;
const VIDEO_MAX_CONCURRENT: usize = 2;

/// Lock recovering from poisoning: a panicked holder must not wedge the
/// media stores for the life of the process.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone)]
struct StoredMedia {
    mime_type: String,
    filename: String,
    data: Vec<u8>,
    created_seq: u64,
    expires_at: u64,
}

#[derive(Default)]
struct MediaStoreInner {
    entries: HashMap<String, StoredMedia>,
    total_bytes: usize,
    next_seq: u64,
}

#[derive(Clone, Default)]
struct MediaStore {
    inner: Arc<Mutex<MediaStoreInner>>,
}

impl MediaStore {
    fn new() -> Self {
        Self::default()
    }

    fn put(&self, asset: &MediaAsset) -> String {
        let id = format!("media_{}", uuid::Uuid::new_v4().simple());
        let now = now_secs();
        let mut inner = lock(&self.inner);
        prune_media(&mut inner, now);
        inner.next_seq += 1;
        let seq = inner.next_seq;
        inner.total_bytes += asset.data.len();
        inner.entries.insert(
            id.clone(),
            StoredMedia {
                mime_type: normalize_mime(&asset.mime_type),
                filename: sanitize_filename(
                    Some(&asset.filename),
                    &asset.mime_type,
                    match asset.kind {
                        MediaKind::Video => "video",
                        MediaKind::Image => "image",
                    },
                    1,
                ),
                data: asset.data.clone(),
                created_seq: seq,
                expires_at: now + MEDIA_TTL_SECS,
            },
        );
        // Evict oldest until both bounds hold. A single asset larger
        // than the byte cap evicts everything including itself (the
        // reference store behaves the same); callers then 404/410.
        while inner.entries.len() > MEDIA_MAX_ENTRIES || inner.total_bytes > MEDIA_MAX_BYTES {
            let oldest = inner
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.created_seq)
                .map(|(id, entry)| (id.clone(), entry.data.len()));
            match oldest {
                Some((old_id, len)) => {
                    inner.entries.remove(&old_id);
                    inner.total_bytes = inner.total_bytes.saturating_sub(len);
                }
                None => break,
            }
        }
        id
    }

    fn get(&self, id: &str) -> Option<StoredMedia> {
        let mut inner = lock(&self.inner);
        prune_media(&mut inner, now_secs());
        inner.entries.get(id).cloned()
    }

    fn remove(&self, id: &str) {
        let mut inner = lock(&self.inner);
        if let Some(entry) = inner.entries.remove(id) {
            inner.total_bytes = inner.total_bytes.saturating_sub(entry.data.len());
        }
    }
}

fn prune_media(inner: &mut MediaStoreInner, now: u64) {
    let expired: Vec<String> = inner
        .entries
        .iter()
        .filter(|(_, entry)| entry.expires_at <= now)
        .map(|(id, _)| id.clone())
        .collect();
    for id in expired {
        if let Some(entry) = inner.entries.remove(&id) {
            inner.total_bytes = inner.total_bytes.saturating_sub(entry.data.len());
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VideoStatus {
    Queued,
    InProgress,
    Completed,
    Failed,
}

impl VideoStatus {
    fn as_str(&self) -> &'static str {
        match self {
            VideoStatus::Queued => "queued",
            VideoStatus::InProgress => "in_progress",
            VideoStatus::Completed => "completed",
            VideoStatus::Failed => "failed",
        }
    }
}

#[derive(Clone)]
struct VideoTask {
    id: String,
    model: String,
    status: VideoStatus,
    progress: u64,
    created_at: u64,
    completed_at: Option<u64>,
    expires_at: u64,
    seconds: Option<u32>,
    size: Option<String>,
    actual_seconds: Option<u32>,
    actual_size: Option<String>,
    media_id: Option<String>,
    /// (message, code); fixed secret-free text only.
    error: Option<(String, String)>,
    /// Terminal webhook callback; memory only, never echoed or logged.
    webhook_url: Option<String>,
    webhook_delivered: Option<bool>,
    webhook_attempts: u32,
    webhook_last_status: Option<u16>,
}

#[derive(Clone, Default)]
struct VideoTasks {
    inner: Arc<Mutex<HashMap<String, VideoTask>>>,
}

impl VideoTasks {
    fn new() -> Self {
        Self::default()
    }

    fn create(&self, task: VideoTask) {
        let mut inner = lock(&self.inner);
        prune_videos(&mut inner, now_secs());
        inner.insert(task.id.clone(), task);
        while inner.len() > MEDIA_MAX_ENTRIES {
            let oldest = inner
                .values()
                .min_by(|a, b| {
                    a.created_at
                        .cmp(&b.created_at)
                        .then_with(|| a.id.cmp(&b.id))
                })
                .map(|task| task.id.clone());
            match oldest {
                Some(old_id) => {
                    inner.remove(&old_id);
                }
                None => break,
            }
        }
    }

    fn get(&self, id: &str) -> Option<VideoTask> {
        let mut inner = lock(&self.inner);
        prune_videos(&mut inner, now_secs());
        inner.get(id).cloned()
    }

    /// Apply `f` if the task still exists (not deleted/expired);
    /// returns whether it did, so a finishing spawn can discard its
    /// result instead of resurrecting a deleted task.
    fn update(&self, id: &str, f: impl FnOnce(&mut VideoTask)) -> bool {
        let mut inner = lock(&self.inner);
        prune_videos(&mut inner, now_secs());
        match inner.get_mut(id) {
            Some(task) => {
                f(task);
                true
            }
            None => false,
        }
    }

    fn remove(&self, id: &str) -> Option<VideoTask> {
        let mut inner = lock(&self.inner);
        prune_videos(&mut inner, now_secs());
        inner.remove(id)
    }

    fn list(&self) -> Vec<VideoTask> {
        let mut inner = lock(&self.inner);
        prune_videos(&mut inner, now_secs());
        let mut tasks: Vec<VideoTask> = inner.values().cloned().collect();
        tasks.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        tasks
    }
}

fn prune_videos(inner: &mut HashMap<String, VideoTask>, now: u64) {
    inner.retain(|_, task| task.expires_at > now);
}

// -- media validation ---------------------------------------------------------

#[derive(Debug)]
struct MediaError {
    status: StatusCode,
    message: String,
    code: &'static str,
}

impl MediaError {
    fn invalid(message: impl Into<String>, code: &'static str) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            message: message.into(),
            code,
        }
    }
    fn unsupported(message: impl Into<String>) -> Self {
        Self::invalid(message, "unsupported_parameter")
    }
    fn response(self) -> Response {
        openai_error_code(
            self.status,
            &self.message,
            "invalid_request_error",
            self.code,
        )
    }
}

type Parsed<T> = Result<T, MediaError>;

fn value_is_empty(value: &Value) -> bool {
    value.is_null() || value.as_str().is_some_and(|s| s.is_empty())
}

fn media_prompt(value: Option<&Value>) -> Parsed<String> {
    let prompt = value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| MediaError::invalid("prompt is required.", "invalid_request"))?;
    if prompt.chars().count() > MEDIA_PROMPT_MAX_CHARS {
        return Err(MediaError::invalid(
            format!("prompt is longer than {MEDIA_PROMPT_MAX_CHARS} characters."),
            "invalid_request",
        ));
    }
    Ok(prompt.to_string())
}

fn media_model(value: Option<&Value>) -> Parsed<Option<String>> {
    match value {
        None => Ok(None),
        Some(v) if value_is_empty(v) => Ok(None),
        Some(v) => {
            let model = v
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    MediaError::invalid("model must be a non-empty string.", "invalid_request")
                })?;
            Ok(Some(model.chars().take(200).collect()))
        }
    }
}

/// One media item per request, like the reference gateway.
fn media_n(value: Option<&Value>) -> Parsed<()> {
    let ok = match value {
        None => true,
        Some(v) if value_is_empty(v) => true,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f == 1.0),
        Some(Value::String(s)) => s.trim().parse::<f64>().is_ok_and(|f| f == 1.0),
        Some(_) => false,
    };
    if ok {
        Ok(())
    } else {
        Err(MediaError::unsupported(
            "n must be 1; Muse returns one media item per request.",
        ))
    }
}

fn media_size(value: Option<&Value>) -> Parsed<Option<String>> {
    let raw = match value {
        None => return Ok(None),
        Some(v) if value_is_empty(v) => return Ok(None),
        Some(Value::String(s)) => s.trim().to_ascii_lowercase(),
        Some(_) => {
            return Err(MediaError::invalid(
                "size must look like WIDTHxHEIGHT (for example 1024x1024) or auto.",
                "invalid_size",
            ))
        }
    };
    if raw == "auto" {
        return Ok(None);
    }
    let invalid = || {
        MediaError::invalid(
            "size must look like WIDTHxHEIGHT (for example 1024x1024) or auto.",
            "invalid_size",
        )
    };
    let (w, h) = raw.split_once('x').ok_or_else(invalid)?;
    let side = |text: &str| -> Parsed<u64> {
        if text.len() < 2 || text.len() > 4 || !text.bytes().all(|b| b.is_ascii_digit()) {
            return Err(invalid());
        }
        text.parse::<u64>().map_err(|_| invalid())
    };
    let (width, height) = (side(w)?, side(h)?);
    if !(64..=MEDIA_MAX_SIDE).contains(&width)
        || !(64..=MEDIA_MAX_SIDE).contains(&height)
        || width * height > MEDIA_MAX_PIXELS
    {
        return Err(MediaError::invalid(
            format!(
                "size dimensions must be between 64 and {MEDIA_MAX_SIDE} pixels per side \
                 and at most {MEDIA_MAX_PIXELS} pixels total."
            ),
            "invalid_size",
        ));
    }
    Ok(Some(format!("{width}x{height}")))
}

fn media_seconds(value: Option<&Value>) -> Parsed<Option<u32>> {
    let raw = match value {
        None => return Ok(None),
        Some(v) if value_is_empty(v) => return Ok(None),
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(_) => None,
    };
    match raw {
        Some(f) if f.fract() == 0.0 && (1.0..=30.0).contains(&f) => Ok(Some(f as u32)),
        _ => Err(MediaError::invalid(
            "seconds must be an integer between 1 and 30.",
            "invalid_seconds",
        )),
    }
}

fn media_output_format(value: Option<&Value>) -> Parsed<Option<String>> {
    match value {
        None => Ok(None),
        Some(v) if value_is_empty(v) => Ok(None),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "jpg" | "jpeg" => Ok(Some("jpeg".to_string())),
            "png" => Ok(Some("png".to_string())),
            "webp" => Ok(Some("webp".to_string())),
            _ => Err(MediaError::unsupported(
                "output_format must be png, jpeg, or webp.",
            )),
        },
        Some(_) => Err(MediaError::unsupported(
            "output_format must be png, jpeg, or webp.",
        )),
    }
}

/// `true` = b64_json, `false` = url (the default).
fn media_response_b64(value: Option<&Value>) -> Parsed<bool> {
    match value {
        None => Ok(false),
        Some(v) if value_is_empty(v) => Ok(false),
        Some(Value::String(s)) => match s.trim().to_ascii_lowercase().as_str() {
            "url" => Ok(false),
            "b64_json" => Ok(true),
            _ => Err(MediaError::unsupported(
                "response_format must be url or b64_json.",
            )),
        },
        Some(_) => Err(MediaError::unsupported(
            "response_format must be url or b64_json.",
        )),
    }
}

// -- reference images ---------------------------------------------------------

/// Raster reference allowlist (no SVG, no BMP): declared mime, sniffed
/// magic bytes, or filename extension must land in this set.
const RASTER_MIMES: [&str; 7] = [
    "image/png",
    "image/jpeg",
    "image/webp",
    "image/gif",
    "image/heic",
    "image/heif",
    "image/avif",
];

fn normalize_mime(value: &str) -> String {
    value
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

fn sniff_raster_mime(data: &[u8]) -> Option<&'static str> {
    if data.len() >= 8 && data[..4] == [0x89, b'P', b'N', b'G'] {
        return Some("image/png");
    }
    if data.len() >= 3 && data[..3] == [0xff, 0xd8, 0xff] {
        return Some("image/jpeg");
    }
    if data.len() >= 4 && &data[..4] == b"GIF8" {
        return Some("image/gif");
    }
    if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        return Some("image/webp");
    }
    if data.len() >= 12 && &data[4..8] == b"ftyp" {
        let brand = &data[8..12];
        if brand == b"avif" || brand == b"avis" {
            return Some("image/avif");
        }
        if brand == b"heic" || brand == b"heix" {
            return Some("image/heic");
        }
        if brand == b"mif1" || brand == b"msf1" {
            return Some("image/heif");
        }
    }
    None
}

fn mime_for_filename(filename: &str) -> Option<&'static str> {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let ext = base.rsplit_once('.')?.1.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        "gif" => Some("image/gif"),
        "heic" => Some("image/heic"),
        "heif" => Some("image/heif"),
        "avif" => Some("image/avif"),
        _ => None,
    }
}

fn ext_for_mime(mime: &str) -> Option<&'static str> {
    match normalize_mime(mime).as_str() {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/heic" => Some("heic"),
        "image/heif" => Some("heif"),
        "image/avif" => Some("avif"),
        "video/mp4" => Some("mp4"),
        "video/quicktime" => Some("mov"),
        "video/webm" => Some("webm"),
        _ => None,
    }
}

fn sanitize_filename(name: Option<&str>, mime: &str, prefix: &str, index: usize) -> String {
    let base = name
        .map(|n| n.rsplit(['/', '\\']).next().unwrap_or(n))
        .unwrap_or("");
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(120)
        .collect();
    if !cleaned.is_empty() {
        return cleaned;
    }
    match ext_for_mime(mime) {
        Some(ext) => format!("{prefix}-{index}.{ext}"),
        None => format!("{prefix}-{index}"),
    }
}

fn b64_encode(data: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn decode_base64(text: &str, index: usize) -> Parsed<Vec<u8>> {
    use base64::Engine as _;
    let invalid = || {
        MediaError::invalid(
            format!("Reference image {} is not valid base64.", index + 1),
            "invalid_image",
        )
    };
    let raw: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let body = raw.trim_end_matches('=');
    if body.is_empty()
        || raw.len() - body.len() > 2
        || !body
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/')
        || body.len() % 4 == 1
    {
        return Err(invalid());
    }
    let mut padded = body.to_string();
    while !padded.len().is_multiple_of(4) {
        padded.push('=');
    }
    let data = base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .map_err(|_| invalid())?;
    if data.is_empty() {
        return Err(invalid());
    }
    Ok(data)
}

fn reference_from_bytes(
    data: Vec<u8>,
    mime_hint: Option<&str>,
    filename: Option<&str>,
    index: usize,
) -> Parsed<MediaReference> {
    if data.is_empty() {
        return Err(MediaError::invalid(
            format!("Reference image {} is empty.", index + 1),
            "invalid_image",
        ));
    }
    let declared = mime_hint.map(normalize_mime).unwrap_or_default();
    let mime = if RASTER_MIMES.contains(&declared.as_str()) {
        declared
    } else if let Some(sniffed) = sniff_raster_mime(&data) {
        sniffed.to_string()
    } else if let Some(by_name) = filename.and_then(mime_for_filename) {
        by_name.to_string()
    } else {
        return Err(MediaError::invalid(
            format!(
                "Reference image {} must be a raster image (PNG, JPEG, WebP, GIF, HEIC, AVIF).",
                index + 1
            ),
            "invalid_image",
        ));
    };
    Ok(MediaReference {
        filename: sanitize_filename(filename, &mime, "reference", index + 1),
        data_base64: b64_encode(&data),
        mime_type: mime,
    })
}

fn is_remote_url(text: &str) -> bool {
    let lower = text.trim_start().to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

fn parse_data_url(text: &str, index: usize) -> Parsed<(String, Vec<u8>)> {
    let invalid = |message: &str| MediaError::invalid(message.to_string(), "invalid_image");
    let comma = text
        .find(',')
        .ok_or_else(|| invalid("Invalid data URL: missing comma."))?;
    let meta = &text[5..comma];
    let mut parts = meta.split(';');
    let mime = normalize_mime(parts.next().unwrap_or(""));
    if !parts.any(|part| part.trim().eq_ignore_ascii_case("base64")) {
        return Err(invalid("Only base64 data URLs are supported."));
    }
    Ok((mime, decode_base64(&text[comma + 1..], index)?))
}

fn reference_from_json(value: &Value, index: usize) -> Parsed<MediaReference> {
    let remote = || {
        MediaError::invalid(
            "Remote image URLs are not fetched; send inline image data or upload the file.",
            "invalid_image",
        )
    };
    match value {
        Value::String(text) => {
            if text.trim_start().to_ascii_lowercase().starts_with("data:") {
                let (mime, data) = parse_data_url(text.trim(), index)?;
                reference_from_bytes(data, Some(&mime), None, index)
            } else if is_remote_url(text) {
                Err(remote())
            } else {
                let data = decode_base64(text, index)?;
                reference_from_bytes(data, None, None, index)
            }
        }
        Value::Object(obj) => {
            let filename = obj
                .get("filename")
                .or_else(|| obj.get("name"))
                .and_then(Value::as_str);
            let mime = ["mime_type", "mimeType", "content_type", "contentType"]
                .iter()
                .find_map(|key| obj.get(*key).and_then(Value::as_str));
            // First present source wins, in the reference gateway's order.
            let mut source: Option<&Value> = None;
            for key in ["data_url", "dataUrl", "url"] {
                if let Some(v) = obj.get(key).filter(|v| !v.is_null()) {
                    source = Some(v);
                    break;
                }
            }
            if source.is_none() {
                if let Some(v) = obj
                    .get("image_url")
                    .and_then(|v| v.get("url"))
                    .filter(|v| !v.is_null())
                {
                    source = Some(v);
                }
            }
            if source.is_none() {
                for key in ["data", "file_data"] {
                    if let Some(v) = obj.get(key).filter(|v| !v.is_null()) {
                        source = Some(v);
                        break;
                    }
                }
            }
            let source = source.and_then(Value::as_str).ok_or_else(|| {
                MediaError::invalid(
                    format!("Reference image {} is missing data.", index + 1),
                    "invalid_image",
                )
            })?;
            if source
                .trim_start()
                .to_ascii_lowercase()
                .starts_with("data:")
            {
                let (data_mime, data) = parse_data_url(source.trim(), index)?;
                reference_from_bytes(data, mime.or(Some(data_mime.as_str())), filename, index)
            } else if is_remote_url(source) {
                Err(remote())
            } else {
                let data = decode_base64(source, index)?;
                reference_from_bytes(data, mime, filename, index)
            }
        }
        _ => Err(MediaError::invalid(
            format!("Reference image {} is not an image or data URL.", index + 1),
            "invalid_image",
        )),
    }
}

fn references_from_json(value: Option<&Value>) -> Parsed<Vec<MediaReference>> {
    let items: Vec<&Value> = match value {
        None => Vec::new(),
        Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().collect(),
        Some(single) => vec![single],
    };
    if items.len() > MEDIA_MAX_REFERENCES {
        return Err(MediaError::invalid(
            format!("At most {MEDIA_MAX_REFERENCES} reference images are supported per request."),
            "invalid_request",
        ));
    }
    items
        .iter()
        .enumerate()
        .map(|(index, item)| reference_from_json(item, index))
        .collect()
}

// -- multipart (bounded, own parser) -------------------------------------------

struct MultipartFile {
    field: String,
    filename: String,
    content_type: String,
    data: Vec<u8>,
}

struct Multipart {
    fields: Vec<(String, String)>,
    files: Vec<MultipartFile>,
}

impl Multipart {
    fn field(&self, name: &str) -> Option<&str> {
        self.fields
            .iter()
            .rev()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
    fn has_mask(&self) -> bool {
        self.files
            .iter()
            .any(|file| file.field == "mask" || file.field == "mask[]")
            || self.field("mask").is_some_and(|v| !v.is_empty())
    }
    fn reference_files(&self, names: &[&str]) -> Vec<&MultipartFile> {
        self.files
            .iter()
            .filter(|file| names.contains(&file.field.as_str()))
            // A browser's empty file input (no filename, no bytes) is
            // "no file chosen", not an empty reference image.
            .filter(|file| !(file.filename.is_empty() && file.data.is_empty()))
            .collect()
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || from >= haystack.len() {
        return None;
    }
    haystack[from..]
        .windows(needle.len())
        .position(|window| window == needle)
        .map(|pos| pos + from)
}

/// `key=value` / `key="va\"lue"` parameter from a Content-Disposition.
fn disposition_param(disposition: &str, key: &str) -> Option<String> {
    let lower = disposition.to_ascii_lowercase();
    let mut search_from = 0;
    loop {
        let at = lower[search_from..].find(key)? + search_from;
        let before_ok = at == 0
            || disposition[..at]
                .chars()
                .next_back()
                .is_some_and(|c| c == ';' || c.is_whitespace());
        let rest = disposition[at + key.len()..].trim_start();
        if before_ok && rest.starts_with('=') {
            let value = rest[1..].trim_start();
            if let Some(quoted) = value.strip_prefix('"') {
                let mut out = String::new();
                let mut chars = quoted.chars();
                while let Some(c) = chars.next() {
                    match c {
                        '\\' => {
                            if let Some(next) = chars.next() {
                                out.push(next);
                            }
                        }
                        '"' => return Some(out),
                        _ => out.push(c),
                    }
                }
                return Some(out);
            }
            let end = value
                .find(|c: char| c == ';' || c.is_whitespace())
                .unwrap_or(value.len());
            return Some(value[..end].to_string());
        }
        search_from = at + key.len();
    }
}

fn parse_multipart(body: &[u8], content_type: &str) -> Parsed<Multipart> {
    let invalid = |message: &str| MediaError::invalid(message.to_string(), "invalid_multipart");
    let mut params = content_type.split(';');
    let main = params.next().unwrap_or("").trim().to_ascii_lowercase();
    if main != "multipart/form-data" {
        return Err(invalid("Content-Type must be multipart/form-data."));
    }
    let boundary = params
        .filter_map(|param| param.trim().split_once('='))
        .find(|(key, _)| key.trim().eq_ignore_ascii_case("boundary"))
        .map(|(_, value)| value.trim().trim_matches('"').trim().to_string())
        .filter(|b| !b.is_empty() && b.len() <= 200 && !b.contains(['\r', '\n']))
        .ok_or_else(|| invalid("Multipart boundary is missing or invalid."))?;

    let delimiter = format!("--{boundary}").into_bytes();
    let crlf_delimiter = format!("\r\n--{boundary}").into_bytes();
    let lf_delimiter = format!("\n--{boundary}").into_bytes();
    let mut fields: Vec<(String, String)> = Vec::new();
    let mut files: Vec<MultipartFile> = Vec::new();
    let mut pos = find_bytes(body, &delimiter, 0)
        .ok_or_else(|| invalid("Multipart body has no boundary."))?
        + delimiter.len();
    let mut parts = 0usize;
    loop {
        if body.get(pos) == Some(&b'-') && body.get(pos + 1) == Some(&b'-') {
            break;
        }
        if body.get(pos) == Some(&b'\r') && body.get(pos + 1) == Some(&b'\n') {
            pos += 2;
        } else if body.get(pos) == Some(&b'\n') {
            pos += 1;
        } else {
            return Err(invalid("Malformed multipart boundary."));
        }
        let crlf_end = find_bytes(body, b"\r\n\r\n", pos);
        let lf_end = find_bytes(body, b"\n\n", pos);
        let (header_end, sep) = match (crlf_end, lf_end) {
            (Some(c), Some(l)) if l < c => (l, 2),
            (Some(c), _) => (c, 4),
            (None, Some(l)) => (l, 2),
            (None, None) => return Err(invalid("Malformed multipart part headers.")),
        };
        if header_end - pos > 32 * 1024 {
            return Err(invalid("Malformed multipart part headers."));
        }
        let raw_headers = String::from_utf8_lossy(&body[pos..header_end]).into_owned();
        let mut disposition = String::new();
        let mut part_content_type = String::new();
        for line in raw_headers.lines() {
            if let Some((key, value)) = line.split_once(':') {
                match key.trim().to_ascii_lowercase().as_str() {
                    "content-disposition" => disposition = value.trim().to_string(),
                    "content-type" => part_content_type = value.trim().to_string(),
                    _ => {}
                }
            }
        }
        let data_start = header_end + sep;
        let (data_end, after) = match find_bytes(body, &crlf_delimiter, data_start) {
            Some(end) => (end, 2),
            None => match find_bytes(body, &lf_delimiter, data_start) {
                Some(end) => (end, 1),
                None => return Err(invalid("Multipart body is missing its closing boundary.")),
            },
        };
        let data = &body[data_start..data_end];
        parts += 1;
        if parts > 64 {
            return Err(invalid("Too many multipart fields."));
        }
        if let Some(name) = disposition_param(&disposition, "name") {
            if let Some(filename) = disposition_param(&disposition, "filename") {
                files.push(MultipartFile {
                    field: name,
                    filename,
                    content_type: {
                        let mime = normalize_mime(&part_content_type);
                        if mime.is_empty() {
                            "application/octet-stream".to_string()
                        } else {
                            mime
                        }
                    },
                    data: data.to_vec(),
                });
            } else {
                fields.push((name, String::from_utf8_lossy(data).into_owned()));
            }
        }
        pos = data_end + after + delimiter.len();
    }
    Ok(Multipart { fields, files })
}

// -- unified media input --------------------------------------------------------

enum MediaInput {
    Json(Value),
    Multipart(Multipart),
}

impl MediaInput {
    /// Raw field as a JSON value either way, so the validators above
    /// share one path (multipart fields arrive as strings).
    fn raw(&self, key: &str) -> Option<Value> {
        match self {
            MediaInput::Json(body) => body.get(key).cloned(),
            MediaInput::Multipart(form) => form.field(key).map(|v| Value::String(v.to_string())),
        }
    }
}

fn read_media_input(headers: &HeaderMap, bytes: &Bytes) -> Parsed<MediaInput> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if content_type
        .trim_start()
        .to_ascii_lowercase()
        .starts_with("multipart/form-data")
    {
        return parse_multipart(bytes, content_type).map(MediaInput::Multipart);
    }
    parse_body(bytes)
        .map(MediaInput::Json)
        .map_err(|msg| MediaError::invalid(msg, "invalid_request"))
}

struct ParsedMedia {
    request: MediaRequest,
    model: Option<String>,
    response_b64: bool,
    webhook_url: Option<String>,
}

fn parse_image_generation(body: &Value) -> Parsed<ParsedMedia> {
    // Validation order matches the reference: prompt, model, n, size,
    // response_format, output_format.
    let prompt = media_prompt(body.get("prompt"))?;
    let model = media_model(body.get("model"))?;
    media_n(body.get("n"))?;
    let size = media_size(body.get("size"))?;
    let response_b64 = media_response_b64(body.get("response_format"))?;
    let output_format = media_output_format(body.get("output_format"))?;
    Ok(ParsedMedia {
        model,
        response_b64,
        webhook_url: None,
        request: MediaRequest {
            kind: MediaKind::Image,
            prompt,
            size,
            seconds: None,
            output_format,
            references: Vec::new(),
        },
    })
}

fn mask_unsupported() -> MediaError {
    MediaError::unsupported(
        "mask is not supported by Muse image edits; describe the edit in prompt instead.",
    )
}

fn parse_image_edit(input: &MediaInput) -> Parsed<ParsedMedia> {
    let references = match input {
        MediaInput::Multipart(form) => {
            if form.has_mask() {
                return Err(mask_unsupported());
            }
            let files = form.reference_files(&["image", "image[]"]);
            if files.len() > MEDIA_MAX_REFERENCES {
                return Err(MediaError::invalid(
                    format!(
                        "At most {MEDIA_MAX_REFERENCES} reference images are supported per request."
                    ),
                    "invalid_request",
                ));
            }
            files
                .iter()
                .enumerate()
                .map(|(index, file)| {
                    reference_from_bytes(
                        file.data.clone(),
                        Some(&file.content_type),
                        Some(&file.filename),
                        index,
                    )
                })
                .collect::<Parsed<Vec<_>>>()?
        }
        MediaInput::Json(body) => {
            if body.get("mask").is_some_and(|v| !value_is_empty(v)) {
                return Err(mask_unsupported());
            }
            references_from_json(body.get("image").or_else(|| body.get("images")))?
        }
    };
    if references.is_empty() {
        return Err(MediaError::invalid(
            "image is required for /v1/images/edits.",
            "invalid_request",
        ));
    }
    let prompt = media_prompt(input.raw("prompt").as_ref())?;
    let model = media_model(input.raw("model").as_ref())?;
    media_n(input.raw("n").as_ref())?;
    let size = media_size(input.raw("size").as_ref())?;
    let response_b64 = media_response_b64(input.raw("response_format").as_ref())?;
    let output_format = media_output_format(input.raw("output_format").as_ref())?;
    Ok(ParsedMedia {
        model,
        response_b64,
        webhook_url: None,
        request: MediaRequest {
            kind: MediaKind::Image,
            prompt,
            size,
            seconds: None,
            output_format,
            references,
        },
    })
}

fn parse_video(input: &MediaInput) -> Parsed<ParsedMedia> {
    let references = match input {
        MediaInput::Multipart(form) => {
            let files =
                form.reference_files(&["input_reference", "input_reference[]", "image", "image[]"]);
            files
                .iter()
                .enumerate()
                .map(|(index, file)| {
                    reference_from_bytes(
                        file.data.clone(),
                        Some(&file.content_type),
                        Some(&file.filename),
                        index,
                    )
                })
                .collect::<Parsed<Vec<_>>>()?
        }
        MediaInput::Json(body) => references_from_json(
            body.get("input_reference")
                .or_else(|| body.get("image"))
                .or_else(|| body.get("images")),
        )?,
    };
    if references.len() > 1 {
        return Err(MediaError::invalid(
            "Videos accept at most one input_reference image.",
            "invalid_request",
        ));
    }
    let prompt = media_prompt(input.raw("prompt").as_ref())?;
    let model = media_model(input.raw("model").as_ref())?;
    media_n(input.raw("n").as_ref())?;
    let size = media_size(input.raw("size").as_ref())?;
    let seconds = media_seconds(input.raw("seconds").as_ref())?;
    let webhook_url = match input
        .raw("webhook_url")
        .or_else(|| input.raw("callback_url"))
    {
        None => None,
        Some(value) if value_is_empty(&value) => None,
        Some(Value::String(url)) => Some(
            validate_webhook_url(&url)
                .map_err(|msg| MediaError::invalid(msg, "invalid_webhook_url"))?,
        ),
        Some(_) => {
            return Err(MediaError::invalid(
                "webhook_url must be a string URL.",
                "invalid_webhook_url",
            ))
        }
    };
    Ok(ParsedMedia {
        model,
        response_b64: false,
        webhook_url,
        request: MediaRequest {
            kind: MediaKind::Video,
            prompt,
            size,
            seconds,
            output_format: None,
            references,
        },
    })
}

// -- media handlers -------------------------------------------------------------

fn media_unavailable() -> Response {
    openai_error_code(
        StatusCode::SERVICE_UNAVAILABLE,
        "media generation is not configured on this server",
        "server_error",
        "media_unavailable",
    )
}

fn require_media(state: &ServerState) -> Result<Arc<dyn MediaEngine>, Response> {
    state.media.clone().ok_or_else(media_unavailable)
}

/// Engine errors map exactly like the chat routes: status passthrough,
/// fixed secret-free message.
fn media_engine_error(error: EngineError) -> Response {
    openai_error(
        status_of(error.status_code),
        error.safe_message(),
        "server_error",
    )
}

/// Absolute URL from a well-formed Host header, else the bare path
/// (relative URLs break strict OpenAI clients less than a forged host).
fn media_url(headers: &HeaderMap, id: &str) -> String {
    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|host| {
            !host.is_empty()
                && host.len() <= 255
                && host
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphanumeric())
                && host
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b':' | b'-'))
        });
    match host {
        Some(host) => format!("http://{host}/v1/media/{id}"),
        None => format!("/v1/media/{id}"),
    }
}

fn pick_asset(assets: Vec<MediaAsset>, kind: MediaKind) -> Option<MediaAsset> {
    let mut fallback = None;
    for asset in assets {
        if asset.kind == kind {
            return Some(asset);
        }
        if fallback.is_none() {
            fallback = Some(asset);
        }
    }
    fallback
}

/// Spend-guard gate: `Some(response)` refuses the generation before
/// any quota is spent (429, fixed secret-free body, no prompt echo).
fn media_spend_gate(state: &ServerState, request: &MediaRequest) -> Option<Response> {
    state.media_guard.admit(request).err().map(|error| {
        openai_error_code(
            StatusCode::TOO_MANY_REQUESTS,
            &error.message(),
            "rate_limit_error",
            error.code(),
        )
    })
}

async fn run_image(state: &ServerState, parsed: ParsedMedia, headers: &HeaderMap) -> Response {
    let engine = match require_media(state) {
        Ok(engine) => engine,
        Err(response) => return response,
    };
    if let Some(response) = media_spend_gate(state, &parsed.request) {
        return response;
    }
    let result = match engine.generate_media(parsed.request).await {
        Ok(result) => result,
        Err(error) => return media_engine_error(error),
    };
    let Some(asset) = pick_asset(result.assets, MediaKind::Image) else {
        return openai_error_code(
            StatusCode::BAD_GATEWAY,
            "Muse did not return a generated image.",
            "api_error",
            "media_not_generated",
        );
    };
    let item = if parsed.response_b64 {
        json!({"b64_json": b64_encode(&asset.data)})
    } else {
        let id = state.media_store.put(&asset);
        json!({"url": media_url(headers, &id)})
    };
    Json(json!({"created": now_secs(), "data": [item]})).into_response()
}

async fn images_generations(
    State(state): State<ServerState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let body = match parse_body(&bytes) {
        Ok(body) => body,
        Err(msg) => {
            return MediaError::invalid(msg, "invalid_request").response();
        }
    };
    let parsed = parse_image_generation(&body);
    match parsed {
        Ok(parsed) => run_image(&state, parsed, &headers).await,
        Err(error) => error.response(),
    }
}

async fn images_edits(
    State(state): State<ServerState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let parsed = read_media_input(&headers, &bytes).and_then(|input| parse_image_edit(&input));
    match parsed {
        Ok(parsed) => run_image(&state, parsed, &headers).await,
        Err(error) => error.response(),
    }
}

fn media_bytes_response(mime_type: &str, filename: &str, data: Vec<u8>) -> Response {
    let mime = normalize_mime(mime_type);
    let content_type = if !mime.is_empty()
        && mime
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'-' | b'+'))
    {
        mime
    } else {
        "application/octet-stream".to_string()
    };
    let safe_name: String = filename
        .chars()
        .map(|c| {
            if matches!(c, '"' | '\\') || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, data.len().to_string())
        .header(
            header::CONTENT_DISPOSITION,
            format!("inline; filename=\"{safe_name}\""),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Body::from(data))
        .expect("media response headers are sanitized")
}

async fn media_get(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    match state.media_store.get(&id) {
        Some(entry) => media_bytes_response(&entry.mime_type, &entry.filename, entry.data),
        None => openai_error_code(
            StatusCode::NOT_FOUND,
            "Media not found or expired.",
            "invalid_request_error",
            "media_not_found",
        ),
    }
}

fn video_object(task: &VideoTask) -> Value {
    let seconds = task.seconds.or(task.actual_seconds);
    let size = task.size.clone().or_else(|| task.actual_size.clone());
    json!({
        "id": task.id,
        "object": "video",
        "model": task.model,
        "status": task.status.as_str(),
        "progress": task.progress,
        "created_at": task.created_at,
        "completed_at": task.completed_at,
        "expires_at": task.expires_at,
        "seconds": seconds.map(|s| s.to_string()),
        "size": size,
        "webhook": {
            "configured": task.webhook_url.is_some(),
            "delivered": task.webhook_delivered,
            "attempts": task.webhook_attempts,
            "last_status": task.webhook_last_status,
        },
        "error": if task.status == VideoStatus::Failed {
            let (message, code) = task.error.clone().unwrap_or_else(|| {
                ("Video generation failed.".to_string(), "video_generation_failed".to_string())
            });
            json!({"message": message, "code": code})
        } else {
            Value::Null
        },
    })
}

fn video_not_found() -> Response {
    openai_error_code(
        StatusCode::NOT_FOUND,
        "Video not found.",
        "invalid_request_error",
        "video_not_found",
    )
}

async fn videos_create(
    State(state): State<ServerState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let parsed = match read_media_input(&headers, &bytes).and_then(|input| parse_video(&input)) {
        Ok(parsed) => parsed,
        Err(error) => return error.response(),
    };
    if let Err(response) = require_media(&state) {
        return response;
    }
    if let Some(response) = media_spend_gate(&state, &parsed.request) {
        return response;
    }
    let task = spawn_video_task(&state, parsed);
    Json(video_object(&task)).into_response()
}

/// Create + spawn a video task; shared by `/v1/videos` and `/v1/tasks`.
/// Callers check `require_media` and the spend guard first. Excess
/// tasks stay `queued` behind the video-slot semaphore; a task deleted
/// while waiting or running never reaches the engine / discards its
/// result, and no webhook fires for a deleted task.
fn spawn_video_task(state: &ServerState, parsed: ParsedMedia) -> VideoTask {
    let engine = state
        .media
        .clone()
        .expect("callers check require_media first");
    let now = now_secs();
    let task = VideoTask {
        id: format!("video_{}", uuid::Uuid::new_v4().simple()),
        model: parsed
            .model
            .clone()
            .unwrap_or_else(|| MODEL_ALIAS.to_string()),
        status: VideoStatus::Queued,
        progress: 0,
        created_at: now,
        completed_at: None,
        expires_at: now + MEDIA_TTL_SECS,
        seconds: parsed.request.seconds,
        size: parsed.request.size.clone(),
        actual_seconds: None,
        actual_size: None,
        media_id: None,
        error: None,
        webhook_url: parsed.webhook_url.clone(),
        webhook_delivered: None,
        webhook_attempts: 0,
        webhook_last_status: None,
    };
    let snapshot = task.clone();
    let task_id = task.id.clone();
    state.video_tasks.create(task);
    let tasks = state.video_tasks.clone();
    let store = state.media_store.clone();
    let slots = state.video_slots.clone();
    let webhook_secret = state.webhook_secret.clone();
    let request = parsed.request;
    tokio::spawn(async move {
        // Excess tasks wait here, still `queued`; a task deleted while
        // waiting never reaches the engine. There is no abort handle
        // for a running generation: deletion discards its result.
        let Ok(_permit) = slots.acquire_owned().await else {
            return;
        };
        if tasks.get(&task_id).is_none() {
            return;
        }
        tasks.update(&task_id, |task| {
            task.status = VideoStatus::InProgress;
            task.progress = 25;
        });
        let outcome = engine.generate_media(request).await;
        match outcome {
            Ok(result) => match pick_asset(result.assets, MediaKind::Video) {
                Some(asset) => {
                    if tasks.get(&task_id).is_none() {
                        return;
                    }
                    let media_id = store.put(&asset);
                    let actual_seconds = asset
                        .duration_ms
                        .map(|ms| ((ms as f64 / 1000.0).round() as u32).max(1));
                    let actual_size = match (asset.width, asset.height) {
                        (Some(w), Some(h)) => Some(format!("{w}x{h}")),
                        _ => None,
                    };
                    tasks.update(&task_id, |task| {
                        task.media_id = Some(media_id);
                        task.actual_seconds = actual_seconds;
                        task.actual_size = actual_size;
                        task.status = VideoStatus::Completed;
                        task.progress = 100;
                        task.completed_at = Some(now_secs());
                        task.expires_at = now_secs() + MEDIA_TTL_SECS;
                    });
                }
                None => {
                    tasks.update(&task_id, |task| {
                        task.status = VideoStatus::Failed;
                        task.progress = 100;
                        task.completed_at = Some(now_secs());
                        task.error = Some((
                            "Muse did not return a generated video.".to_string(),
                            "media_not_generated".to_string(),
                        ));
                    });
                }
            },
            Err(error) => {
                tasks.update(&task_id, |task| {
                    task.status = VideoStatus::Failed;
                    task.progress = 100;
                    task.completed_at = Some(now_secs());
                    task.error = Some((
                        error.safe_message().to_string(),
                        "video_generation_failed".to_string(),
                    ));
                });
            }
        }
        fire_task_webhook(tasks.clone(), webhook_secret, task_id.clone());
    });
    snapshot
}

async fn videos_list(State(state): State<ServerState>) -> Json<Value> {
    let data: Vec<Value> = state.video_tasks.list().iter().map(video_object).collect();
    Json(json!({"object": "list", "data": data}))
}

async fn videos_get(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    match state.video_tasks.get(&id) {
        Some(task) => Json(video_object(&task)).into_response(),
        None => video_not_found(),
    }
}

async fn videos_content(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    let Some(task) = state.video_tasks.get(&id) else {
        return video_not_found();
    };
    match task.status {
        VideoStatus::Failed => {
            let (message, code) = task.error.clone().unwrap_or_else(|| {
                (
                    "Video generation failed.".to_string(),
                    "video_generation_failed".to_string(),
                )
            });
            openai_error_code(StatusCode::CONFLICT, &message, "api_error", &code)
        }
        VideoStatus::Completed => match task
            .media_id
            .as_deref()
            .and_then(|media_id| state.media_store.get(media_id))
        {
            Some(entry) => media_bytes_response(&entry.mime_type, &entry.filename, entry.data),
            None => openai_error_code(
                StatusCode::GONE,
                "Generated video has expired.",
                "invalid_request_error",
                "media_expired",
            ),
        },
        VideoStatus::Queued | VideoStatus::InProgress => openai_error_code(
            StatusCode::CONFLICT,
            "Video is still generating; poll GET /v1/videos/:id first.",
            "invalid_request_error",
            "video_not_ready",
        ),
    }
}

async fn videos_delete(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    match state.video_tasks.remove(&id) {
        Some(task) => {
            if let Some(media_id) = &task.media_id {
                state.media_store.remove(media_id);
            }
            Json(json!({"id": task.id, "object": "video.deleted", "deleted": true})).into_response()
        }
        None => video_not_found(),
    }
}

// -- tasks: video task API + terminal webhook (panel.rs) --------------------
//
// Shape inspired by lynbyte/muse-gateway (MIT), reimplemented: POST
// creates a video task, GET polls it, and a terminal webhook callback
// (`task.completed` / `task.failed`) fires when generation ends. The
// OpenAI-shaped `/v1/videos` surface above is unchanged and shares the
// same task store, so an id from either surface polls on both. The
// webhook URL is stored in memory only: it is never echoed (only
// configured/delivered/attempts/last_status) and never logged.

fn task_object(task: &VideoTask) -> Value {
    let mut object = video_object(task);
    if let Some(map) = object.as_object_mut() {
        map.insert("object".to_string(), json!("task"));
        map.insert("type".to_string(), json!("video"));
        map.insert("video_id".to_string(), json!(task.id));
        map.insert(
            "poll_url".to_string(),
            json!(format!("/v1/tasks/{}", task.id)),
        );
        map.insert(
            "content_url".to_string(),
            json!(format!("/v1/videos/{}/content", task.id)),
        );
    }
    object
}

fn task_not_found() -> Response {
    openai_error_code(
        StatusCode::NOT_FOUND,
        "Task not found.",
        "invalid_request_error",
        "task_not_found",
    )
}

/// Fire the terminal webhook for a finished task, if one was given.
/// Delivery runs in its own spawn; the outcome is recorded back on the
/// task (attempts/last status only, never the URL).
fn fire_task_webhook(tasks: VideoTasks, secret: Option<Arc<str>>, task_id: String) {
    let Some(task) = tasks.get(&task_id) else {
        return;
    };
    let (Some(url), event) = (
        task.webhook_url.clone(),
        match task.status {
            VideoStatus::Completed => "task.completed",
            VideoStatus::Failed => "task.failed",
            VideoStatus::Queued | VideoStatus::InProgress => return,
        },
    ) else {
        return;
    };
    let payload = json!({
        "event": event,
        "task": task_object(&task),
    });
    tokio::spawn(async move {
        let outcome = deliver_webhook(&url, &payload, secret.as_deref(), event).await;
        tasks.update(&task_id, |task| {
            task.webhook_delivered = Some(outcome.delivered);
            task.webhook_attempts = outcome.attempts;
            task.webhook_last_status = outcome.last_status;
        });
    });
}

async fn tasks_create(
    State(state): State<ServerState>,
    headers: HeaderMap,
    bytes: Bytes,
) -> Response {
    let parsed = match read_media_input(&headers, &bytes).and_then(|input| {
        if let Some(kind) = input.raw("type") {
            if !value_is_empty(&kind) && kind.as_str() != Some("video") {
                return Err(MediaError::unsupported(
                    "only type \"video\" tasks are supported.",
                ));
            }
        }
        parse_video(&input)
    }) {
        Ok(parsed) => parsed,
        Err(error) => return error.response(),
    };
    if let Err(response) = require_media(&state) {
        return response;
    }
    if let Some(response) = media_spend_gate(&state, &parsed.request) {
        return response;
    }
    let task = spawn_video_task(&state, parsed);
    (StatusCode::ACCEPTED, Json(task_object(&task))).into_response()
}

async fn tasks_list(State(state): State<ServerState>) -> Json<Value> {
    let data: Vec<Value> = state.video_tasks.list().iter().map(task_object).collect();
    Json(json!({"object": "list", "data": data}))
}

async fn tasks_get(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    match state.video_tasks.get(&id) {
        Some(task) => Json(task_object(&task)).into_response(),
        None => task_not_found(),
    }
}

async fn tasks_delete(State(state): State<ServerState>, Path(id): Path<String>) -> Response {
    match state.video_tasks.remove(&id) {
        Some(task) => {
            if let Some(media_id) = &task.media_id {
                state.media_store.remove(media_id);
            }
            Json(json!({"id": task.id, "object": "task.deleted", "deleted": true})).into_response()
        }
        None => task_not_found(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Chunk, FakeEngine, FakeMediaEngine, MediaAsset, MediaKind};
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
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache, no-transform");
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
        assert_eq!(value["data"].as_array().unwrap().len(), 2);
        assert_eq!(value["data"][1]["id"], "muse-spark-1.3");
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
    async fn proxy_health_metrics_flows_replay() {
        let app = app(FakeEngine::text("hello"));
        let body = r#"{"stream":true,"messages":[{"role":"user","content":"hi"}]}"#;
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("x-request-id", "gatewayflow1")
            .body(Body::from(body))
            .unwrap();
        let (status, headers, _) = send(app.clone(), req).await;
        assert_eq!(headers["x-flow-id"], "gatewayflow1");
        assert_eq!(status, StatusCode::OK);
        for (path, needle) in [
            ("/healthz", "breaker"),
            ("/metrics", "muse_proxy_requests_total"),
            ("/v1/flows", "chunk_kinds"),
        ] {
            let req = HttpRequest::builder()
                .uri(path)
                .body(Body::empty())
                .unwrap();
            let (status, _, text) = send(app.clone(), req).await;
            assert_eq!(status, StatusCode::OK, "{path}");
            assert!(text.contains(needle), "{path}: {text}");
            assert!(!text.contains("content"), "flow must be redacted: {text}");
        }
        let req = HttpRequest::builder()
            .uri("/v1/flows")
            .body(Body::empty())
            .unwrap();
        let (_, _, text) = send(app.clone(), req).await;
        let value: Value = serde_json::from_str(&text).unwrap();
        let id = value["flows"][0]["id"].as_str().unwrap().to_string();
        assert_eq!(id, "gatewayflow1", "turn flow id == HTTP flow id");
        let req = HttpRequest::builder()
            .method("POST")
            .uri(format!("/v1/flows/{id}/replay"))
            .body(Body::empty())
            .unwrap();
        let (status, _, text) = send(app, req).await;
        assert_eq!(status, StatusCode::OK);
        assert!(text.contains("replay"), "{text}");
    }

    #[tokio::test]
    async fn gateway_endpoints_follow_admin_scopes() {
        let state = ServerState::with_admin_key_scopes(
            Arc::new(FakeEngine::text("hello")),
            Some("test-key".to_string()),
            Some("models,chat"),
        );
        for path in ["/healthz", "/metrics", "/v1/flows"] {
            let req = HttpRequest::builder()
                .uri(path)
                .body(Body::empty())
                .unwrap();
            let (status, _, _) = send(router(state.clone()), req).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path} unauthenticated");
            let req = HttpRequest::builder()
                .uri(path)
                .header("authorization", "Bearer test-key")
                .body(Body::empty())
                .unwrap();
            let (status, _, text) = send(router(state.clone()), req).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{path} with models,chat key: {text}"
            );
            assert!(!text.contains("test-key"));
        }
    }

    struct FlakyEngine {
        calls: std::sync::atomic::AtomicUsize,
    }
    #[async_trait::async_trait]
    impl crate::types::ChatEngine for FlakyEngine {
        async fn stream(
            &self,
            _req: ChatRequest,
        ) -> Result<crate::types::ChunkStream, EngineError> {
            if self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                == 0
            {
                return Err(EngineError::unavailable());
            }
            Ok(Box::pin(futures::stream::iter(vec![
                Ok(Chunk::text_delta("hi")),
                Ok(Chunk::final_text("hi")),
            ])))
        }
    }

    #[tokio::test]
    async fn retry_only_pre_accept_503() {
        let engine = Arc::new(FlakyEngine {
            calls: std::sync::atomic::AtomicUsize::new(0),
        });
        let app = router(ServerState::new(engine.clone()));
        let (status, _, text) = send(
            app.clone(),
            post("/v1/chat/completions", r#"{"stream":false,"messages":[]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        assert!(text.contains("hi"));
        assert_eq!(engine.calls.load(std::sync::atomic::Ordering::Relaxed), 2);
        let req = HttpRequest::builder()
            .uri("/metrics")
            .body(Body::empty())
            .unwrap();
        let (_, _, text) = send(app, req).await;
        assert!(text.contains("muse_proxy_retries_total 1"), "{text}");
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

    // -- media ----------------------------------------------------------------

    fn media_state() -> ServerState {
        ServerState::new(Arc::new(FakeEngine::text("x")))
            .with_media(Arc::new(FakeMediaEngine::default()))
    }

    fn media_app() -> Router {
        router(media_state())
    }

    async fn send_raw(app: Router, req: HttpRequest<Body>) -> (StatusCode, HeaderMap, Vec<u8>) {
        let response = app.oneshot(req).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, bytes.to_vec())
    }

    fn get_req(path: &str) -> HttpRequest<Body> {
        HttpRequest::builder()
            .uri(path)
            .body(Body::empty())
            .unwrap()
    }

    fn json_of(bytes: &[u8]) -> Value {
        serde_json::from_slice(bytes).unwrap()
    }

    fn fake_png() -> Vec<u8> {
        FakeMediaEngine::default().asset.data
    }

    #[tokio::test]
    async fn media_spend_guard_opt_in_cap_and_duplicate() {
        use crate::spend_guard::MediaSpendGuardConfig;
        use std::time::Duration;
        let state = media_state().with_media_spend_guard(MediaSpendGuardConfig {
            enabled: true,
            max_attempts: 2,
            repeat_window: Duration::from_secs(900),
        });
        let app = router(state);
        // First image admitted.
        let (status, _, _) = send_raw(
            app.clone(),
            post("/v1/images/generations", r#"{"prompt":"a cat"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // Identical repeat refused before spending, attempt not consumed.
        let (status, _, bytes) = send_raw(
            app.clone(),
            post("/v1/images/generations", r#"{"prompt":"a  cat"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(
            json_of(&bytes)["error"]["code"],
            "media_spend_guard_duplicate"
        );
        // A video with a different prompt takes the second attempt...
        let (status, _, _) = send_raw(
            app.clone(),
            post("/v1/videos", r#"{"prompt":"a dog running"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        // ...and the per-process cap refuses the third generation.
        let (status, _, bytes) = send_raw(
            app.clone(),
            post("/v1/images/generations", r#"{"prompt":"a bird"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(json_of(&bytes)["error"]["code"], "media_spend_cap_exceeded");
        // Reads are never gated.
        let (status, _, _) = send_raw(app, get_req("/v1/videos")).await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn image_generations_b64_url_and_media_get() {
        let app = media_app();
        // b64_json round-trips the fake PNG bytes exactly.
        let (status, _, bytes) = send_raw(
            app.clone(),
            post(
                "/v1/images/generations",
                r#"{"prompt":"a cat","size":"1024x1024","output_format":"png","response_format":"b64_json"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let value = json_of(&bytes);
        assert!(value["created"].as_u64().is_some());
        let encoded = value["data"][0]["b64_json"].as_str().unwrap();
        assert_eq!(decode_base64(encoded, 0).unwrap(), fake_png());

        // Default url form: absolute from a valid Host, then GET serves
        // the same bytes with the media headers.
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/images/generations")
            .header("content-type", "application/json")
            .header("host", "example.test:8765")
            .body(Body::from(r#"{"prompt":"a cat"}"#.to_string()))
            .unwrap();
        let (status, _, bytes) = send_raw(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        let url = json_of(&bytes)["data"][0]["url"]
            .as_str()
            .unwrap()
            .to_string();
        let path = url
            .strip_prefix("http://example.test:8765")
            .unwrap_or_else(|| panic!("unexpected url {url}"))
            .to_string();
        assert!(path.starts_with("/v1/media/media_"), "{path}");
        let (status, headers, bytes) = send_raw(app.clone(), get_req(&path)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, fake_png());
        assert_eq!(headers[header::CONTENT_TYPE], "image/png");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert!(headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .starts_with("inline; filename="));

        // A Host outside the safe charset falls back to the bare path.
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/images/generations")
            .header("content-type", "application/json")
            .header("host", "evil host!")
            .body(Body::from(r#"{"prompt":"a cat"}"#.to_string()))
            .unwrap();
        let (status, _, bytes) = send_raw(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        let value = json_of(&bytes);
        let url = value["data"][0]["url"].as_str().unwrap();
        assert!(url.starts_with("/v1/media/media_"), "{url}");

        let (status, _, bytes) = send_raw(app, get_req("/v1/media/media_nope")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json_of(&bytes)["error"]["code"], "media_not_found");
    }

    #[tokio::test]
    async fn image_edits_json_and_multipart() {
        let app = media_app();
        let data_url = format!("data:image/png;base64,{}", b64_encode(&fake_png()));
        // JSON data URL, object form, and bare base64 all work.
        for image in [
            json!(data_url),
            json!({"image_url": {"url": data_url}}),
            json!({"data": b64_encode(&fake_png()), "mime_type": "image/png"}),
            json!([data_url]),
        ] {
            let body = json!({
                "prompt": "make it blue",
                "image": image,
                "response_format": "b64_json",
            })
            .to_string();
            let (status, _, bytes) = send_raw(app.clone(), post("/v1/images/edits", &body)).await;
            assert_eq!(
                status,
                StatusCode::OK,
                "{}",
                String::from_utf8_lossy(&bytes)
            );
            assert!(json_of(&bytes)["data"][0]["b64_json"].is_string());
        }
        // Remote URLs are never fetched; mask and missing image reject.
        for (body, code) in [
            (
                json!({"prompt": "x", "image": "https://example.test/a.png"}),
                "invalid_image",
            ),
            (
                json!({"prompt": "x", "image": {"url": "http://example.test/a.png"}}),
                "invalid_image",
            ),
            (
                json!({"prompt": "x", "image": data_url, "mask": data_url}),
                "unsupported_parameter",
            ),
            (json!({"prompt": "x"}), "invalid_request"),
            (
                json!({"prompt": "x", "image": "data:image/svg+xml;base64,PHN2Zz48L3N2Zz4="}),
                "invalid_image",
            ),
        ] {
            let (status, _, bytes) =
                send_raw(app.clone(), post("/v1/images/edits", &body.to_string())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(json_of(&bytes)["error"]["code"], code, "{body}");
        }

        // Multipart: text fields + one image file.
        let boundary = "----bridge-test-boundary";
        let mut body: Vec<u8> = Vec::new();
        let part = |body: &mut Vec<u8>, headers: &str, data: &[u8]| {
            body.extend_from_slice(format!("--{boundary}\r\n{headers}\r\n\r\n").as_bytes());
            body.extend_from_slice(data);
            body.extend_from_slice(b"\r\n");
        };
        part(
            &mut body,
            "Content-Disposition: form-data; name=\"prompt\"",
            b"make it blue",
        );
        part(
            &mut body,
            "Content-Disposition: form-data; name=\"response_format\"",
            b"b64_json",
        );
        part(
            &mut body,
            "Content-Disposition: form-data; name=\"image\"; filename=\"ref.png\"\r\nContent-Type: image/png",
            &fake_png(),
        );
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/images/edits")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let (status, _, bytes) = send_raw(app.clone(), req).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        assert!(json_of(&bytes)["data"][0]["b64_json"].is_string());

        // Multipart mask file and missing image reject; garbage body too.
        let mut body: Vec<u8> = Vec::new();
        part(
            &mut body,
            "Content-Disposition: form-data; name=\"prompt\"",
            b"x",
        );
        part(
            &mut body,
            "Content-Disposition: form-data; name=\"mask\"; filename=\"m.png\"\r\nContent-Type: image/png",
            &fake_png(),
        );
        body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/images/edits")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let (status, _, bytes) = send_raw(app.clone(), req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json_of(&bytes)["error"]["code"], "unsupported_parameter");

        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/images/edits")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from("no boundaries here".to_string()))
            .unwrap();
        let (status, _, bytes) = send_raw(app, req).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json_of(&bytes)["error"]["code"], "invalid_multipart");
    }

    /// Media engine that takes a beat, so queued/in_progress and the
    /// 409 not-ready path are observable deterministically.
    struct SlowMediaEngine;

    #[async_trait::async_trait]
    impl MediaEngine for SlowMediaEngine {
        async fn generate_media(
            &self,
            _req: MediaRequest,
        ) -> Result<crate::types::MediaResult, EngineError> {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            Ok(crate::types::MediaResult {
                assets: vec![MediaAsset {
                    kind: MediaKind::Video,
                    mime_type: "video/mp4".to_string(),
                    filename: "video.mp4".to_string(),
                    data: b"fake-mp4-bytes".to_vec(),
                    width: Some(1280),
                    height: Some(720),
                    duration_ms: Some(4000),
                }],
                text: String::new(),
            })
        }
    }

    async fn poll_video(app: &Router, id: &str) -> Value {
        for _ in 0..200 {
            let (status, _, bytes) =
                send_raw(app.clone(), get_req(&format!("/v1/videos/{id}"))).await;
            assert_eq!(status, StatusCode::OK);
            let value = json_of(&bytes);
            if value["status"] == "completed" || value["status"] == "failed" {
                return value;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("video {id} never finished");
    }

    #[tokio::test]
    async fn videos_full_lifecycle() {
        let state =
            ServerState::new(Arc::new(FakeEngine::text("x"))).with_media(Arc::new(SlowMediaEngine));
        let app = router(state);
        let (status, _, bytes) = send_raw(
            app.clone(),
            post(
                "/v1/videos",
                r#"{"prompt":"a cat runs","seconds":4,"size":"1280x720"}"#,
            ),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let created = json_of(&bytes);
        let id = created["id"].as_str().unwrap().to_string();
        assert!(id.starts_with("video_"), "{id}");
        assert!(!id.contains('-'), "{id}");
        assert_eq!(created["object"], "video");
        assert_eq!(created["status"], "queued");
        assert_eq!(created["progress"], 0);
        assert_eq!(created["seconds"], "4");
        assert_eq!(created["size"], "1280x720");
        assert_eq!(created["completed_at"], Value::Null);
        assert_eq!(created["error"], Value::Null);

        // Content before completion is a 409, not empty bytes.
        let (status, _, bytes) =
            send_raw(app.clone(), get_req(&format!("/v1/videos/{id}/content"))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(json_of(&bytes)["error"]["code"], "video_not_ready");

        let done = poll_video(&app, &id).await;
        assert_eq!(done["status"], "completed", "{done}");
        assert_eq!(done["progress"], 100);
        assert!(done["completed_at"].as_u64().is_some());
        assert!(done["expires_at"].as_u64().is_some());

        let (status, headers, bytes) =
            send_raw(app.clone(), get_req(&format!("/v1/videos/{id}/content"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(bytes, b"fake-mp4-bytes");
        assert_eq!(headers[header::CONTENT_TYPE], "video/mp4");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        assert_eq!(headers[header::CACHE_CONTROL], "no-store");

        let (status, _, bytes) = send_raw(app.clone(), get_req("/v1/videos")).await;
        assert_eq!(status, StatusCode::OK);
        let list = json_of(&bytes);
        assert_eq!(list["object"], "list");
        assert!(list["data"]
            .as_array()
            .unwrap()
            .iter()
            .any(|task| task["id"] == id));

        let req = HttpRequest::builder()
            .method("DELETE")
            .uri(format!("/v1/videos/{id}"))
            .body(Body::empty())
            .unwrap();
        let (status, _, bytes) = send_raw(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            json_of(&bytes),
            json!({"id": id, "object": "video.deleted", "deleted": true})
        );
        let (status, _, bytes) = send_raw(app.clone(), get_req(&format!("/v1/videos/{id}"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json_of(&bytes)["error"]["code"], "video_not_found");
        let (status, _, _) = send_raw(app, get_req(&format!("/v1/videos/{id}/content"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn videos_failed_engine_and_multipart_reference() {
        let state = ServerState::new(Arc::new(FakeEngine::text("x")))
            .with_media(Arc::new(FakeMediaEngine::failing(502)));
        let app = router(state);
        // Multipart create with one input_reference image.
        let boundary = "----bridge-video-boundary";
        let mut body: Vec<u8> = Vec::new();
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\nanimate\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"seconds\"\r\n\r\n5\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"input_reference\"; filename=\"ref.png\"\r\nContent-Type: image/png\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(&fake_png());
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/videos")
            .header(
                "content-type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .body(Body::from(body))
            .unwrap();
        let (status, _, bytes) = send_raw(app.clone(), req).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&bytes)
        );
        let id = json_of(&bytes)["id"].as_str().unwrap().to_string();
        let done = poll_video(&app, &id).await;
        assert_eq!(done["status"], "failed", "{done}");
        assert_eq!(done["progress"], 100);
        assert_eq!(done["error"]["code"], "video_generation_failed");
        assert_eq!(done["seconds"], "5");
        let (status, _, bytes) = send_raw(app, get_req(&format!("/v1/videos/{id}/content"))).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(json_of(&bytes)["error"]["code"], "video_generation_failed");
    }

    #[tokio::test]
    async fn media_validation_errors() {
        let app = media_app();
        let long_prompt = "a".repeat(8001);
        let cases: Vec<(&str, Value, &str)> = vec![
            ("/v1/images/generations", json!({}), "invalid_request"),
            (
                "/v1/images/generations",
                json!({"prompt": "  "}),
                "invalid_request",
            ),
            (
                "/v1/images/generations",
                json!({"prompt": long_prompt}),
                "invalid_request",
            ),
            (
                "/v1/images/generations",
                json!({"prompt": "x", "n": 2}),
                "unsupported_parameter",
            ),
            (
                "/v1/images/generations",
                json!({"prompt": "x", "size": "32x32"}),
                "invalid_size",
            ),
            (
                "/v1/images/generations",
                json!({"prompt": "x", "size": "8192x8192"}),
                "invalid_size",
            ),
            (
                "/v1/images/generations",
                json!({"prompt": "x", "size": "big"}),
                "invalid_size",
            ),
            (
                "/v1/images/generations",
                json!({"prompt": "x", "output_format": "gif"}),
                "unsupported_parameter",
            ),
            (
                "/v1/images/generations",
                json!({"prompt": "x", "response_format": "xml"}),
                "unsupported_parameter",
            ),
            (
                "/v1/videos",
                json!({"prompt": "x", "seconds": 0}),
                "invalid_seconds",
            ),
            (
                "/v1/videos",
                json!({"prompt": "x", "seconds": 31}),
                "invalid_seconds",
            ),
            (
                "/v1/videos",
                json!({"prompt": "x", "seconds": "abc"}),
                "invalid_seconds",
            ),
            (
                "/v1/videos",
                json!({"prompt": "x", "size": "16x16"}),
                "invalid_size",
            ),
        ];
        for (path, body, code) in cases {
            let (status, _, bytes) = send_raw(app.clone(), post(path, &body.to_string())).await;
            assert_eq!(
                status,
                StatusCode::BAD_REQUEST,
                "{path} {body}: {}",
                String::from_utf8_lossy(&bytes)
            );
            assert_eq!(json_of(&bytes)["error"]["code"], code, "{path} {body}");
        }
        // size auto and n=1 are accepted; >8 references and >1 video
        // reference are not.
        let (status, _, _) = send_raw(
            app.clone(),
            post(
                "/v1/images/generations",
                r#"{"prompt":"x","n":1,"size":"auto","response_format":"b64_json"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let data_url = format!("data:image/png;base64,{}", b64_encode(&fake_png()));
        let many = json!({"prompt": "x", "image": vec![data_url.clone(); 9]});
        let (status, _, bytes) =
            send_raw(app.clone(), post("/v1/images/edits", &many.to_string())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json_of(&bytes)["error"]["code"], "invalid_request");
        let two = json!({"prompt": "x", "input_reference": [data_url.clone(), data_url]});
        let (status, _, bytes) = send_raw(app, post("/v1/videos", &two.to_string())).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json_of(&bytes)["error"]["code"], "invalid_request");
    }

    #[tokio::test]
    async fn media_auth_scopes_unavailable_and_models_alias() {
        // A models-only key reads models but not media (chat class).
        let state = ServerState::with_admin_key_scopes(
            Arc::new(FakeEngine::text("x")),
            Some("test-key".to_string()),
            Some("models"),
        )
        .with_media(Arc::new(FakeMediaEngine::default()));
        let app = router(state);
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/images/generations")
            .header("authorization", "Bearer test-key")
            .header("content-type", "application/json")
            .body(Body::from(r#"{"prompt":"x"}"#.to_string()))
            .unwrap();
        let (status, _, _) = send_raw(app.clone(), req).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let req = HttpRequest::builder()
            .uri("/v1/media/media_x")
            .header("authorization", "Bearer test-key")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send_raw(app.clone(), req).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let req = HttpRequest::builder()
            .uri("/v1/videos")
            .header("authorization", "Bearer test-key")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send_raw(app.clone(), req).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let req = HttpRequest::builder()
            .uri("/v1/models/muse-spark-1.3")
            .header("authorization", "Bearer test-key")
            .body(Body::empty())
            .unwrap();
        let (status, _, bytes) = send_raw(app, req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&bytes)["id"], "muse-spark-1.3");
        assert_eq!(json_of(&bytes)["object"], "model");

        // A chat key creates media; no key configured = open surface.
        let state = ServerState::with_admin_key_scopes(
            Arc::new(FakeEngine::text("x")),
            Some("test-key".to_string()),
            Some("chat"),
        )
        .with_media(Arc::new(FakeMediaEngine::default()));
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/images/generations")
            .header("authorization", "Bearer test-key")
            .header("content-type", "application/json")
            .body(Body::from(
                r#"{"prompt":"x","response_format":"b64_json"}"#.to_string(),
            ))
            .unwrap();
        let (status, _, _) = send_raw(router(state), req).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = send_raw(
            media_app(),
            post(
                "/v1/images/generations",
                r#"{"prompt":"x","response_format":"b64_json"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK);

        // No media engine: creation is 503 media_unavailable, reads of
        // the empty stores still answer.
        let app = self::app(FakeEngine::text("x"));
        for path in ["/v1/images/generations", "/v1/images/edits", "/v1/videos"] {
            let body = if path.ends_with("edits") {
                json!({
                    "prompt": "x",
                    "image": format!("data:image/png;base64,{}", b64_encode(&fake_png())),
                })
                .to_string()
            } else {
                r#"{"prompt":"x"}"#.to_string()
            };
            let (status, _, bytes) = send_raw(app.clone(), post(path, &body)).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{path}");
            assert_eq!(json_of(&bytes)["error"]["code"], "media_unavailable");
        }
        let (status, _, bytes) = send_raw(app.clone(), get_req("/v1/videos")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&bytes)["data"], json!([]));

        // Models list carries both ids; any id resolves to an object
        // (reference-gateway parity).
        let (status, _, bytes) = send_raw(app.clone(), get_req("/v1/models")).await;
        assert_eq!(status, StatusCode::OK);
        let list = json_of(&bytes);
        let ids: Vec<&str> = list["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|model| model["id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, vec!["muse", "muse-spark-1.3"]);
        for id in ["muse", "muse-spark-1.3", "anything-else"] {
            let (status, _, bytes) =
                send_raw(app.clone(), get_req(&format!("/v1/models/{id}"))).await;
            assert_eq!(status, StatusCode::OK, "{id}");
            assert_eq!(json_of(&bytes)["id"], id);
            assert_eq!(json_of(&bytes)["object"], "model");
        }
    }

    // -- panel + tasks -------------------------------------------------------

    /// Candidate replies in order; a judge prompt (recognizable by its
    /// instruction) gets a fixed JSON verdict picking candidate 1.
    struct ScriptedEngine {
        replies: Mutex<VecDeque<String>>,
    }

    impl ScriptedEngine {
        fn new(replies: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                replies: Mutex::new(replies.iter().map(|r| r.to_string()).collect()),
            })
        }
    }

    #[async_trait::async_trait]
    impl ChatEngine for ScriptedEngine {
        async fn stream(&self, req: ChatRequest) -> Result<ChunkStream, EngineError> {
            assert!(
                req.session_id.is_none(),
                "panel must not invent session ids"
            );
            assert!(
                req.user.as_deref().is_some_and(|u| u.starts_with("panel-")),
                "panel identity rides in user"
            );
            assert!(!req.dedicated_ok);
            let prompt = req
                .messages
                .iter()
                .filter_map(|m| m.get("content").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            let text = if prompt.contains("judge of a best-of-N panel") {
                "{\"scores\":[{\"index\":0,\"score\":4},{\"index\":1,\"score\":9}],\
                 \"winner_index\":1,\"reasoning\":\"second is better\",\
                 \"revision_notes\":\"tighten it\"}"
                    .to_string()
            } else {
                self.replies
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| "extra".to_string())
            };
            Ok(Box::pin(stream::iter(vec![
                Ok(Chunk::text_delta(text.clone())),
                Ok(Chunk::final_text(text)),
            ])))
        }
    }

    #[tokio::test]
    async fn panel_best_of_n_with_judge_single_account_by_default() {
        let engine = ScriptedEngine::new(&["first answer", "second answer"]);
        let app = router(ServerState::new(engine));
        let (status, _, bytes) =
            send_raw(app.clone(), post("/v1/panel", r#"{"prompt":"q?","n":2}"#)).await;
        assert_eq!(status, StatusCode::OK);
        let value = json_of(&bytes);
        assert_eq!(value["object"], "panel");
        assert_eq!(value["multi_account"], false);
        assert_eq!(value["candidates"][0]["content"], "first answer");
        assert_eq!(value["candidates"][0]["account"], Value::Null);
        assert_eq!(value["candidates"][1]["content"], "second answer");
        assert_eq!(value["judge"]["winner_index"], 1);
        assert_eq!(value["judge"]["scores"][1]["score"], 9.0);
        assert_eq!(value["judge"]["source"], "judge");
        assert_eq!(value["winner"]["content"], "second answer");

        // Asking for accounts while multi-account is off: clear 409,
        // never a silent single-account fake.
        let (status, _, bytes) = send_raw(
            app.clone(),
            post("/v1/panel", r#"{"prompt":"q?","n":2,"accounts":["a","b"]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(json_of(&bytes)["error"]["code"], "multi_account_disabled");

        // Bounds + alias route.
        let (status, _, _) =
            send_raw(app.clone(), post("/v1/panel", r#"{"prompt":"q","n":9}"#)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, bytes) = send_raw(
            app,
            post("/v1/best-of-n", r#"{"prompt":"q?","n":1,"judge":false}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&bytes)["judge"], Value::Null);
    }

    #[tokio::test]
    async fn panel_multi_account_only_when_enabled_and_injected() {
        let state = ServerState::new(ScriptedEngine::new(&[]))
            .with_panel_config(PanelConfig {
                multi_account: true,
            })
            .with_panel_accounts(vec![
                (
                    "a".to_string(),
                    ScriptedEngine::new(&["from a"]) as Arc<dyn ChatEngine>,
                ),
                (
                    "b".to_string(),
                    ScriptedEngine::new(&["from b"]) as Arc<dyn ChatEngine>,
                ),
            ]);
        let app = router(state);
        let (status, _, bytes) = send_raw(
            app.clone(),
            post("/v1/panel", r#"{"prompt":"q?","n":2,"accounts":["a","b"]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let value = json_of(&bytes);
        assert_eq!(value["multi_account"], true);
        assert_eq!(value["candidates"][0]["account"], "a");
        assert_eq!(value["candidates"][0]["content"], "from a");
        assert_eq!(value["candidates"][1]["account"], "b");
        assert_eq!(value["candidates"][1]["content"], "from b");
        assert_eq!(value["winner"]["index"], 1);

        let (status, _, bytes) = send_raw(
            app,
            post("/v1/panel", r#"{"prompt":"q?","n":1,"accounts":["nope"]}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json_of(&bytes)["error"]["code"], "unknown_account");
    }

    #[tokio::test]
    async fn panel_and_tasks_require_chat_scope() {
        let state = ServerState::with_admin_key_scopes(
            Arc::new(FakeEngine::text("x")),
            Some("test-key".to_string()),
            Some("models"),
        )
        .with_media(Arc::new(FakeMediaEngine::default()));
        let app = router(state);
        for path in ["/v1/panel", "/v1/tasks"] {
            let req = HttpRequest::builder()
                .method("POST")
                .uri(path)
                .header("content-type", "application/json")
                .header("authorization", "Bearer test-key")
                .body(Body::from(r#"{"prompt":"q"}"#.to_string()))
                .unwrap();
            let (status, _, _) = send_raw(app.clone(), req).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
            let (status, _, _) = send_raw(app.clone(), post(path, r#"{"prompt":"q"}"#)).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{path}");
        }
    }

    #[tokio::test]
    async fn video_task_api_with_signed_terminal_webhook() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Local webhook receiver: capture one request, answer 200.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = tokio::sync::oneshot::channel::<String>();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut buf = vec![0u8; 16384];
            let mut read = 0;
            loop {
                let n = socket.read(&mut buf[read..]).await.unwrap();
                if n == 0 {
                    break;
                }
                read += n;
                let text = String::from_utf8_lossy(&buf[..read]).to_string();
                if let Some(split) = text.find("\r\n\r\n") {
                    let length: usize = text[..split]
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|v| v.trim().parse().ok())
                        })
                        .unwrap_or(0);
                    if read >= split + 4 + length {
                        break;
                    }
                }
            }
            let _ = tx.send(String::from_utf8_lossy(&buf[..read]).to_string());
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok")
                .await;
        });

        let state = media_state().with_webhook_secret(Some("hook-secret".to_string()));
        let app = router(state);
        let webhook_url = format!("http://127.0.0.1:{port}/hook?token=abc");
        let body = json!({
            "type": "video",
            "prompt": "a cat surfing",
            "seconds": 5,
            "webhook_url": webhook_url,
        })
        .to_string();
        let (status, _, bytes) = send_raw(app.clone(), post("/v1/tasks", &body)).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        let created = json_of(&bytes);
        assert_eq!(created["object"], "task");
        assert_eq!(created["type"], "video");
        assert_eq!(created["webhook"]["configured"], true);
        // The webhook URL (with its token) is never echoed back.
        assert!(!String::from_utf8_lossy(&bytes).contains("token=abc"));
        let id = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["poll_url"], format!("/v1/tasks/{id}"));

        // Poll until completed AND webhook delivery recorded.
        let mut task = Value::Null;
        for _ in 0..100 {
            let (status, _, bytes) =
                send_raw(app.clone(), get_req(&format!("/v1/tasks/{id}"))).await;
            assert_eq!(status, StatusCode::OK);
            task = json_of(&bytes);
            if task["status"] == "completed" && task["webhook"]["delivered"] == true {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(task["status"], "completed", "{task}");
        assert_eq!(task["webhook"]["delivered"], true);
        assert_eq!(task["webhook"]["attempts"], 1);
        assert_eq!(task["webhook"]["last_status"], 200);

        // Receiver saw the terminal event with a valid HMAC signature.
        let raw = tokio::time::timeout(std::time::Duration::from_secs(5), rx)
            .await
            .unwrap()
            .unwrap();
        let (head, payload) = raw.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("x-bridge-event: task.completed"), "{head}");
        let expected = format!(
            "x-bridge-signature: sha256={}",
            crate::panel::webhook_signature("hook-secret", payload.as_bytes())
        );
        assert!(head.to_ascii_lowercase().contains(&expected), "{head}");
        let payload: Value = serde_json::from_str(payload).unwrap();
        assert_eq!(payload["event"], "task.completed");
        assert_eq!(payload["task"]["id"], id);
        assert_eq!(payload["task"]["status"], "completed");

        // Same id polls on the OpenAI surface; content still serves.
        let (status, _, bytes) = send_raw(app.clone(), get_req(&format!("/v1/videos/{id}"))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&bytes)["object"], "video");
        let (status, _, _) =
            send_raw(app.clone(), get_req(&format!("/v1/videos/{id}/content"))).await;
        assert_eq!(status, StatusCode::OK);

        // Validation: bad webhook URL, non-video type, unknown task.
        let (status, _, bytes) = send_raw(
            app.clone(),
            post(
                "/v1/tasks",
                r#"{"prompt":"x","webhook_url":"http://169.254.169.254/hook"}"#,
            ),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(json_of(&bytes)["error"]["code"], "invalid_webhook_url");
        let (status, _, _) = send_raw(
            app.clone(),
            post("/v1/tasks", r#"{"type":"image","prompt":"x"}"#),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, _, bytes) = send_raw(app.clone(), get_req("/v1/tasks/task_nope")).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(json_of(&bytes)["error"]["code"], "task_not_found");

        // /v1/videos unchanged: 200 + queued object, webhook optional.
        let (status, _, bytes) =
            send_raw(app.clone(), post("/v1/videos", r#"{"prompt":"x"}"#)).await;
        assert_eq!(status, StatusCode::OK);
        let video = json_of(&bytes);
        assert_eq!(video["object"], "video");
        assert_eq!(video["webhook"]["configured"], false);

        // Delete via tasks surface.
        let req = HttpRequest::builder()
            .method("DELETE")
            .uri(format!("/v1/tasks/{id}"))
            .body(Body::empty())
            .unwrap();
        let (status, _, bytes) = send_raw(app.clone(), req).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(json_of(&bytes)["deleted"], true);
        let (status, _, _) = send_raw(app, get_req(&format!("/v1/tasks/{id}"))).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[test]
    fn media_store_evicts_oldest_past_entry_cap() {
        let store = MediaStore::new();
        let asset = FakeMediaEngine::default().asset;
        let first = store.put(&asset);
        for _ in 0..MEDIA_MAX_ENTRIES {
            store.put(&asset);
        }
        assert!(store.get(&first).is_none());
        let inner = lock(&store.inner);
        assert_eq!(inner.entries.len(), MEDIA_MAX_ENTRIES);
        assert_eq!(inner.total_bytes, MEDIA_MAX_ENTRIES * asset.data.len());
    }

    fn temp_key_store(tag: &str) -> (std::path::PathBuf, Arc<crate::client_keys::ClientKeyStore>) {
        let dir =
            std::env::temp_dir().join(format!("bridge-http-keys-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store =
            Arc::new(crate::client_keys::ClientKeyStore::load(dir.join("keys.json")).unwrap());
        (dir, store)
    }

    #[tokio::test]
    async fn client_keys_auth_limit_usage_and_admin_gate() {
        let (dir, store) = temp_key_store("main");
        let state = ServerState::with_admin_key(
            Arc::new(FakeEngine::text("ok")),
            Some("admin-secret".to_string()),
        )
        .with_client_keys(store.clone());
        // Admin creates a key; plaintext returned exactly once.
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/admin/keys")
            .header("authorization", ["Bearer ", "admin", "-secret"].concat())
            .header("content-type", "application/json")
            .body(Body::from(r#"{"name":"opencode","daily_limit":1}"#))
            .unwrap();
        let (status, _, text) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        let created: Value = serde_json::from_str(&text).unwrap();
        let plain = created["api_key"].as_str().unwrap().to_string();
        let key_id = created["key"]["id"].as_str().unwrap().to_string();
        assert!(plain.starts_with("mbk-"));
        // Listing never echoes plaintext or hash.
        let req = HttpRequest::builder()
            .uri("/admin/keys")
            .header("authorization", ["Bearer ", "admin", "-secret"].concat())
            .body(Body::empty())
            .unwrap();
        let (status, _, text) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!text.contains(&plain), "{text}");
        assert!(!text.contains("hash"), "{text}");
        // Client key cannot administer keys.
        let req = HttpRequest::builder()
            .uri("/admin/keys")
            .header("authorization", format!("Bearer {plain}"))
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // First billed request passes with rate headers; second hits
        // the daily limit with Retry-After.
        let chat = |key: &str| {
            HttpRequest::builder()
                .method("POST")
                .uri("/v1/chat/completions")
                .header("authorization", format!("Bearer {key}"))
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"stream":false,"messages":[{"role":"user","content":"hi"}]}"#,
                ))
                .unwrap()
        };
        let (status, headers, _) = send(router(state.clone()), chat(&plain)).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers["x-ratelimit-limit-requests"], "1");
        assert_eq!(headers["x-ratelimit-remaining-requests"], "0");
        let (status, headers, text) = send(router(state.clone()), chat(&plain)).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{text}");
        assert!(text.contains("daily_limit_reached"));
        assert!(headers.contains_key(header::RETRY_AFTER));
        // Usage reads do not consume the budget and show only self.
        let req = HttpRequest::builder()
            .uri("/v1/usage")
            .header("authorization", format!("Bearer {plain}"))
            .body(Body::empty())
            .unwrap();
        let (status, _, text) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let usage: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(usage["key"]["id"], key_id);
        assert_eq!(usage["key"]["usage"]["requests_today"], 1);
        assert_eq!(usage["key"]["usage"]["remaining_today"], 0);
        // Revoke via admin: next request is a fixed 401.
        let req = HttpRequest::builder()
            .method("PATCH")
            .uri(format!("/admin/keys/{key_id}"))
            .header("authorization", ["Bearer ", "admin", "-secret"].concat())
            .header("content-type", "application/json")
            .body(Body::from(r#"{"revoked":true}"#))
            .unwrap();
        let (status, _, _) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _, _) = send(router(state), chat(&plain)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn client_key_scopes_and_open_mode_admin_closed() {
        // Open mode: admin surface stays closed without an admin key.
        let req = HttpRequest::builder()
            .uri("/admin/keys")
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(app(FakeEngine::text("x")), req).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        // Scoped key: models allowed, chat denied, denial unmetered.
        let (dir, store) = temp_key_store("scope");
        let (_, plain) = store
            .create("models-only", vec!["models".to_string()], Some(10))
            .unwrap();
        let state =
            ServerState::new(Arc::new(FakeEngine::text("ok"))).with_client_keys(store.clone());
        assert!(state.auth_enabled());
        let req = HttpRequest::builder()
            .uri("/v1/models")
            .header("x-api-key", &plain)
            .body(Body::empty())
            .unwrap();
        let (status, _, _) = send(router(state.clone()), req).await;
        assert_eq!(status, StatusCode::OK);
        let req = HttpRequest::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("x-api-key", &plain)
            .body(Body::from(r#"{"stream":false,"messages":[]}"#))
            .unwrap();
        let (status, _, _) = send(router(state), req).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(
            store.usage_public(key_now_secs())["data"][0]["usage"]["requests_today"],
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn serve_http_refuses_non_loopback_bind() {
        let state = ServerState::new(Arc::new(FakeEngine::text("x")));
        let addr: SocketAddr = "0.0.0.0:8765".parse().unwrap();
        let err = serve_http(addr, state).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn principal_scoping_isolates_client_keys() {
        let mut req = ChatRequest {
            user: Some("alice".to_string()),
            ..ChatRequest::default()
        };
        scope_request_to_principal(
            &mut req,
            &Principal::Client {
                key_id: "key_abc".to_string(),
                name: "n".to_string(),
            },
        );
        assert_eq!(req.user.as_deref(), Some("key:key_abc:alice"));
        assert!(!req.dedicated_ok);
        let mut req = ChatRequest::default();
        scope_request_to_principal(&mut req, &Principal::Admin);
        assert!(req.dedicated_ok);
    }
}
