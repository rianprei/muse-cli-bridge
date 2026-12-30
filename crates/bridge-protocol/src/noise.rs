//! Noise personal-agent gateway client (live Rust implementation).
//!
//! Wire protocol mirrors `src/muse_cli_bridge/engines/noise.py`: HTTPS
//! auth (api/session -> auth/check -> hatch/token, VM wake when
//! suspended), `Noise_XX_25519_AESGCM_SHA256` over a websocket, and
//! protobuf envelopes from the vendored descriptors in `assets/`
//! (desc0 = ingress_rev_proxy.NoiseTransportFrame, desc1 = hatch.noise.*).
//! The prost structs mirror those descriptors field-for-field;
//! golden-frame tests pin the encoding.
//!
//! No cookie, token or secret value is ever logged, returned in an
//! error, or placed in a `Health.detail` string. Errors carry only a
//! fixed code or an HTTP status.
//!
//! Session-cookie renewal (see `cookie_refresh.rs`, concept inspired
//! by yodeput/mused, MIT): a rotated `hatch_sess` arriving via
//! `Set-Cookie` on any auth response is merged into the in-flight
//! cookie header and persisted atomically (0600) to the cookie file;
//! long-running servers also run a ~6h auth/check-only keep-alive
//! that spends no tokens and never wakes the VM.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bridge_core::models::ChunkStream;
use bridge_core::{
    discover_credentials, ChatRequest, Chunk, ChunkKind, Engine, Health, HealthStatus,
};
use futures::{SinkExt, StreamExt};
use prost::Message;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::net::TcpStream;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

pub const GATEWAY_WS_URL: &str = "wss://hatch.metaaivm.com/v1/noise";
pub const SESSION_ENDPOINT: &str = "https://muse.ai/api/session";
pub const AUTH_CHECK_ENDPOINT: &str = "https://muse.ai/api/auth/check";
pub const HATCH_TOKEN_ENDPOINT: &str = "https://muse.ai/api/hatch/token";
pub const WAKE_ENDPOINT: &str = "https://muse.ai/api/hatch/vm/wake";
pub const NOISE_PATTERN: &str = "Noise_XX_25519_AESGCM_SHA256";
pub const WAKE_DELAYS_S: [f64; 3] = [1.0, 2.0, 3.0];
pub const UA: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/153.0.0.0 Safari/537.36";
const DEFAULT_TIMEOUT_S: f64 = 30.0;
const IO_TIMEOUT: Duration = Duration::from_secs(20);
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WAKE_POST_TIMEOUT: Duration = Duration::from_secs(8);
const AUTH_TIMEOUT: Duration = Duration::from_secs(20);
const CHAT_POLL_TIMEOUT: Duration = Duration::from_secs(300);
/// chat.stream exchange waits for the whole agent turn (vision +
/// tools can exceed the 30s default route timeout).
const CHAT_SEND_TIMEOUT_MS: u64 = 240_000;
/// History poll cadence while a turn streams. Each poll is one Noise
/// exchange on the serialized connection, so this is also the delta
/// granularity floor seen by the client (was 400ms).
const CHAT_STREAM_INTERVAL: Duration = Duration::from_millis(120);
/// activity.list shares the serialized Noise connection with the
/// history poll; asking every cycle doubled the cycle latency and
/// delayed the next text delta. Activity only feeds the idle-break
/// heuristic, so ~1s cadence is plenty.
const CHAT_ACTIVITY_EVERY: u64 = 8;
const CHAT_STREAM_IDLE: Duration = Duration::from_secs(6);
/// Tool-using brain turns run device actions between text fragments;
/// a 6s quiet gap there is normal work, not a finished reply.
const CHAT_STREAM_IDLE_TOOLS: Duration = Duration::from_secs(90);
/// Decoded screenshot cap (DeskDive sends <=1024px JPEG q85).
const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_CONNECT_ATTEMPTS: usize = WAKE_DELAYS_S.len() + 1;
const MAX_WAKE_ATTEMPTS: usize = MAX_CONNECT_ATTEMPTS;

#[derive(Debug, Clone, Deserialize)]
pub struct Route {
    pub method: String,
    #[serde(default)]
    pub http: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub service: Option<String>,
    #[serde(default, rename = "noiseOnly")]
    pub noise_only: bool,
    #[serde(default, rename = "requestTimeoutMs")]
    pub request_timeout_ms: Option<u64>,
    #[serde(default, rename = "maxResponseBytes")]
    pub max_response_bytes: Option<u64>,
    #[serde(default, rename = "requestBody")]
    pub request_body: Option<String>,
    #[serde(default, rename = "streamMode")]
    pub stream_mode: Option<String>,
}
pub fn routes() -> &'static [Route] {
    static ROUTES: OnceLock<Vec<Route>> = OnceLock::new();
    ROUTES.get_or_init(|| {
        serde_json::from_str(include_str!("../assets/routes.json")).unwrap_or_default()
    })
}
pub fn route_for(method: &str) -> Option<&'static Route> {
    routes().iter().find(|r| r.method == method)
}
pub fn service_id(service: &str) -> Option<i32> {
    match service {
        "daemon" => Some(0),
        "sentinel" => Some(1),
        "vault" => Some(2),
        "authd" => Some(3),
        "ssh_access" => Some(4),
        "yolk" => Some(5),
        _ => None,
    }
}
pub fn logical_route(name: &str) -> Option<&'static str> {
    match name {
        "chat.send" => Some("chat.stream"),
        "chat.history" => Some("chat.history"),
        "goals.list" => Some("goals.list"),
        "ideas.list" => Some("api.idea-cards.list"),
        "feed.list" => Some("feed.list"),
        "sessions.list" => Some("sessions.list"),
        _ => None,
    }
}
fn real_method(method: &str) -> &str {
    logical_route(method).unwrap_or(method)
}

// --- protobuf envelopes (mirror assets/desc0.bin + desc1.bin) ----------------
#[derive(Clone, PartialEq, Message)]
pub struct NoiseTransportFrame {
    #[prost(int64, tag = "1")]
    pub chunk_id: i64,
    #[prost(uint32, tag = "2")]
    pub chunk_index: u32,
    #[prost(uint32, tag = "3")]
    pub total_chunks: u32,
    #[prost(bytes = "vec", tag = "4")]
    pub payload: Vec<u8>,
}
#[derive(Clone, PartialEq, Message)]
pub struct ServiceRequest {
    #[prost(int32, tag = "1")]
    pub service: i32,
    #[prost(bytes = "vec", tag = "2")]
    pub payload: Vec<u8>,
}
#[derive(Clone, PartialEq, Message)]
pub struct ServiceResponse {
    #[prost(bytes = "vec", tag = "1")]
    pub payload: Vec<u8>,
}
#[derive(Clone, PartialEq, Message)]
pub struct Header {
    #[prost(string, tag = "1")]
    pub key: String,
    #[prost(string, tag = "2")]
    pub value: String,
}
#[derive(Clone, PartialEq, Message)]
pub struct ApplicationRequest {
    #[prost(string, tag = "1")]
    pub verb: String,
    #[prost(string, tag = "2")]
    pub path: String,
    #[prost(message, repeated, tag = "3")]
    pub headers: Vec<Header>,
    #[prost(bytes = "vec", tag = "4")]
    pub body: Vec<u8>,
    #[prost(bool, tag = "5")]
    pub end_body: bool,
}
#[derive(Clone, PartialEq, Message)]
pub struct ApplicationResponse {
    #[prost(int32, tag = "1")]
    pub status: i32,
    #[prost(message, repeated, tag = "2")]
    pub headers: Vec<Header>,
    #[prost(bytes = "vec", tag = "3")]
    pub body: Vec<u8>,
    #[prost(bool, tag = "4")]
    pub end_body: bool,
}
#[derive(Clone, PartialEq, Message)]
pub struct BodyChunk {
    #[prost(bytes = "vec", tag = "1")]
    pub data: Vec<u8>,
    #[prost(bool, tag = "2")]
    pub end_body: bool,
}
#[derive(Clone, PartialEq, Message)]
pub struct Reset {
    #[prost(int32, tag = "1")]
    pub code: i32,
    #[prost(string, tag = "2")]
    pub reason: String,
}
#[derive(Clone, PartialEq, Message)]
pub struct ServiceFrame {
    #[prost(int64, tag = "1")]
    pub stream_id: i64,
    #[prost(oneof = "service_frame::Kind", tags = "2, 3, 4, 5")]
    pub kind: Option<service_frame::Kind>,
}
pub mod service_frame {
    use super::{ApplicationRequest, ApplicationResponse, BodyChunk, Reset};
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Kind {
        #[prost(message, tag = "2")]
        Request(ApplicationRequest),
        #[prost(message, tag = "3")]
        Response(ApplicationResponse),
        #[prost(message, tag = "4")]
        BodyChunk(BodyChunk),
        #[prost(message, tag = "5")]
        Reset(Reset),
    }
}
pub fn frame_payload(
    chunk_id: i64,
    chunk_index: u32,
    total_chunks: u32,
    payload: &[u8],
) -> Vec<u8> {
    NoiseTransportFrame {
        chunk_id,
        chunk_index,
        total_chunks,
        payload: payload.to_vec(),
    }
    .encode_to_vec()
}
/// Noise messages cap at 65535 bytes; screenshot chat bodies exceed
/// that, so outbound envelopes split into transport chunks the
/// gateway reassembles by chunk_id (mirrors inbound reassemble).
pub const NOISE_CHUNK_PAYLOAD: usize = 48_000;

pub fn chunk_frames(payload: &[u8], chunk_id: i64) -> Vec<Vec<u8>> {
    if payload.len() <= NOISE_CHUNK_PAYLOAD {
        return vec![frame_payload(chunk_id, 0, 1, payload)];
    }
    let total = payload.len().div_ceil(NOISE_CHUNK_PAYLOAD) as u32;
    payload
        .chunks(NOISE_CHUNK_PAYLOAD)
        .enumerate()
        .map(|(index, part)| frame_payload(chunk_id, index as u32, total, part))
        .collect()
}

pub fn reassemble_chunk(
    chunks: &mut HashMap<i64, HashMap<u32, Vec<u8>>>,
    chunk_id: i64,
    chunk_index: u32,
    total_chunks: u32,
    payload: Vec<u8>,
) -> Option<Vec<u8>> {
    if total_chunks <= 1 {
        return Some(payload);
    }
    chunks
        .entry(chunk_id)
        .or_default()
        .insert(chunk_index, payload);
    let complete = chunks
        .get(&chunk_id)
        .is_some_and(|parts| (0..total_chunks).all(|i| parts.contains_key(&i)));
    if complete {
        let parts = chunks.remove(&chunk_id).unwrap_or_default();
        let mut joined = Vec::new();
        for i in 0..total_chunks {
            if let Some(part) = parts.get(&i) {
                joined.extend_from_slice(part);
            }
        }
        return Some(joined);
    }
    None
}

// --- Noise XX peer -------------------------------------------------------------
pub struct NoisePeer {
    state: snow::HandshakeState,
}
impl NoisePeer {
    fn build(initiator: bool) -> Result<Self, String> {
        let params: snow::params::NoiseParams = NOISE_PATTERN
            .parse()
            .map_err(|_| "noise_params".to_string())?;
        let keypair = snow::Builder::new(params.clone())
            .generate_keypair()
            .map_err(|_| "noise_init".to_string())?;
        let builder = snow::Builder::new(params).local_private_key(&keypair.private);
        let state = if initiator {
            builder.build_initiator()
        } else {
            builder.build_responder()
        }
        .map_err(|_| "noise_init".to_string())?;
        Ok(Self { state })
    }
    pub fn initiator() -> Result<Self, String> {
        Self::build(true)
    }
    pub fn responder() -> Result<Self, String> {
        Self::build(false)
    }
    pub fn write_handshake(&mut self, payload: &[u8]) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; 65535];
        let n = self
            .state
            .write_message(payload, &mut buf)
            .map_err(|_| "noise_handshake".to_string())?;
        buf.truncate(n);
        Ok(buf)
    }
    pub fn read_handshake(&mut self, message: &[u8]) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; 65535];
        let n = self
            .state
            .read_message(message, &mut buf)
            .map_err(|_| "noise_handshake".to_string())?;
        buf.truncate(n);
        Ok(buf)
    }
    pub fn is_finished(&self) -> bool {
        self.state.is_handshake_finished()
    }
    pub fn finish(self) -> Result<NoiseTransport, String> {
        let transport = self
            .state
            .into_transport_mode()
            .map_err(|_| "noise_handshake".to_string())?;
        Ok(NoiseTransport { state: transport })
    }
}
pub struct NoiseTransport {
    state: snow::TransportState,
}
impl NoiseTransport {
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; plaintext.len() + 64];
        let n = self
            .state
            .write_message(plaintext, &mut buf)
            .map_err(|_| "noise_encrypt".to_string())?;
        buf.truncate(n);
        Ok(buf)
    }
    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; ciphertext.len()];
        let n = self
            .state
            .read_message(ciphertext, &mut buf)
            .map_err(|_| "noise_decrypt".to_string())?;
        buf.truncate(n);
        Ok(buf)
    }
}

// --- cookies -------------------------------------------------------------------
pub fn load_cookies(path: &Path) -> Result<String, String> {
    let text =
        std::fs::read_to_string(path).map_err(|_| "cookie file could not be read".to_string())?;
    let raw = text.trim();
    if raw.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
            if let Some(obj) = parsed.as_object() {
                let values = obj
                    .get("cookies")
                    .and_then(|v| v.as_object())
                    .unwrap_or(obj);
                if values
                    .get("hatch_sess")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| !s.is_empty())
                {
                    let parts: Vec<String> = values
                        .iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| format!("{k}={s}")))
                        .collect();
                    return Ok(parts.join("; "));
                }
            }
        }
    }
    let mut parts: Vec<String> = Vec::new();
    let mut jar_rows = false;
    for line in text.lines() {
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let columns: Vec<&str> = line.split('\t').collect();
        if columns.len() >= 7 {
            jar_rows = true;
            let domain = columns[0].to_lowercase();
            if domain == "muse.ai" || domain == ".muse.ai" {
                parts.push(format!("{}={}", columns[5], columns[6]));
            }
        }
    }
    if parts
        .iter()
        .any(|p| p.split('=').next() == Some("hatch_sess"))
    {
        return Ok(parts.join("; "));
    }
    if !jar_rows && raw.contains("hatch_sess=") {
        for line in raw.lines() {
            let line = line.trim();
            if !line.is_empty()
                && !line.starts_with('#')
                && line.contains('=')
                && line.contains("hatch_sess=")
            {
                return Ok(raw.split_whitespace().collect::<Vec<_>>().join(" "));
            }
        }
    }
    Err("cookie file has no usable hatch_sess cookie".into())
}
pub fn cookie_keys(path: &Path) -> BTreeSet<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return BTreeSet::new();
    };
    let mut keys = BTreeSet::new();
    if text.trim_start().starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
            if let Some(obj) = parsed.as_object() {
                let values = obj
                    .get("cookies")
                    .and_then(|v| v.as_object())
                    .unwrap_or(obj);
                keys.extend(values.keys().cloned());
            }
        }
    }
    for line in text.lines() {
        let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
        if line.trim().is_empty() || line.trim_start().starts_with('#') {
            continue;
        }
        let columns: Vec<&str> = line.split('\t').collect();
        if columns.len() >= 7 {
            let domain = columns[0].to_lowercase();
            if domain == "muse.ai" || domain == ".muse.ai" {
                keys.insert(columns[5].to_string());
            }
        } else if let Some((key, _)) = line.split_once('=') {
            keys.insert(key.trim().to_string());
        }
    }
    keys
}

// --- vm id cache -----------------------------------------------------------------
pub fn vm_asleep_error(text: &str) -> bool {
    let lower = text.to_lowercase();
    lower.contains("502") || lower.contains("refused websocket upgrade")
}
pub fn vm_state_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".config/muse-cli-bridge/vm_id")
}
pub fn known_vm_id(explicit: Option<&str>) -> String {
    if let Some(id) = explicit.filter(|s| !s.trim().is_empty()) {
        return id.trim().into();
    }
    if let Ok(id) = std::env::var("MUSE_VM_ID") {
        if !id.trim().is_empty() {
            return id.trim().into();
        }
    }
    let path = vm_state_path();
    use std::os::unix::fs::PermissionsExt;
    let mode_ok = std::fs::metadata(&path)
        .map(|m| m.permissions().mode() & 0o777 == 0o600)
        .unwrap_or(false);
    if !mode_ok {
        return String::new();
    }
    std::fs::read_to_string(path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}
pub fn remember_vm_id(vm_id: &str) {
    if vm_id.trim().is_empty() {
        return;
    }
    let path = vm_state_path();
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
    {
        let _ = writeln!(f, "{}", vm_id.trim());
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    }
}

// --- HTTPS auth ------------------------------------------------------------------
#[derive(Debug, Clone)]
pub struct AuthEndpoints {
    pub session: String,
    pub auth_check: String,
    pub hatch_token: String,
    pub wake: String,
}
impl Default for AuthEndpoints {
    fn default() -> Self {
        Self {
            session: SESSION_ENDPOINT.into(),
            auth_check: AUTH_CHECK_ENDPOINT.into(),
            hatch_token: HATCH_TOKEN_ENDPOINT.into(),
            wake: WAKE_ENDPOINT.into(),
        }
    }
}
#[derive(Default)]
struct AuthState {
    access_token: Option<String>,
    wake_count: usize,
}
/// Status-only evidence from one auth run (never values).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthReport {
    pub session_status: Option<u16>,
    pub auth_check_status: Option<u16>,
    pub hatch_token_status: Option<u16>,
    pub wake_status: Option<u16>,
    pub vm_id_present: bool,
    /// A rotated `hatch_sess` was captured (and persisted) this run.
    /// Boolean only: the value itself never enters a report.
    pub cookie_rotated: bool,
}
pub struct NoiseAuth {
    client: reqwest::Client,
    endpoints: AuthEndpoints,
    /// Where a rotated `hatch_sess` is persisted; `None` = capture
    /// in-flight only (tests, injected fakes).
    cookie_path: Option<PathBuf>,
    state: Mutex<AuthState>,
    report: Mutex<AuthReport>,
}
impl NoiseAuth {
    pub fn new() -> Self {
        Self::with_endpoints(AuthEndpoints::default())
    }
    pub fn with_endpoints(endpoints: AuthEndpoints) -> Self {
        Self::with_endpoints_and_cookie_path(endpoints, None)
    }
    pub fn with_endpoints_and_cookie_path(
        endpoints: AuthEndpoints,
        cookie_path: Option<PathBuf>,
    ) -> Self {
        bridge_core::install_tls_crypto_provider();
        let client = reqwest::Client::builder()
            .timeout(AUTH_TIMEOUT)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            client,
            endpoints,
            cookie_path,
            state: Mutex::new(AuthState::default()),
            report: Mutex::new(AuthReport::default()),
        }
    }
    /// Capture a rotated `hatch_sess` from `Set-Cookie`: merge it into
    /// the in-flight header and persist it atomically (0600). Returns
    /// whether a rotation happened. Persistence is best-effort: a
    /// failed write never fails auth and never logs the value.
    async fn capture_rotation(
        &self,
        headers: &reqwest::header::HeaderMap,
        cookies: &mut String,
    ) -> bool {
        let values: Vec<&str> = headers
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .collect();
        let Some(rotated) = crate::cookie_refresh::rotated_hatch_sess(values) else {
            return false;
        };
        if cookies
            .split(';')
            .any(|pair| pair.trim() == format!("hatch_sess={rotated}"))
        {
            return false;
        }
        *cookies = crate::cookie_refresh::merge_cookie_header(cookies, &rotated);
        if let Some(path) = &self.cookie_path {
            let _ = crate::cookie_refresh::persist_rotated_cookie(path, &rotated);
        }
        self.report.lock().await.cookie_rotated = true;
        true
    }
    /// One keep-alive tick: `POST /api/auth/check` only — no session
    /// fetch, no VM wake, no chat turn, zero tokens. Captures and
    /// persists a rotated cookie when the server issues one.
    pub async fn refresh_cookie_once(&self) -> Result<bool, String> {
        let Some(path) = &self.cookie_path else {
            return Err("cookie_unavailable".into());
        };
        let mut cookies = load_cookies(path)?;
        let resp = self
            .client
            .post(&self.endpoints.auth_check)
            .headers(Self::headers(&cookies, None))
            .body("")
            .send()
            .await
            .map_err(|_| "auth/check transport".to_string())?;
        let status = resp.status().as_u16();
        self.report.lock().await.auth_check_status = Some(status);
        let rotated = self.capture_rotation(resp.headers(), &mut cookies).await;
        if status != 200 {
            return Err(format!("auth/check status={status}"));
        }
        Ok(rotated)
    }
    pub async fn report(&self) -> AuthReport {
        self.report.lock().await.clone()
    }
    fn headers(cookies: &str, access_token: Option<&str>) -> reqwest::header::HeaderMap {
        let mut h = reqwest::header::HeaderMap::new();
        let mut set = |k: &'static str, v: &str| {
            if let Ok(val) = reqwest::header::HeaderValue::from_str(v) {
                h.insert(k, val);
            }
        };
        set("User-Agent", UA);
        set("Referer", "https://muse.ai/");
        set("Origin", "https://muse.ai");
        set("Sec-Fetch-Site", "same-origin");
        set("Sec-Fetch-Mode", "cors");
        set("Sec-Fetch-Dest", "empty");
        set("Accept", "application/json");
        set("Content-Type", "application/json");
        set("Cookie", cookies);
        if let Some(token) = access_token {
            set("Authorization", &format!("Bearer {token}"));
        }
        h
    }
    async fn fetch_session(&self, cookies: &mut String) -> Result<String, String> {
        let resp = self
            .client
            .get(&self.endpoints.session)
            .headers(Self::headers(cookies, None))
            .send()
            .await
            .map_err(|_| "api/session transport".to_string())?;
        self.capture_rotation(resp.headers(), cookies).await;
        let status = resp.status().as_u16();
        self.report.lock().await.session_status = Some(status);
        if status != 200 {
            return Err(format!("api/session status={status}"));
        }
        let info: Value = resp
            .json()
            .await
            .map_err(|_| "api/session returned non-JSON".to_string())?;
        let vm_id = info
            .get("vm_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        self.report.lock().await.vm_id_present = !vm_id.is_empty();
        Ok(vm_id)
    }
    pub async fn session_vm_id(&self, cookies: &str) -> Result<String, String> {
        let mut cookies = cookies.to_string();
        self.fetch_session(&mut cookies).await
    }
    async fn ensure_access_token(&self, cookies: &mut String) -> Result<String, String> {
        if let Some(token) = self.state.lock().await.access_token.clone() {
            return Ok(token);
        }
        let resp = self
            .client
            .post(&self.endpoints.auth_check)
            .headers(Self::headers(cookies, None))
            .body("")
            .send()
            .await
            .map_err(|_| "auth/check transport".to_string())?;
        self.capture_rotation(resp.headers(), cookies).await;
        let status = resp.status().as_u16();
        self.report.lock().await.auth_check_status = Some(status);
        if status != 200 {
            return Err(format!("auth/check status={status}"));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|_| "auth/check returned no access token".to_string())?;
        let token = body
            .get("access_token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "auth/check returned no access token".to_string())?
            .to_string();
        self.state.lock().await.access_token = Some(token.clone());
        Ok(token)
    }
    async fn wake_vm(&self, vm_id: &str, cookies: &mut String) -> bool {
        let access_token = {
            let mut state = self.state.lock().await;
            if state.access_token.is_none() || state.wake_count >= MAX_WAKE_ATTEMPTS {
                return false;
            }
            state.wake_count += 1;
            state.access_token.clone().unwrap_or_default()
        };
        let resp = self
            .client
            .post(&self.endpoints.wake)
            .headers(Self::headers(cookies, Some(&access_token)))
            .timeout(WAKE_POST_TIMEOUT)
            .json(&json!({"vm_id": vm_id, "retry_count": 0}))
            .send()
            .await;
        match resp {
            Ok(resp) => {
                self.capture_rotation(resp.headers(), cookies).await;
                let status = resp.status().as_u16();
                self.report.lock().await.wake_status = Some(status);
                status == 200
            }
            Err(_) => false,
        }
    }
    /// Return (vm_id, hatch_token). Errors carry status only.
    pub async fn authenticate(
        &self,
        cookies: &str,
        explicit_vm_id: Option<&str>,
    ) -> Result<(String, String), String> {
        // Owned so a rotation captured mid-sequence is used by the
        // remaining auth calls instead of the stale cookie.
        let mut cookies = cookies.to_string();
        let cookies = &mut cookies;
        let mut vm_id = self.fetch_session(cookies).await?;
        if vm_id.is_empty() {
            let known = known_vm_id(explicit_vm_id);
            if known.is_empty() {
                return Err("gateway status=-1".into());
            }
            self.ensure_access_token(cookies).await?;
            if !self.wake_vm(&known, cookies).await {
                return Err("gateway status=-1".into());
            }
            vm_id = self.fetch_session(cookies).await?;
            if vm_id.is_empty() {
                return Err("gateway status=-1".into());
            }
        }
        let access_token = self.ensure_access_token(cookies).await?;
        let resp = self
            .client
            .post(&self.endpoints.hatch_token)
            .headers(Self::headers(cookies, Some(&access_token)))
            .json(&json!({
                "vmAddress": format!("wss://{vm_id}.metaaivm.com/"),
                "vmName": vm_id,
            }))
            .send()
            .await
            .map_err(|_| "hatch/token transport".to_string())?;
        self.capture_rotation(resp.headers(), cookies).await;
        let status = resp.status().as_u16();
        self.report.lock().await.hatch_token_status = Some(status);
        if status != 200 {
            return Err(format!("hatch/token status={status}"));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|_| "hatch/token returned no token".to_string())?;
        let token = body
            .get("token")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "hatch/token returned no token".to_string())?
            .to_string();
        Ok((vm_id, token))
    }
}
impl Default for NoiseAuth {
    fn default() -> Self {
        Self::new()
    }
}

// --- gateway connection ------------------------------------------------------------
fn percent_encode(value: &str) -> String {
    let mut out = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}
fn scalar_string(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Bool(b) => b.to_string(),
        Value::Number(n) => n.to_string(),
        _ => value.to_string(),
    }
}
fn query_string(query: &Value) -> String {
    let Some(obj) = query.as_object() else {
        return String::new();
    };
    let mut pairs: Vec<String> = Vec::new();
    for (key, value) in obj {
        match value {
            Value::Null => {}
            Value::Array(items) => {
                for item in items {
                    pairs.push(format!(
                        "{}={}",
                        percent_encode(key),
                        percent_encode(&scalar_string(item))
                    ));
                }
            }
            _ => pairs.push(format!(
                "{}={}",
                percent_encode(key),
                percent_encode(&scalar_string(value))
            )),
        }
    }
    pairs.join("&")
}
type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
struct GatewayConnection {
    ws: WsStream,
    noise: NoiseTransport,
    stream: i64,
    chunks: HashMap<i64, HashMap<u32, Vec<u8>>>,
}
impl GatewayConnection {
    async fn send_envelope(&mut self, service: i32, frame_bytes: &[u8]) -> Result<(), String> {
        let outer = ServiceRequest {
            service,
            payload: frame_bytes.to_vec(),
        };
        let chunk_id = uuid::Uuid::new_v4().as_u128() as i64;
        for frame in chunk_frames(&outer.encode_to_vec(), chunk_id) {
            let ciphertext = self.noise.encrypt(&frame)?;
            tokio::time::timeout(
                IO_TIMEOUT,
                self.ws.send(WsMessage::Binary(ciphertext.into())),
            )
            .await
            .map_err(|_| "gateway write timed out".to_string())?
            .map_err(|_| "gateway write failed".to_string())?;
        }
        Ok(())
    }
    async fn read_service_frame(&mut self, deadline: Instant) -> Result<ServiceFrame, String> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("gateway response timed out".into());
            }
            let message = tokio::time::timeout(remaining, self.ws.next())
                .await
                .map_err(|_| "gateway response timed out".to_string())?
                .ok_or_else(|| "gateway closed".to_string())?
                .map_err(|_| "gateway recv failed".to_string())?;
            let data = match message {
                WsMessage::Binary(data) => data.to_vec(),
                WsMessage::Ping(data) => {
                    let _ = self.ws.send(WsMessage::Pong(data)).await;
                    continue;
                }
                WsMessage::Pong(_) => continue,
                WsMessage::Close(_) => return Err("gateway closed".into()),
                _ => continue,
            };
            let plaintext = self.noise.decrypt(&data)?;
            let transport_frame = NoiseTransportFrame::decode(plaintext.as_slice())
                .map_err(|_| "gateway frame decode".to_string())?;
            let Some(payload) = reassemble_chunk(
                &mut self.chunks,
                transport_frame.chunk_id,
                transport_frame.chunk_index,
                transport_frame.total_chunks,
                transport_frame.payload,
            ) else {
                continue;
            };
            let response = ServiceResponse::decode(payload.as_slice())
                .map_err(|_| "gateway response decode".to_string())?;
            return ServiceFrame::decode(response.payload.as_slice())
                .map_err(|_| "gateway service frame decode".to_string());
        }
    }
}
impl GatewayConnection {
    async fn open(
        &mut self,
        method: &str,
        body: Option<&Value>,
        query: Option<&Value>,
    ) -> Result<i64, String> {
        let real = real_method(method);
        let route = route_for(real).ok_or_else(|| "unknown_route".to_string())?;
        let (mut path, query) =
            substitute_path_params(route.path.clone().unwrap_or_default(), body, query.cloned());
        if let Some(query) = &query {
            let qs = query_string(query);
            if !qs.is_empty() {
                path.push(if path.contains('?') { '&' } else { '?' });
                path.push_str(&qs);
            }
        }
        let raw: Vec<u8> = if route.request_body.as_deref() == Some("empty") {
            Vec::new()
        } else {
            match body {
                None | Some(Value::Null) => Vec::new(),
                Some(value) => serde_json::to_vec(value).unwrap_or_default(),
            }
        };
        let mut headers = vec![Header {
            key: "x-request-id".into(),
            value: uuid::Uuid::new_v4().to_string(),
        }];
        if !raw.is_empty() {
            headers.push(Header {
                key: "content-type".into(),
                value: "application/json".into(),
            });
        }
        let request = ApplicationRequest {
            verb: route.http.clone().unwrap_or_else(|| "GET".into()),
            path,
            headers,
            body: raw,
            end_body: true,
        };
        let stream_id = self.stream;
        self.stream += 1;
        let frame = ServiceFrame {
            stream_id,
            kind: Some(service_frame::Kind::Request(request)),
        };
        let service = service_id(route.service.as_deref().unwrap_or("daemon")).unwrap_or(0);
        self.send_envelope(service, &frame.encode_to_vec()).await?;
        Ok(stream_id)
    }
    async fn exchange(
        &mut self,
        method: &str,
        body: Option<&Value>,
        query: Option<&Value>,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        let deadline = Instant::now() + timeout;
        let exchange_started = Instant::now();
        let frame_debug = std::env::var_os("MUSE_BRIDGE_STREAM_DEBUG").is_some();
        let stream_id = self.open(method, body, query).await?;
        let mut status: Option<i32> = None;
        let mut done = false;
        let mut chunks: Vec<u8> = Vec::new();
        let mut error_body: Vec<u8> = Vec::new();
        while !done && Instant::now() < deadline {
            let frame = self.read_service_frame(deadline).await?;
            if frame.stream_id != stream_id {
                continue;
            }
            if frame_debug {
                let (kind, bytes, end) = match &frame.kind {
                    Some(service_frame::Kind::Response(r)) => {
                        ("response", r.body.len(), r.end_body)
                    }
                    Some(service_frame::Kind::BodyChunk(c)) => {
                        ("body_chunk", c.data.len(), c.end_body)
                    }
                    Some(service_frame::Kind::Reset(_)) => ("reset", 0, true),
                    _ => ("other", 0, false),
                };
                eprintln!(
                    "[stream-debug] exchange method={method} t={:.3}s kind={kind} bytes={bytes} end_body={end}",
                    exchange_started.elapsed().as_secs_f64()
                );
            }
            match frame.kind {
                Some(service_frame::Kind::Response(resp)) => {
                    status = Some(resp.status);
                    if (200..300).contains(&resp.status) {
                        chunks.extend_from_slice(&resp.body);
                    } else if error_body.len() < 2048 {
                        error_body.extend_from_slice(&resp.body);
                    }
                    done = resp.end_body;
                }
                Some(service_frame::Kind::BodyChunk(chunk)) if status.is_some() => {
                    if status.is_some_and(|s| (200..300).contains(&s)) {
                        chunks.extend_from_slice(&chunk.data);
                    } else if error_body.len() < 2048 {
                        error_body.extend_from_slice(&chunk.data);
                    }
                    done = chunk.end_body;
                }
                Some(service_frame::Kind::Reset(_)) => return Err("gateway status=-1".into()),
                _ => {}
            }
        }
        match status {
            None => Err("gateway response timed out".into()),
            Some(s) if !(200..300).contains(&s) => Err(format!(
                "gateway status={s}{}",
                gateway_error_detail(&error_body)
            )),
            Some(_) if !done => Err("gateway response timed out".into()),
            Some(_) => Ok(chunks),
        }
    }
    async fn request(
        &mut self,
        method: &str,
        body: Option<&Value>,
        query: Option<&Value>,
    ) -> Result<Vec<u8>, String> {
        let real = real_method(method);
        let route = route_for(real);
        let timeout_ms = if real == "chat.stream" {
            CHAT_SEND_TIMEOUT_MS
        } else {
            route
                .and_then(|r| r.request_timeout_ms)
                .unwrap_or((DEFAULT_TIMEOUT_S * 1000.0) as u64)
        };
        let (body, query) = if route.and_then(|r| r.http.as_deref()) == Some("GET")
            && body.is_some()
            && query.is_none()
        {
            (None, body)
        } else {
            (body, query)
        };
        self.exchange(method, body, query, Duration::from_millis(timeout_ms))
            .await
    }
}

// --- reply mapping ---------------------------------------------------------------
pub fn safe_seq(value: Option<&Value>) -> i64 {
    match value {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                if i >= 0 {
                    i
                } else {
                    0
                }
            } else if let Some(f) = n.as_f64() {
                if f >= 0.0 && f.fract() == 0.0 {
                    f as i64
                } else {
                    0
                }
            } else {
                0
            }
        }
        Some(Value::String(s)) => s
            .trim()
            .parse::<i64>()
            .ok()
            .filter(|i| *i >= 0)
            .unwrap_or(0),
        _ => 0,
    }
}
/// Percent-encode a wildcard path value segment by segment, preserving
/// `/` separators (e.g. `fs.raw` `/fs/raw/{*path}` must keep the
/// workspace path's slashes while still encoding spaces etc.).
fn encode_path_segments(value: &str) -> String {
    value
        .split('/')
        .map(percent_encode)
        .collect::<Vec<_>>()
        .join("/")
}
/// Fill `{placeholder}` path segments from body/query fields (GET
/// requests carry their fields in the query after request() moves the
/// body there). Consumed query keys are dropped from the query string.
/// A `{*name}` wildcard placeholder (matched by key `*name` or `name`)
/// encodes per segment, preserving `/`; a plain `{name}` placeholder
/// percent-encodes the whole value, slashes included.
fn substitute_path_params(
    mut path: String,
    body: Option<&Value>,
    mut query: Option<Value>,
) -> (String, Option<Value>) {
    if !path.contains('{') {
        return (path, query);
    }
    let mut consumed: Vec<String> = Vec::new();
    for source in [body, query.as_ref()] {
        if let Some(obj) = source.and_then(|v| v.as_object()) {
            for (key, value) in obj {
                let raw = scalar_string(value);
                let mut replaced = false;
                if let Some(name) = key.strip_prefix('*') {
                    let placeholder = format!("{{*{name}}}");
                    if path.contains(&placeholder) {
                        path = path.replace(&placeholder, &encode_path_segments(&raw));
                        replaced = true;
                    }
                } else {
                    let placeholder = format!("{{{key}}}");
                    if path.contains(&placeholder) {
                        path = path.replace(&placeholder, &percent_encode(&raw));
                        replaced = true;
                    }
                    let wildcard = format!("{{*{key}}}");
                    if path.contains(&wildcard) {
                        path = path.replace(&wildcard, &encode_path_segments(&raw));
                        replaced = true;
                    }
                }
                if replaced {
                    consumed.push(key.clone());
                }
            }
        }
    }
    if let Some(obj) = query.as_mut().and_then(|v| v.as_object_mut()) {
        for key in &consumed {
            obj.remove(key);
        }
    }
    (path, query)
}
/// Clean one error fragment: strip controls, redact long opaque tokens
/// (base64/keys can ride inside a validation message), cap length.
fn clean_error_fragment(text: &str, cap: usize) -> String {
    let stripped: String = text.chars().filter(|c| !c.is_control()).collect();
    let redacted: Vec<String> = stripped
        .split_whitespace()
        .map(|word| {
            let core = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
            if core.len() >= 40
                && core
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '-' | '_'))
            {
                "<redacted>".to_string()
            } else {
                word.to_string()
            }
        })
        .collect();
    redacted
        .join(" ")
        .chars()
        .take(cap)
        .collect::<String>()
        .trim()
        .to_string()
}

/// FastAPI-style 422 detail: [{loc:[...], msg, type, input}] or a plain
/// string, at top level or nested under `error`. Only loc/msg/type are
/// surfaced; `input` (which can carry the rejected payload, e.g. a
/// screenshot) is never included.
fn validation_detail(parsed: &Value) -> String {
    let detail = parsed
        .get("detail")
        .or_else(|| parsed.get("error").and_then(|e| e.get("detail")));
    match detail {
        Some(Value::String(text)) => clean_error_fragment(text, 240),
        Some(Value::Array(items)) => items
            .iter()
            .take(6)
            .filter_map(|item| {
                let loc = item
                    .get("loc")
                    .and_then(Value::as_array)
                    .map(|parts| {
                        parts
                            .iter()
                            .map(|part| match part {
                                Value::String(s) => clean_error_fragment(s, 40),
                                Value::Number(n) => n.to_string(),
                                _ => "?".to_string(),
                            })
                            .collect::<Vec<_>>()
                            .join(".")
                    })
                    .unwrap_or_default();
                let msg = item
                    .get("msg")
                    .and_then(Value::as_str)
                    .map(|m| clean_error_fragment(m, 160))
                    .unwrap_or_default();
                let kind = item
                    .get("type")
                    .and_then(Value::as_str)
                    .map(|t| clean_error_fragment(t, 60))
                    .unwrap_or_default();
                if loc.is_empty() && msg.is_empty() {
                    None
                } else {
                    Some(format!("{loc}: {msg} ({kind})"))
                }
            })
            .collect::<Vec<_>>()
            .join("; "),
        _ => String::new(),
    }
}

/// Sanitized gateway error detail: " code=<code> message=<message>"
/// from {"error":{"code":..,"message":..}} bodies, truncated and
/// control-stripped. Empty when the body carries no usable error.
fn gateway_error_detail(raw: &[u8]) -> String {
    let Ok(parsed) = serde_json::from_slice::<Value>(raw) else {
        // Axum-style plain-text deserialize errors (422): surface the
        // sanitized text; it names the missing/invalid field.
        let text = clean_error_fragment(&String::from_utf8_lossy(raw), 300);
        return if text.is_empty() {
            String::new()
        } else {
            format!(" detail=[{text}]")
        };
    };
    let error = parsed.get("error").cloned().unwrap_or(Value::Null);
    let (code, message) = match &error {
        Value::Object(_) => (
            error.get("code").and_then(Value::as_str).unwrap_or(""),
            error.get("message").and_then(Value::as_str).unwrap_or(""),
        ),
        Value::String(text) => ("", text.as_str()),
        _ => ("", ""),
    };
    let code = clean_error_fragment(code, 80);
    let message = clean_error_fragment(message, 160);
    let detail = validation_detail(&parsed);
    let mut out = String::new();
    if !code.is_empty() {
        out.push_str(&format!(" code={code}"));
    }
    if !message.is_empty() {
        out.push_str(&format!(" message={message}"));
    }
    if !detail.is_empty() {
        out.push_str(&format!(" detail=[{detail}]"));
    }
    out
}
fn json_body(raw: &[u8]) -> Result<Value, String> {
    if raw.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_slice(raw).map_err(|_| "gateway status=-1".to_string())
}
pub(crate) fn history_events(raw: &[u8]) -> Vec<Value> {
    let Ok(parsed) = json_body(raw) else {
        return Vec::new();
    };
    let result = parsed.get("result").cloned().unwrap_or(parsed);
    result
        .get("chat_events")
        .and_then(|v| v.as_array())
        .map(|items| items.iter().filter(|i| i.is_object()).cloned().collect())
        .unwrap_or_default()
}
fn assistant_event_text(event: &Value) -> Option<String> {
    let payload = event.get("payload").cloned().unwrap_or(json!({}));
    let legacy = event.get("event_name").and_then(|v| v.as_str()) == Some("message.assistant");
    let compact = event.get("role").and_then(|v| v.as_str()) == Some("assistant")
        && event
            .get("text")
            .and_then(|v| v.as_str())
            .is_some_and(|s| !s.is_empty());
    if !legacy && !compact {
        return None;
    }
    for candidate in [
        event.get("display_text"),
        event.get("text"),
        payload.get("display_text"),
        payload.get("text"),
        payload.get("content"),
    ] {
        if let Some(text) = candidate.and_then(|v| v.as_str()) {
            if !text.is_empty() {
                return Some(text.to_string());
            }
        }
    }
    None
}
pub fn reply_text(result: &Value) -> String {
    let Some(obj) = result.as_object() else {
        return String::new();
    };
    if let Some(body) = obj.get("body") {
        if let Some(text) = body.as_str() {
            return text.to_string();
        }
        if let Some(body) = body.as_object() {
            for key in [
                "text",
                "reply",
                "response",
                "display_text",
                "final",
                "content",
            ] {
                if let Some(text) = body.get(key).and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        return text.to_string();
                    }
                }
            }
            if let Some(events) = body.get("chat_events").and_then(|v| v.as_array()) {
                for event in events.iter().rev() {
                    if let Some(text) = assistant_event_text(event) {
                        return text;
                    }
                }
            }
        }
    }
    obj.get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}
fn assistant_event_view(event: &Value, baseline: i64) -> Option<(String, bool, i64)> {
    // Live gateway shape: top-level replies carry reply_to_message_id=""
    // (empty string), follow-ups carry a real id. Mirror the Python
    // truthiness check: only a non-empty marker rejects the event.
    // Treating "" as a marker made chat poll until timeout even though
    // the reply had already landed in history (proven live 2026-12-25).
    let followup = |value: Option<&Value>| match value {
        Some(Value::String(id)) => !id.is_empty(),
        Some(Value::Null) | None => false,
        Some(_) => true,
    };
    if followup(event.get("reply_to_message_id")) {
        return None;
    }
    let payload = event.get("payload").cloned().unwrap_or(json!({}));
    if followup(payload.get("reply_to_message_id")) {
        return None;
    }
    let seq = safe_seq(event.get("seq"));
    if seq <= baseline {
        return None;
    }
    let legacy = event.get("event_name").and_then(|v| v.as_str()) == Some("message.assistant");
    if !legacy && event.get("role").and_then(|v| v.as_str()) != Some("assistant") {
        return None;
    }
    let mut text = String::new();
    for source in [event, &payload] {
        for key in ["display_text", "text"] {
            if let Some(candidate) = source.get(key).and_then(|v| v.as_str()) {
                if !candidate.is_empty() {
                    text = candidate.to_string();
                    break;
                }
            }
        }
        if !text.is_empty() {
            break;
        }
    }
    if text.is_empty() {
        return None;
    }
    let status = payload
        .get("status")
        .and_then(|v| v.as_str())
        .or_else(|| event.get("status").and_then(|v| v.as_str()));
    let completed = status == Some("completed") || (!legacy && status.is_some());
    Some((text, completed, seq))
}
fn assistant_event_reply(event: &Value, baseline: i64) -> Option<(String, i64)> {
    let (text, completed, seq) = assistant_event_view(event, baseline)?;
    if completed {
        Some((text, seq))
    } else {
        None
    }
}
fn reply_from_raw(raw: &[u8], baseline: i64) -> Option<(String, i64)> {
    let parsed = json_body(raw).ok()?;
    let mut holders = vec![parsed.clone()];
    if let Some(result) = parsed.get("result") {
        if result.is_object() {
            holders.push(result.clone());
        }
    }
    for holder in &holders {
        if let Some(events) = holder.get("chat_events").and_then(|v| v.as_array()) {
            let mut sorted: Vec<&Value> = events.iter().filter(|e| e.is_object()).collect();
            sorted.sort_by_key(|e| safe_seq(e.get("seq")));
            for event in sorted {
                if let Some(found) = assistant_event_reply(event, baseline) {
                    return Some(found);
                }
            }
        }
    }
    for holder in &holders {
        if holder.get("chat_events").is_some_and(|v| v.is_array()) {
            continue;
        }
        for wrapper in [holder.clone(), json!({"body": holder})] {
            let text = reply_text(&wrapper);
            if !text.is_empty() {
                let seq = holder
                    .get("body")
                    .and_then(|b| b.get("seq"))
                    .or_else(|| holder.get("seq"))
                    .map(|v| safe_seq(Some(v)))
                    .unwrap_or(0);
                return Some((text, seq));
            }
        }
    }
    None
}
fn extract_list(result: &Value, keys: &[&str]) -> Vec<Value> {
    let Some(body) = result.get("body") else {
        return Vec::new();
    };
    if let Some(items) = body.as_array() {
        return items.iter().filter(|i| i.is_object()).cloned().collect();
    }
    let Some(body) = body.as_object() else {
        return Vec::new();
    };
    for key in keys {
        if let Some(items) = body.get(*key).and_then(|v| v.as_array()) {
            return items.iter().filter(|i| i.is_object()).cloned().collect();
        }
    }
    if let Some(nested) = body.get("result") {
        return extract_list(&json!({"body": nested}), keys);
    }
    Vec::new()
}
fn prompt_from(req: &ChatRequest) -> String {
    for message in req.messages.iter().rev() {
        if message.get("role").and_then(|v| v.as_str()) != Some("user") {
            continue;
        }
        match message.get("content") {
            Some(Value::String(text)) => return text.clone(),
            Some(Value::Array(parts)) => {
                let texts: Vec<String> = parts
                    .iter()
                    .filter_map(|part| match part {
                        Value::String(s) => Some(s.clone()),
                        Value::Object(obj) => obj
                            .get("text")
                            .and_then(|v| v.as_str())
                            .map(|s| s.to_string()),
                        _ => None,
                    })
                    .collect();
                return texts.join("\n");
            }
            _ => {}
        }
    }
    String::new()
}
/// One validated screenshot ready for the gateway `image` chat item
/// ({type:image, mime_type, data_base64}; live-proven 2026-12-25).
#[derive(Debug, Clone, PartialEq)]
struct AttachedImage {
    mime_type: String,
    data_base64: String,
    bytes: usize,
}

fn is_image_part(obj: &serde_json::Map<String, Value>) -> bool {
    matches!(
        obj.get("type").and_then(Value::as_str),
        Some("image_url") | Some("image") | Some("input_image")
    )
}

fn count_image_parts(content: Option<&Value>) -> usize {
    match content {
        Some(Value::Array(parts)) => parts
            .iter()
            .map(|part| match part {
                Value::Object(obj) if is_image_part(obj) => 1,
                Value::Object(obj) => count_image_parts(obj.get("content")),
                _ => 0,
            })
            .sum(),
        _ => 0,
    }
}

/// Raw (mime, base64) candidate from one image part: OpenAI image_url
/// data-URI, Anthropic source{media_type,data}, or data_base64 field.
fn image_part_payload(obj: &serde_json::Map<String, Value>) -> Option<(String, String)> {
    if let Some(source) = obj.get("source").and_then(Value::as_object) {
        let mime = source
            .get("media_type")
            .and_then(Value::as_str)
            .unwrap_or("image/jpeg");
        if let Some(data) = source.get("data").and_then(Value::as_str) {
            return Some((mime.to_string(), data.to_string()));
        }
    }
    if let Some(data) = obj.get("data_base64").and_then(Value::as_str) {
        let mime = obj
            .get("mime_type")
            .and_then(Value::as_str)
            .unwrap_or("image/jpeg");
        return Some((mime.to_string(), data.to_string()));
    }
    let url = obj
        .get("image_url")
        .and_then(|v| v.get("url").and_then(Value::as_str).or_else(|| v.as_str()))
        .or_else(|| obj.get("url").and_then(Value::as_str))?;
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.split(';').next().unwrap_or("image/jpeg");
    if !meta.contains("base64") {
        return None;
    }
    Some((mime.to_string(), data.to_string()))
}

fn validate_image(mime: &str, data_base64: &str) -> Result<AttachedImage, String> {
    use base64::Engine as _;
    let mime = mime.trim().to_ascii_lowercase();
    if !matches!(
        mime.as_str(),
        "image/jpeg" | "image/png" | "image/webp" | "image/gif"
    ) {
        return Err(format!("unsupported image mime {mime}"));
    }
    let compact: String = data_base64.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() > MAX_IMAGE_BYTES * 4 / 3 + 1024 {
        return Err("image exceeds size cap".to_string());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&compact)
        .map_err(|_| "image is not valid base64".to_string())?;
    if bytes.len() > MAX_IMAGE_BYTES || bytes.len() < 12 {
        return Err("image size out of range".to_string());
    }
    let magic_ok = match mime.as_str() {
        "image/jpeg" => bytes.starts_with(&[0xFF, 0xD8, 0xFF]),
        "image/png" => bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]),
        "image/webp" => bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP",
        "image/gif" => bytes.starts_with(b"GIF8"),
        _ => false,
    };
    if !magic_ok {
        return Err(format!("image bytes do not match {mime}"));
    }
    Ok(AttachedImage {
        mime_type: mime,
        bytes: bytes.len(),
        data_base64: base64::engine::general_purpose::STANDARD.encode(&bytes),
    })
}

/// Latest valid image part in the request (DeskDive: one screenshot
/// per turn). Err carries a short reason when an image was present
/// but unusable, so the prompt can say so instead of guessing.
fn extract_latest_image(req: &ChatRequest) -> Result<Option<AttachedImage>, String> {
    fn scan(content: Option<&Value>) -> Option<Result<AttachedImage, String>> {
        let Some(Value::Array(parts)) = content else {
            return None;
        };
        for part in parts.iter().rev() {
            let Value::Object(obj) = part else { continue };
            if is_image_part(obj) {
                return Some(match image_part_payload(obj) {
                    Some((mime, data)) => validate_image(&mime, &data),
                    None => Err("image part has no data-URI payload".to_string()),
                });
            }
            if let Some(found) = scan(obj.get("content")) {
                return Some(found);
            }
        }
        None
    }
    for message in req.messages.iter().rev() {
        if let Some(found) = scan(message.get("content")) {
            return found.map(Some);
        }
    }
    Ok(None)
}

/// Render state so only the most recent screenshot is described as
/// attached; older ones in history are explicitly not attached.
struct RenderState {
    image_total: usize,
    image_seen: usize,
    image_attached: bool,
}

/// Render one message content value as prompt text.
fn render_content(content: Option<&Value>, state: &mut RenderState) -> String {
    match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| match part {
                Value::String(text) => Some(text.clone()),
                Value::Object(obj) if is_image_part(obj) => {
                    state.image_seen += 1;
                    if state.image_attached && state.image_seen == state.image_total {
                        Some(
                            "[screenshot attached to this chat as an image item: look at it before deciding]"
                                .to_string(),
                        )
                    } else {
                        Some(
                            "[screenshot image not attached to this chat; only the most recent screenshot is attached]"
                                .to_string(),
                        )
                    }
                }
                Value::Object(obj) => match obj.get("type").and_then(Value::as_str) {
                    Some("text") => obj.get("text").and_then(Value::as_str).map(str::to_string),
                    Some("tool_result") => Some(format!(
                        "[tool result {}] {}",
                        obj.get("tool_use_id").and_then(Value::as_str).unwrap_or(""),
                        render_content(obj.get("content"), state)
                    )),
                    _ => obj.get("text").and_then(Value::as_str).map(str::to_string),
                },
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn tool_names(req: &ChatRequest) -> Vec<String> {
    req.tools
        .as_deref()
        .unwrap_or_default()
        .iter()
        .filter_map(|tool| {
            tool.get("function")
                .and_then(|f| f.get("name"))
                .or_else(|| tool.get("name"))
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .collect()
}

/// Full prompt for tool-using clients (DeskDive brain): system, history,
/// tool schemas and an exact reply contract the bridge can parse back
/// into OpenAI tool_calls. Plain single-user chats keep the raw prompt.
fn render_prompt(req: &ChatRequest, image_attached: bool) -> String {
    let tools = req.tools.as_deref().unwrap_or_default();
    if tools.is_empty() && req.messages.len() <= 1 {
        return prompt_from(req);
    }
    let mut out = String::from(
        "[Brain request via muse-cli-bridge]\nYou are the brain of a desktop-control client. Follow the system instructions and conversation below exactly.\n",
    );
    if !tools.is_empty() {
        out.push_str("\n## Tools\n");
        for tool in tools {
            let function = tool.get("function").unwrap_or(tool);
            out.push_str(&format!("- {function}\n"));
        }
    }
    out.push_str("\n## Conversation\n");
    let mut state = RenderState {
        image_total: req
            .messages
            .iter()
            .map(|m| count_image_parts(m.get("content")))
            .sum(),
        image_seen: 0,
        image_attached,
    };
    for message in &req.messages {
        let role = message
            .get("role")
            .and_then(Value::as_str)
            .unwrap_or("user");
        out.push_str(&format!("\n### {role}\n"));
        let text = render_content(message.get("content"), &mut state);
        if !text.is_empty() {
            out.push_str(&text);
            out.push('\n');
        }
        if let Some(calls) = message.get("tool_calls").and_then(Value::as_array) {
            out.push_str(&format!(
                "```tool_calls\n{}\n```\n",
                Value::Array(calls.clone())
            ));
        }
        if role == "tool" {
            if let Some(id) = message.get("tool_call_id").and_then(Value::as_str) {
                out.push_str(&format!("[result for tool call {id}]\n"));
            }
        }
    }
    if !tools.is_empty() {
        out.push_str(
            "\n## Reply format\nReply with plain text to speak or finish. To act, end your reply with exactly one fenced block and nothing after it:\n```tool_calls\n[{\"name\":\"click\",\"arguments\":{\"target\":{\"point\":{\"x\":0.5,\"y\":0.5}}}}]\n```\nUse only the listed tools, with arguments matching their schemas. Coordinates are normalized [0,1]. The most recent screenshot is attached to this chat as an image item: look at it before deciding, base coordinates on what it actually shows, and never guess a target position. If no screenshot is attached, say so instead of guessing.\n",
        );
    }
    out
}

/// Split a brain reply into spoken text and OpenAI-shaped tool calls.
/// Only the exact ```tool_calls fence counts, and only listed tools pass.
fn parse_tool_calls(text: &str, allowed: &[String]) -> (String, Vec<Value>) {
    let Some(start) = text.rfind("```tool_calls") else {
        return (text.trim().to_string(), Vec::new());
    };
    let rest = &text[start + "```tool_calls".len()..];
    let Some(end) = rest.find("```") else {
        return (text.trim().to_string(), Vec::new());
    };
    let Ok(parsed) = serde_json::from_str::<Value>(rest[..end].trim()) else {
        return (text.trim().to_string(), Vec::new());
    };
    let items = match parsed {
        Value::Array(items) => items,
        single @ Value::Object(_) => vec![single],
        _ => return (text.trim().to_string(), Vec::new()),
    };
    let mut calls = Vec::new();
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        if !allowed.iter().any(|known| known == name) {
            continue;
        }
        let arguments = match item.get("arguments") {
            Some(Value::String(raw)) => raw.clone(),
            Some(other) => other.to_string(),
            None => "{}".to_string(),
        };
        calls.push(json!({
            "id": format!("call_{}_{}", &uuid::Uuid::new_v4().simple().to_string()[..8], calls.len()),
            "type": "function",
            "function": {"name": name, "arguments": arguments},
        }));
    }
    if calls.is_empty() {
        return (text.trim().to_string(), Vec::new());
    }
    (text[..start].trim().to_string(), calls)
}

/// The prefix of a partial reply that is safe to stream to the client
/// right now. In tool mode the reply may end with a ```tool_calls fence
/// that must never reach the pill/TTS, so everything from the fence on
/// is held back, as is a trailing partial fence ("``", "```tool_ca"...)
/// that could still become one. Trailing whitespace is held too: the
/// final clean text is trimmed, and streamed text cannot be retracted,
/// so the emitted prefix must stay a prefix of that clean text.
fn streamable_prefix(text: &str, allowed: &[String]) -> String {
    if allowed.is_empty() {
        return text.trim_end().to_string();
    }
    const FENCE: &str = "```tool_calls";
    let safe = match text.find(FENCE) {
        Some(start) => &text[..start],
        None => {
            let mut hold = 0;
            for len in 1..FENCE.len() {
                if text.ends_with(&FENCE[..len]) {
                    hold = len;
                }
            }
            &text[..text.len() - hold]
        }
    };
    safe.trim().to_string()
}

/// Final reply as chunks: the not-yet-streamed suffix of the cleaned
/// text as a delta, tool calls, final marker. `emitted` is what the
/// client already received as incremental deltas for this reply, so
/// the accumulated client text ends up exactly `clean` (append-only
/// gateway text). If the gateway rewrote already-streamed text, no
/// suffix can repair the client copy; emit no delta rather than a
/// duplicated full text.
fn final_chunks_reconciled(
    text: String,
    seq: i64,
    allowed: &[String],
    emitted: &str,
) -> Vec<Chunk> {
    let (clean, calls) = if allowed.is_empty() {
        (text, Vec::new())
    } else {
        parse_tool_calls(&text, allowed)
    };
    let mut chunks = Vec::new();
    let suffix = if emitted.is_empty() {
        clean.as_str()
    } else {
        clean.strip_prefix(emitted).unwrap_or_default()
    };
    if !suffix.is_empty() {
        chunks.push(Chunk::text_delta(suffix.to_string()));
    }
    if !calls.is_empty() {
        chunks.push(Chunk::new(ChunkKind::ToolCall).with_data(Value::Array(calls)));
    }
    let data = if seq > 0 {
        json!({"seq": seq})
    } else {
        json!({})
    };
    chunks.push(Chunk::final_text(clean).with_data(data));
    chunks
}

fn activity_rows(raw: &[u8], since_ms: i64) -> Vec<Value> {
    let Ok(parsed) = json_body(raw) else {
        return Vec::new();
    };
    let result = parsed.get("result").cloned().unwrap_or(parsed);
    let Some(days) = result.get("days").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    let mut rows = Vec::new();
    for day in days {
        let Some(items) = day.get("activities").and_then(|v| v.as_array()) else {
            continue;
        };
        for item in items {
            let ts = item.get("timestamp").and_then(|v| v.as_str()).unwrap_or("");
            let at_ms =
                time::OffsetDateTime::parse(ts, &time::format_description::well_known::Rfc3339)
                    .map(|dt| (dt.unix_timestamp_nanos() / 1_000_000) as i64)
                    .unwrap_or(0);
            if at_ms != 0 && at_ms < since_ms - 1000 {
                continue;
            }
            let take = |key: &str, n: usize| {
                item.get(key)
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .chars()
                    .take(n)
                    .collect::<String>()
            };
            rows.push(json!({
                "type": take("type", 40),
                "title": take("title", 300),
                "status_title": take("status_title", 200),
                "status": take("status", 40),
                "at_ms": at_ms.to_string(),
            }));
            if rows.len() >= 6 {
                return rows;
            }
        }
    }
    rows
}

// --- live client -------------------------------------------------------------------
#[derive(Debug, Clone)]
pub struct NoiseClientConfig {
    pub cookie_path: PathBuf,
    pub ws_url: String,
    pub endpoints: AuthEndpoints,
    pub vm_id: Option<String>,
}
impl NoiseClientConfig {
    pub fn new(cookie_path: PathBuf) -> Self {
        Self {
            cookie_path,
            ws_url: GATEWAY_WS_URL.into(),
            endpoints: AuthEndpoints::default(),
            vm_id: None,
        }
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiveReport {
    pub auth: AuthReport,
    pub websocket_upgrade: bool,
    pub noise_handshake: bool,
    pub read_method: Option<String>,
    pub read_status: Option<u16>,
    pub chat_reply_present: bool,
}
pub struct NoiseClient {
    config: NoiseClientConfig,
    auth: NoiseAuth,
    connection: Mutex<Option<GatewayConnection>>,
    connect_lock: Mutex<()>,
    report: Mutex<LiveReport>,
}
impl NoiseClient {
    pub fn new(config: NoiseClientConfig) -> Self {
        let auth = NoiseAuth::with_endpoints_and_cookie_path(
            config.endpoints.clone(),
            Some(config.cookie_path.clone()),
        );
        Self {
            config,
            auth,
            connection: Mutex::new(None),
            connect_lock: Mutex::new(()),
            report: Mutex::new(LiveReport::default()),
        }
    }
    pub async fn report(&self) -> LiveReport {
        let mut report = self.report.lock().await.clone();
        report.auth = self.auth.report().await;
        report
    }
    async fn open_websocket(&self, url: &str) -> Result<WsStream, String> {
        bridge_core::install_tls_crypto_provider();
        match tokio::time::timeout(WS_CONNECT_TIMEOUT, connect_async(url)).await {
            Ok(Ok((ws, _response))) => Ok(ws),
            Ok(Err(err)) => {
                // Error text can embed the URL (and hatch token): classify
                // only, never propagate it.
                let text = err.to_string();
                if vm_asleep_error(&text) {
                    Err("vm_asleep".into())
                } else {
                    Err("gateway status=-1".into())
                }
            }
            Err(_) => Err("gateway connect timed out".into()),
        }
    }
    pub async fn ensure_connected(&self) -> Result<(), String> {
        if self.connection.lock().await.is_some() {
            return Ok(());
        }
        let _guard = self.connect_lock.lock().await;
        if self.connection.lock().await.is_some() {
            return Ok(());
        }
        let mut cookies = load_cookies(&self.config.cookie_path)?;
        let (vm_id, hatch_token) = self
            .auth
            .authenticate(&cookies, self.config.vm_id.as_deref())
            .await?;
        // authenticate may have persisted a rotation; reload so the
        // wake retries below use the freshest cookie on disk.
        if let Ok(fresh) = load_cookies(&self.config.cookie_path) {
            cookies = fresh;
        }
        let effective_vm = self.config.vm_id.clone().unwrap_or_else(|| vm_id.clone());
        let url = format!(
            "{}?vm_id={}&auth_token={}",
            self.config.ws_url,
            percent_encode(&effective_vm),
            percent_encode(&hatch_token)
        );
        let mut session: Option<WsStream> = None;
        for delay in WAKE_DELAYS_S.iter().copied().map(Some).chain([None]) {
            match self.open_websocket(&url).await {
                Ok(ws) => {
                    session = Some(ws);
                    break;
                }
                Err(err) if err == "vm_asleep" && delay.is_some() => {
                    if !self.auth.wake_vm(&vm_id, &mut cookies).await {
                        return Err("vm_asleep".into());
                    }
                    tokio::time::sleep(Duration::from_secs_f64(delay.unwrap_or_default())).await;
                }
                Err(err) => return Err(err),
            }
        }
        let mut ws = session.ok_or_else(|| "gateway status=-1".to_string())?;
        self.report.lock().await.websocket_upgrade = true;
        let mut peer = NoisePeer::initiator()?;
        let msg1 = peer.write_handshake(&[])?;
        tokio::time::timeout(IO_TIMEOUT, ws.send(WsMessage::Binary(msg1.into())))
            .await
            .map_err(|_| "noise_handshake".to_string())?
            .map_err(|_| "noise_handshake".to_string())?;
        let msg2 = loop {
            let message = tokio::time::timeout(IO_TIMEOUT, ws.next())
                .await
                .map_err(|_| "noise_handshake".to_string())?
                .ok_or_else(|| "noise_handshake".to_string())?
                .map_err(|_| "noise_handshake".to_string())?;
            match message {
                WsMessage::Binary(data) => break data.to_vec(),
                WsMessage::Ping(data) => {
                    let _ = ws.send(WsMessage::Pong(data)).await;
                }
                _ => continue,
            }
        };
        peer.read_handshake(&msg2)?;
        let msg3 = peer.write_handshake(&[])?;
        tokio::time::timeout(IO_TIMEOUT, ws.send(WsMessage::Binary(msg3.into())))
            .await
            .map_err(|_| "noise_handshake".to_string())?
            .map_err(|_| "noise_handshake".to_string())?;
        if !peer.is_finished() {
            return Err("noise handshake did not finish".into());
        }
        let noise = peer.finish()?;
        self.report.lock().await.noise_handshake = true;
        remember_vm_id(&effective_vm);
        *self.connection.lock().await = Some(GatewayConnection {
            ws,
            noise,
            stream: 1,
            chunks: HashMap::new(),
        });
        Ok(())
    }
    pub async fn close(&self) {
        if let Some(mut conn) = self.connection.lock().await.take() {
            let _ = conn.ws.close(None).await;
        }
    }
    /// Auth/check-only cookie keep-alive tick (zero tokens, no wake).
    pub async fn refresh_cookie_once(&self) -> Result<bool, String> {
        self.auth.refresh_cookie_once().await
    }
}

/// Default cookie file: the discovered `noise` credential, else
/// `~/.config/muse-cli/cookies.txt` (same resolution as NoiseEngine).
pub fn default_cookie_path() -> PathBuf {
    discover_credentials()
        .into_iter()
        .find(|c| c.name() == "noise")
        .map(|c| c.path)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_default()
                .join(".config/muse-cli/cookies.txt")
        })
}

/// Spawn the background cookie keep-alive for long-running servers:
/// every `MUSE_BRIDGE_COOKIE_REFRESH_HOURS` (default 6h, `0`
/// disables) one auth/check renews the sliding `hatch_sess`. Silent:
/// failures keep the previous cookie and log nothing. Returns `None`
/// when disabled. Must be called inside a tokio runtime.
pub fn spawn_cookie_keepalive() -> Option<tokio::task::JoinHandle<()>> {
    let interval = crate::cookie_refresh::refresh_interval_from_env()?;
    let auth = NoiseAuth::with_endpoints_and_cookie_path(
        AuthEndpoints::default(),
        Some(default_cookie_path()),
    );
    Some(tokio::spawn(async move {
        loop {
            tokio::time::sleep(interval).await;
            let _ = auth.refresh_cookie_once().await;
        }
    }))
}
impl NoiseClient {
    pub async fn request_raw(
        &self,
        method: &str,
        body: Option<&Value>,
        query: Option<&Value>,
    ) -> Result<Vec<u8>, String> {
        self.ensure_connected().await?;
        let mut guard = self.connection.lock().await;
        let Some(conn) = guard.as_mut() else {
            return Err("gateway status=-1".into());
        };
        match conn.request(method, body, query).await {
            Ok(raw) => Ok(raw),
            Err(err) => {
                // A failed exchange leaves a half-consumed stream and an
                // out-of-sync cipher: drop so the next call reconnects.
                *guard = None;
                Err(err)
            }
        }
    }
    pub async fn send_payload(&self, payload: &Value) -> Result<Value, String> {
        let route = payload
            .get("route")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "unsupported gateway route".to_string())?;
        if logical_route(route).is_none() {
            return Err("unsupported gateway route".into());
        }
        if route == "chat.send" {
            return self.chat_send(payload).await;
        }
        let raw = self
            .request_raw(route, payload.get("body"), payload.get("query"))
            .await?;
        let parsed = json_body(&raw)?;
        if parsed.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            return Ok(json!({"status": 200, "body": parsed}));
        }
        let body = parsed.get("result").cloned().unwrap_or(parsed);
        Ok(json!({"status": 200, "body": body}))
    }
    pub async fn chat_send(&self, payload: &Value) -> Result<Value, String> {
        let body = payload.get("body").cloned().unwrap_or(json!({}));
        let scope = match body.get("session_id") {
            Some(id) if !id.is_null() => json!({"session_id": id}),
            _ => json!({}),
        };
        let mut history_body = json!({"limit": 1});
        if let (Some(dst), Some(src)) = (history_body.as_object_mut(), scope.as_object()) {
            dst.extend(src.clone());
        }
        let baseline_raw = self
            .request_raw("chat.history", Some(&history_body), None)
            .await?;
        let baseline = history_events(&baseline_raw)
            .iter()
            .map(|e| safe_seq(e.get("seq")))
            .max()
            .unwrap_or(0);
        let send_raw = self.request_raw("chat.send", Some(&body), None).await?;
        if let Some((text, seq)) = reply_from_raw(&send_raw, baseline) {
            self.report.lock().await.chat_reply_present = true;
            return Ok(json!({"status": 200, "text": text, "seq": seq}));
        }
        let deadline = Instant::now() + CHAT_POLL_TIMEOUT;
        while Instant::now() < deadline {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let mut poll_body = json!({"limit": 15});
            if let (Some(dst), Some(src)) = (poll_body.as_object_mut(), scope.as_object()) {
                dst.extend(src.clone());
            }
            let raw = self
                .request_raw("chat.history", Some(&poll_body), None)
                .await?;
            if let Some((text, seq)) = reply_from_raw(&raw, baseline) {
                self.report.lock().await.chat_reply_present = true;
                return Ok(json!({"status": 200, "text": text, "seq": seq}));
            }
        }
        Ok(json!({"status": 200, "text": ""}))
    }
    pub async fn subscribe<F>(
        &self,
        method: &str,
        body: &Value,
        mut on_record: F,
        stop: &AtomicBool,
    ) -> Result<(), String>
    where
        F: FnMut(Value),
    {
        self.ensure_connected().await?;
        let mut guard = self.connection.lock().await;
        let Some(conn) = guard.as_mut() else {
            return Err("gateway status=-1".into());
        };
        let sid = conn.open(method, Some(body), None).await?;
        let mut buf: Vec<u8> = Vec::new();
        while !stop.load(Ordering::Relaxed) {
            let frame = match conn
                .read_service_frame(Instant::now() + Duration::from_millis(250))
                .await
            {
                Ok(frame) => frame,
                Err(err) if err.contains("timed out") => continue,
                Err(_) => return Ok(()),
            };
            if frame.stream_id != sid {
                continue;
            }
            match frame.kind {
                Some(service_frame::Kind::Response(resp)) => {
                    buf.extend_from_slice(&resp.body);
                    if resp.end_body && buf.is_empty() {
                        return Ok(());
                    }
                }
                Some(service_frame::Kind::BodyChunk(chunk)) => {
                    buf.extend_from_slice(&chunk.data);
                }
                Some(service_frame::Kind::Reset(_)) => return Ok(()),
                _ => {}
            }
            while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line);
                if line.trim().is_empty() {
                    continue;
                }
                if let Ok(record) = serde_json::from_str::<Value>(line.trim()) {
                    if record.is_object() {
                        on_record(record);
                    }
                }
            }
        }
        Ok(())
    }
    /// Live proof: auth + upgrade + handshake + one real read. Returns
    /// status/count metadata only.
    pub async fn live_probe(&self, read_method: &str) -> Result<LiveReport, String> {
        self.ensure_connected().await?;
        let body = if read_method == "chat.history" {
            json!({"limit": 1})
        } else {
            json!({})
        };
        let raw = self.request_raw(read_method, Some(&body), None).await?;
        let _ = json_body(&raw)?;
        {
            let mut report = self.report.lock().await;
            report.read_method = Some(read_method.to_string());
            report.read_status = Some(200);
        }
        Ok(self.report().await)
    }
}

// --- engine ------------------------------------------------------------------------
pub struct NoiseEngine {
    cookie_path: PathBuf,
    client: Arc<NoiseClient>,
    sub_client: Arc<NoiseClient>,
}
impl NoiseEngine {
    pub fn new() -> Self {
        Self::with_config(NoiseClientConfig::new(default_cookie_path()))
    }
    /// Auth/check-only cookie keep-alive tick (zero tokens, no wake).
    pub async fn refresh_cookie_once(&self) -> Result<bool, String> {
        self.client.refresh_cookie_once().await
    }
    pub fn with_config(config: NoiseClientConfig) -> Self {
        let cookie_path = config.cookie_path.clone();
        Self {
            cookie_path,
            sub_client: Arc::new(NoiseClient::new(config.clone())),
            client: Arc::new(NoiseClient::new(config)),
        }
    }
    pub fn client(&self) -> Arc<NoiseClient> {
        self.client.clone()
    }
    async fn list_route(&self, route: &str, keys: &[&str]) -> Result<Vec<Value>, String> {
        let result = self.client.send_payload(&json!({"route": route})).await?;
        Ok(extract_list(&result, keys))
    }
    pub async fn list(&self, route: &str) -> Result<Vec<Value>, String> {
        match route {
            "goals.list" => self.list_route(route, &["goals", "items", "result"]).await,
            "ideas.list" => {
                self.list_route(route, &["idea_cards", "ideas", "items", "result"])
                    .await
            }
            "feed.list" => {
                self.list_route(route, &["units", "feed", "items", "result"])
                    .await
            }
            "sessions.list" => {
                self.list_route(route, &["sessions", "items", "result"])
                    .await
            }
            _ => Err("unsupported gateway route".into()),
        }
    }
    pub async fn goals(&self) -> Result<Vec<Value>, String> {
        self.list("goals.list").await
    }
    pub async fn ideas(&self) -> Result<Vec<Value>, String> {
        self.list("ideas.list").await
    }
    pub async fn feed(&self) -> Result<Vec<Value>, String> {
        self.list("feed.list").await
    }
    pub async fn sessions(&self) -> Result<Vec<Value>, String> {
        self.list("sessions.list").await
    }
    pub async fn raw(&self, method: &str, body: Value) -> Result<Value, String> {
        if route_for(real_method(method)).is_none() {
            return Err("unknown_route".into());
        }
        if method == "chat.send" {
            return self
                .client
                .send_payload(&json!({"route": "chat.send", "body": body}))
                .await;
        }
        let raw = self.client.request_raw(method, Some(&body), None).await?;
        let parsed = json_body(&raw)?;
        if parsed.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            return Ok(parsed);
        }
        Ok(parsed.get("result").cloned().unwrap_or(parsed))
    }
    pub async fn send_text(&self, text: &str, session_id: Option<&str>) -> Result<String, String> {
        let mut body = json!({"items": [{"type": "text", "text": text}]});
        if let Some(id) = session_id {
            body["session_id"] = json!(id);
        }
        let result = self
            .client
            .send_payload(&json!({"route": "chat.send", "body": body}))
            .await?;
        Ok(reply_text(&result))
    }
}
impl Default for NoiseEngine {
    fn default() -> Self {
        Self::new()
    }
}
#[async_trait]
impl Engine for NoiseEngine {
    fn name(&self) -> &str {
        "noise"
    }
    fn capabilities(&self) -> BTreeSet<String> {
        ["chat", "code", "goals", "ideas", "feed", "sessions"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }
    async fn health(&self) -> Health {
        if !self.cookie_path.exists() {
            return Health::with_detail(
                HealthStatus::MissingAuth,
                "no cookie file at the configured path; run: muse-cli auth export",
            );
        }
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&self.cookie_path)
            .map(|m| m.permissions().mode() & 0o777)
            .unwrap_or(0);
        if mode != 0o600 {
            return Health::with_detail(HealthStatus::Degraded, "cookie file must be mode 0600");
        }
        if !cookie_keys(&self.cookie_path).contains("hatch_sess") {
            return Health::with_detail(
                HealthStatus::MissingAuth,
                "cookie jar has no hatch_sess cookie",
            );
        }
        Health::ok()
    }
    fn chat(&self, req: ChatRequest) -> ChunkStream {
        // Real streaming: the producer task pushes each chunk the moment
        // a history poll observes it; the client sees deltas during the
        // turn, not one burst at the end. Dropping the stream closes
        // the channel and the producer stops polling.
        let client = self.client.clone();
        let sub_client = self.sub_client.clone();
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Chunk, bridge_core::BridgeError>>(64);
        tokio::spawn(async move {
            chat_stream(client, sub_client, req, tx).await;
        });
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
    async fn close(&self) {
        self.client.close().await;
    }
}

// --- dedicated brain session -------------------------------------------------------
// When MUSE_BRIDGE_BRAIN_SESSION_NAME is set (e.g. DeskDive) and a brain
// request carries no session_id, chat_stream resolves a dedicated,
// persistent gateway session instead of falling into the main chat.
// The id is persisted under ~/.config/muse-cli-bridge/ (mode 0600);
// session.start creates it once and session.rename names it. Any failure
// is a clear error chunk: never a silent fallback to the main chat.
fn brain_session_name() -> Option<String> {
    std::env::var("MUSE_BRIDGE_BRAIN_SESSION_NAME")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn brain_session_slug(name: &str) -> String {
    let mut slug = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-').to_string();
    if slug.is_empty() {
        "brain".to_string()
    } else {
        slug
    }
}

fn brain_session_path_in(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("brain-session-{}.json", brain_session_slug(name)))
}

fn brain_session_path(name: &str) -> PathBuf {
    let dir = dirs::home_dir()
        .unwrap_or_default()
        .join(".config/muse-cli-bridge");
    brain_session_path_in(&dir, name)
}

/// Extract a session id from common gateway shapes:
/// {session_id}, {id}, {result:{session_id|id|session:{...}}}, {session:{...}}.
fn extract_session_id(value: &Value) -> Option<String> {
    fn direct(value: &Value) -> Option<String> {
        for key in ["session_id", "sessionId", "id"] {
            if let Some(id) = value.get(key).and_then(Value::as_str) {
                let id = id.trim();
                if !id.is_empty() {
                    return Some(id.to_string());
                }
            }
        }
        None
    }
    if let Some(id) = direct(value) {
        return Some(id);
    }
    for key in ["result", "session", "data", "body"] {
        if let Some(nested) = value.get(key) {
            if let Some(id) = extract_session_id(nested) {
                return Some(id);
            }
        }
    }
    None
}

fn read_persisted_brain_session(path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(path).ok()?;
    let parsed: Value = serde_json::from_str(&raw).ok()?;
    extract_session_id(&parsed)
}

fn persist_brain_session(path: &Path, name: &str, session_id: &str) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|_| "brain session: cannot create config dir".to_string())?;
    }
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let payload = json!({"name": name, "session_id": session_id}).to_string();
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| "brain session: cannot write session file".to_string())?;
    file.write_all(payload.as_bytes())
        .and_then(|_| file.write_all(b"\n"))
        .map_err(|_| "brain session: cannot write session file".to_string())?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|_| "brain session: cannot chmod session file".to_string())?;
    Ok(())
}

fn brain_session_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// session.start envelope (live-proven shape): {method, params}.
/// The gateway validates params origin/lifecycle; title adoption in
/// resolve_brain_session covers gateways that reject creation here.
fn brain_session_start_body(name: &str) -> Value {
    json!({
        "method": "/api/session/start",
        "params": {"origin": "side_chat", "lifecycle": "persistent", "title": name}
    })
}

/// Find a non-primary, unarchived session by exact title in a
/// sessions.list reply ({sessions:[...]} or {result:{sessions:[...]}}).
fn find_session_by_title(list_reply: &Value, name: &str) -> Option<String> {
    let sessions = list_reply
        .get("sessions")
        .or_else(|| list_reply.get("result").and_then(|r| r.get("sessions")))
        .and_then(Value::as_array)?;
    sessions.iter().find_map(|session| {
        let title = session.get("title").and_then(Value::as_str)?.trim();
        if !title.eq_ignore_ascii_case(name.trim())
            || session.get("is_primary").and_then(Value::as_bool) == Some(true)
            || session.get("archived").and_then(Value::as_bool) == Some(true)
        {
            return None;
        }
        session
            .get("session_id")
            .and_then(Value::as_str)
            .map(str::to_string)
    })
}

async fn resolve_brain_session(client: &NoiseClient, name: &str) -> Result<String, String> {
    // Serialize first-time creation so parallel brain requests cannot
    // each create (and persist over) a different dedicated session.
    let _guard = brain_session_lock().lock().await;
    let path = brain_session_path(name);
    if let Some(id) = read_persisted_brain_session(&path) {
        return Ok(id);
    }
    // Adopt an existing session titled exactly like the brain (e.g. a
    // side chat created for it) before trying to create one.
    if let Ok(raw) = client
        .request_raw("sessions.list", Some(&json!({})), None)
        .await
    {
        if let Ok(parsed) = json_body(&raw) {
            let result = parsed.get("result").cloned().unwrap_or(parsed);
            if let Some(id) = find_session_by_title(&result, name) {
                persist_brain_session(&path, name, &id)?;
                return Ok(id);
            }
        }
    }
    let raw = client
        .request_raw("session.start", Some(&brain_session_start_body(name)), None)
        .await
        .map_err(|err| {
            format!(
                "session.start failed: {err}; create a side chat titled '{name}' and retry to adopt it"
            )
        })?;
    let parsed = json_body(&raw).map_err(|err| format!("session.start failed: {err}"))?;
    if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        let detail = gateway_error_detail(&raw);
        return Err(format!(
            "session.start failed: gateway error{detail}; create a side chat titled '{name}' and retry to adopt it"
        ));
    }
    let session_id = match extract_session_id(&parsed) {
        Some(id) => id,
        None => {
            let keys: Vec<&str> = parsed
                .as_object()
                .map(|o| o.keys().map(String::as_str).collect())
                .unwrap_or_default();
            let result_keys: Vec<&str> = parsed
                .get("result")
                .and_then(Value::as_object)
                .map(|o| o.keys().map(String::as_str).collect())
                .unwrap_or_default();
            return Err(format!(
                "session.start failed: no session id in gateway reply (keys={keys:?} result_keys={result_keys:?})"
            ));
        }
    };
    persist_brain_session(&path, name, &session_id)?;
    // Naming is best-effort; the persisted id is what routes requests.
    // Live shape: {session_id, title} (name -> 400).
    let _ = client
        .request_raw(
            "session.rename",
            Some(&json!({"session_id": session_id, "title": name})),
            None,
        )
        .await;
    Ok(session_id)
}

/// Persona prefix applied only to dedicated brain sessions: in that
/// session the agent literally is the named resident agent.
fn apply_brain_persona(prompt: String, dedicated_name: Option<&str>) -> String {
    match dedicated_name {
        None => prompt,
        Some(name) => format!(
            "[Sessão dedicada: {name}]\nVocê é o {name}, o agente residente na tela do Rian. Nesta sessão você é literalmente o {name}, não um assistente genérico. Responda curto, em pt-BR. Quando houver tools listadas, execute por elas em vez de só descrever. Seu texto é falado e exibido no HUD do Rian, então seja direto e sem rodeios.\n\n{prompt}"
        ),
    }
}

type ChunkTx = tokio::sync::mpsc::Sender<Result<Chunk, bridge_core::BridgeError>>;

/// One brain turn, streamed: every chunk is pushed to `tx` in the poll
/// cycle that observes it. Returns early when the receiver is gone
/// (client disconnect), so a dropped stream stops the history polling
/// instead of running the turn to completion in the background.
async fn chat_stream(
    client: Arc<NoiseClient>,
    sub_client: Arc<NoiseClient>,
    req: ChatRequest,
    tx: ChunkTx,
) {
    let allowed_tools = tool_names(&req);
    // Dedicated brain session: only when the request has no session of
    // its own and MUSE_BRIDGE_BRAIN_SESSION_NAME is configured. Failure
    // is an explicit error, never a silent fall into the main chat.
    let dedicated_name = if req.session_id.is_none() {
        brain_session_name()
    } else {
        None
    };
    let effective_session_id = match &req.session_id {
        Some(id) => Some(id.clone()),
        None => match &dedicated_name {
            Some(name) => match resolve_brain_session(&client, name).await {
                Ok(id) => Some(id),
                Err(err) => {
                    eprintln!("brain dedicated session '{name}' unavailable: {err}");
                    let _ = tx
                        .send(Ok(Chunk::new(ChunkKind::Error).with_data(json!({
                            "error": format!(
                                "brain dedicated session '{name}' unavailable: {err}; refusing to fall back to the main chat"
                            )
                        }))))
                        .await;
                    return;
                }
            },
            None => None,
        },
    };
    // Vision: latest screenshot rides as a gateway image item
    // ({type:image, mime_type, data_base64}); invalid images degrade
    // to an explicit note, never a silent placeholder guess.
    let (image, image_error) = match extract_latest_image(&req) {
        Ok(image) => (image, None),
        Err(err) => (None, Some(err)),
    };
    let mut prompt = render_prompt(&req, image.is_some());
    if image.is_some() && !prompt.contains("screenshot attached") {
        prompt.push_str(
            "\n[screenshot attached to this chat as an image item: look at it before deciding]",
        );
    }
    if let Some(err) = &image_error {
        eprintln!("brain screenshot dropped: {err}");
        prompt.push_str(&format!("\n[screenshot could not be attached: {err}]"));
    }
    let prompt = apply_brain_persona(prompt, dedicated_name.as_deref());
    let mut items = vec![json!({"type": "text", "text": prompt})];
    if let Some(image) = &image {
        items.push(json!({
            "type": "image",
            "mime_type": image.mime_type,
            "data_base64": image.data_base64,
        }));
    }
    let mut body = json!({"items": items});
    let scope = match &effective_session_id {
        Some(id) => {
            body["session_id"] = json!(id);
            json!({"session_id": id})
        }
        None => json!({}),
    };
    let scoped = |mut value: Value| {
        if let (Some(dst), Some(src)) = (value.as_object_mut(), scope.as_object()) {
            dst.extend(src.clone());
        }
        value
    };
    let baseline_raw = match client
        .request_raw("chat.history", Some(&scoped(json!({"limit": 1}))), None)
        .await
    {
        Ok(raw) => raw,
        Err(err) => {
            let _ = tx
                .send(Ok(
                    Chunk::new(ChunkKind::Error).with_data(json!({"error": err}))
                ))
                .await;
            return;
        }
    };
    let baseline = history_events(&baseline_raw)
        .iter()
        .map(|e| safe_seq(e.get("seq")))
        .max()
        .unwrap_or(0);
    // Text already streamed to the client, per assistant seq, plus the
    // concatenation for the no-final tail. Shared by the subscribe
    // phase and the history-poll fallback so neither duplicates text
    // the other already emitted.
    let mut emitted: HashMap<i64, String> = HashMap::new();
    let mut emitted_total = String::new();
    let mut frozen: HashSet<i64> = HashSet::new();
    // Subscribe phase setup: chat.subscribe pushes real delta records
    // (delta.message_start / delta.text_append / delta.message_done,
    // ~25ms cadence, proven live 2026-12-26) while chat.history only
    // exposes a frozen fragment then the completed text. Subscribe
    // must be established before chat.send so no delta is missed; if
    // it cannot establish, the history poll below still runs.
    let stream_debug = std::env::var_os("MUSE_BRIDGE_STREAM_DEBUG").is_some();
    let mut subscribe_stop: Option<Arc<AtomicBool>> = None;
    let mut records: Option<tokio::sync::mpsc::UnboundedReceiver<Value>> = None;
    if let Some(session_id) = &effective_session_id {
        let stop = Arc::new(AtomicBool::new(false));
        let (rec_tx, mut rec_rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
        let sub = sub_client.clone();
        let stop_task = stop.clone();
        let sub_body = json!({"session_id": session_id});
        tokio::spawn(async move {
            let _ = sub
                .subscribe(
                    "chat.subscribe",
                    &sub_body,
                    move |record| {
                        let _ = rec_tx.send(record);
                    },
                    &stop_task,
                )
                .await;
        });
        // First record (snapshot/status) proves the subscription is
        // live. Drain pre-send records: only this turn's deltas count.
        match tokio::time::timeout(Duration::from_secs(4), rec_rx.recv()).await {
            Ok(Some(_)) => {
                while rec_rx.try_recv().is_ok() {}
                subscribe_stop = Some(stop);
                records = Some(rec_rx);
            }
            _ => {
                stop.store(true, Ordering::Relaxed);
                if stream_debug {
                    eprintln!("[stream-debug] subscribe not established; history fallback");
                }
            }
        }
    }
    let send_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let send_raw = match client.request_raw("chat.send", Some(&body), None).await {
        Ok(raw) => raw,
        Err(err) => {
            eprintln!("brain chat.send failed: {err}");
            let _ = tx
                .send(Ok(
                    Chunk::new(ChunkKind::Error).with_data(json!({"error": err}))
                ))
                .await;
            return;
        }
    };
    let mut seen: HashMap<i64, String> = HashMap::new();
    let mut finished: HashSet<i64> = HashSet::new();
    let mut activities: HashSet<(String, String)> = HashSet::new();
    let mut activity_pending = false;
    let deadline = Instant::now() + CHAT_POLL_TIMEOUT;
    let mut last_change = Instant::now();
    let mut sent_final = 0usize;
    // Subscribe consumption: forward text_append deltas as they land.
    // Any exit other than message_done / disconnect falls through to
    // the history poll, which reconciles against `emitted`.
    if let (Some(mut rec_rx), Some(stop)) = (records.take(), subscribe_stop.take()) {
        let session_id = effective_session_id.clone().unwrap_or_default();
        let mut accepted: HashSet<String> = HashSet::new();
        let mut accumulated: HashMap<String, String> = HashMap::new();
        let mut message_seq: HashMap<String, i64> = HashMap::new();
        let mut saw_start = false;
        let phase_started = Instant::now();
        let mut last_record = Instant::now();
        let subscribe_deadline = Instant::now() + CHAT_POLL_TIMEOUT;
        'subscribe: loop {
            let idle_limit = if saw_start {
                Duration::from_secs(30)
            } else {
                Duration::from_secs(15)
            };
            let idle_since = if saw_start {
                last_record
            } else {
                phase_started
            };
            if Instant::now() >= subscribe_deadline || idle_since.elapsed() >= idle_limit {
                break 'subscribe;
            }
            let record = match tokio::time::timeout(Duration::from_millis(250), rec_rx.recv()).await
            {
                Ok(Some(record)) => record,
                Ok(None) => break 'subscribe,
                Err(_) => continue 'subscribe,
            };
            last_record = Instant::now();
            let event = record.get("event").and_then(Value::as_str).unwrap_or("");
            let payload = record.get("payload").cloned().unwrap_or_else(|| json!({}));
            if let Some(sid) = payload.get("session_id").and_then(Value::as_str) {
                if sid != session_id {
                    continue 'subscribe;
                }
            }
            let followup = |value: Option<&Value>| match value {
                Some(Value::String(id)) => !id.is_empty(),
                Some(Value::Null) | None => false,
                Some(_) => true,
            };
            match event {
                "delta.message_start" => {
                    if stream_debug {
                        eprintln!(
                            "[stream-debug] message_start seq={} message_seq={} baseline={baseline} reply_followup={} parent_followup={} session_match={}",
                            safe_seq(record.get("seq")),
                            safe_seq(payload.get("message_seq")),
                            followup(payload.get("reply_to_message_id")),
                            followup(payload.get("parent_agent_id")),
                            payload.get("session_id").and_then(Value::as_str)
                                == Some(session_id.as_str())
                        );
                    }
                    // parent_agent_id is set even for top-level replies
                    // (proven live); reply_to_message_id is the followup
                    // marker, same rule as the history path.
                    if followup(payload.get("reply_to_message_id")) {
                        continue 'subscribe;
                    }
                    let seq = safe_seq(payload.get("message_seq"));
                    if seq <= baseline {
                        continue 'subscribe;
                    }
                    if let Some(id) = payload.get("message_id").and_then(Value::as_str) {
                        accepted.insert(id.to_string());
                        message_seq.insert(id.to_string(), seq);
                        saw_start = true;
                        if stream_debug {
                            eprintln!("[stream-debug] subscribe message_start seq={seq}");
                        }
                    }
                }
                "delta.text_append" => {
                    let Some(id) = payload.get("message_id").and_then(Value::as_str) else {
                        continue 'subscribe;
                    };
                    if !accepted.contains(id) {
                        continue 'subscribe;
                    }
                    let Some(text) = payload.get("text").and_then(Value::as_str) else {
                        continue 'subscribe;
                    };
                    let full = accumulated.entry(id.to_string()).or_default();
                    full.push_str(text);
                    let seq = message_seq.get(id).copied().unwrap_or(0);
                    if seq > 0 && !frozen.contains(&seq) {
                        let target = streamable_prefix(full, &allowed_tools);
                        let already = emitted.get(&seq).cloned().unwrap_or_default();
                        match target.strip_prefix(&already) {
                            Some(delta) if !delta.is_empty() => {
                                let delta = delta.to_string();
                                emitted.insert(seq, target);
                                emitted_total.push_str(&delta);
                                let chunk = Chunk::text_delta(delta).with_data(json!({"seq": seq}));
                                if tx.send(Ok(chunk)).await.is_err() {
                                    stop.store(true, Ordering::Relaxed);
                                    return;
                                }
                            }
                            Some(_) => {}
                            None => {
                                frozen.insert(seq);
                            }
                        }
                    }
                }
                "delta.message_done" => {
                    let Some(id) = payload.get("message_id").and_then(Value::as_str) else {
                        continue 'subscribe;
                    };
                    if !accepted.contains(id) {
                        continue 'subscribe;
                    }
                    let seq = message_seq.get(id).copied().unwrap_or(0);
                    let mut full = accumulated.get(id).cloned().unwrap_or_default();
                    if full.is_empty() {
                        if let Some(transcript) = payload.get("transcript").and_then(Value::as_str)
                        {
                            full = transcript.to_string();
                        }
                    }
                    stop.store(true, Ordering::Relaxed);
                    if full.is_empty() && emitted_total.is_empty() {
                        // Let the history poll decide (empty reply vs
                        // a final the subscription did not carry).
                        break 'subscribe;
                    }
                    let already = emitted.get(&seq).cloned().unwrap_or_default();
                    for chunk in final_chunks_reconciled(full, seq, &allowed_tools, &already) {
                        if tx.send(Ok(chunk)).await.is_err() {
                            return;
                        }
                    }
                    return;
                }
                "agent.status" => {
                    if let Some(text) = payload.get("activity_text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            let chunk = Chunk::new(ChunkKind::Activity).with_data(json!({
                                "type": "agent.status",
                                "title": text,
                            }));
                            if tx.send(Ok(chunk)).await.is_err() {
                                stop.store(true, Ordering::Relaxed);
                                return;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        stop.store(true, Ordering::Relaxed);
        if stream_debug {
            eprintln!("[stream-debug] subscribe phase ended; history fallback");
        }
    }
    let turn_started = Instant::now();
    let mut cycle: u64 = 0;
    while Instant::now() < deadline {
        if cycle > 0 {
            tokio::time::sleep(CHAT_STREAM_INTERVAL).await;
        }
        cycle += 1;
        let mut changed = false;
        let poll_started = Instant::now();
        if let Ok(raw) = client
            .request_raw("chat.history", Some(&scoped(json!({"limit": 6}))), None)
            .await
        {
            if stream_debug {
                eprintln!(
                    "[stream-debug] cycle={cycle} t={:.3}s history_rtt={:.3}s bytes={}",
                    turn_started.elapsed().as_secs_f64(),
                    poll_started.elapsed().as_secs_f64(),
                    raw.len()
                );
            }
            let mut events = history_events(&raw);
            events.sort_by_key(|e| safe_seq(e.get("seq")));
            for event in &events {
                let Some((text, completed, seq)) = assistant_event_view(event, baseline) else {
                    continue;
                };
                if stream_debug {
                    eprintln!(
                        "[stream-debug] cycle={cycle} seq={seq} completed={completed} text_len={}",
                        text.len()
                    );
                }
                if completed {
                    if finished.insert(seq) {
                        sent_final += 1;
                        changed = true;
                        let already = emitted.get(&seq).cloned().unwrap_or_default();
                        for chunk in final_chunks_reconciled(text, seq, &allowed_tools, &already) {
                            if chunk.kind == ChunkKind::TextDelta {
                                emitted_total.push_str(&chunk.text);
                            }
                            if tx.send(Ok(chunk)).await.is_err() {
                                return;
                            }
                        }
                    }
                } else {
                    let previous = seen.get(&seq).cloned().unwrap_or_default();
                    if text != previous {
                        seen.insert(seq, text.clone());
                        changed = true;
                        if !frozen.contains(&seq) {
                            let target = streamable_prefix(&text, &allowed_tools);
                            let already = emitted.get(&seq).cloned().unwrap_or_default();
                            match target.strip_prefix(&already) {
                                Some(delta) if !delta.is_empty() => {
                                    let delta = delta.to_string();
                                    emitted.insert(seq, target);
                                    emitted_total.push_str(&delta);
                                    let chunk =
                                        Chunk::text_delta(delta).with_data(json!({"seq": seq}));
                                    if tx.send(Ok(chunk)).await.is_err() {
                                        return;
                                    }
                                }
                                Some(_) => {}
                                None => {
                                    frozen.insert(seq);
                                }
                            }
                        }
                    }
                }
            }
        }
        if cycle % CHAT_ACTIVITY_EVERY == 1 {
            if let Ok(raw) = client
                .request_raw("activity.list", None, Some(&json!({"limit": 6})))
                .await
            {
                for row in activity_rows(&raw, send_ms) {
                    let key = (
                        row.get("type")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                        row.get("title")
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_string(),
                    );
                    let status = row.get("status").and_then(|v| v.as_str()).unwrap_or("");
                    activity_pending = matches!(
                        status.to_ascii_lowercase().as_str(),
                        "running" | "in_progress" | "pending" | "active" | "working" | "started"
                    );
                    if activities.insert(key) {
                        changed = true;
                        let chunk = Chunk::new(ChunkKind::Activity).with_data(row);
                        if tx.send(Ok(chunk)).await.is_err() {
                            return;
                        }
                    }
                }
            }
        }
        if changed {
            last_change = Instant::now();
        }
        if sent_final > 0 {
            break;
        }
        let idle_limit = if allowed_tools.is_empty() {
            CHAT_STREAM_IDLE
        } else {
            CHAT_STREAM_IDLE_TOOLS
        };
        if !seen.is_empty() && !activity_pending && last_change.elapsed() >= idle_limit {
            break;
        }
    }
    if sent_final == 0 {
        match reply_from_raw(&send_raw, baseline) {
            Some((text, seq)) => {
                let already = emitted.get(&seq).cloned().unwrap_or_default();
                for chunk in final_chunks_reconciled(text, seq, &allowed_tools, &already) {
                    if tx.send(Ok(chunk)).await.is_err() {
                        return;
                    }
                }
            }
            // Partial text already reached the client: close the turn
            // with it instead of an error after visible content.
            None if !emitted_total.is_empty() => {
                let _ = tx.send(Ok(Chunk::final_text(emitted_total))).await;
            }
            None => {
                let _ = tx
                    .send(Ok(Chunk::new(ChunkKind::Error)
                        .with_data(json!({"error": "empty gateway reply"}))))
                    .await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_cookie(content: &str) -> (tempfile_dir::Dir, PathBuf) {
        let dir = tempfile_dir::Dir::new();
        let path = dir.path().join("cookies.txt");
        let mut f = std::fs::File::create(&path).unwrap();
        f.write_all(content.as_bytes()).unwrap();
        (dir, path)
    }
    mod tempfile_dir {
        use std::path::{Path, PathBuf};
        pub struct Dir(PathBuf);
        impl Dir {
            pub fn new() -> Self {
                let path =
                    std::env::temp_dir().join(format!("noise-test-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir_all(&path).unwrap();
                Self(path)
            }
            pub fn path(&self) -> &Path {
                &self.0
            }
        }
        impl Drop for Dir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
    }

    #[test]
    fn brain_prompt_renders_system_tools_history_and_attached_image() {
        let mut req = ChatRequest::new(vec![
            json!({"role": "system", "content": "be brief"}),
            json!({"role": "user", "content": [
                {"type": "text", "text": "click ok"},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,AAAA"}}
            ]}),
            json!({"role": "tool", "tool_call_id": "call_1", "content": "done"}),
        ]);
        req.tools = Some(vec![json!({"type": "function", "function": {
            "name": "click", "description": "click", "parameters": {"type": "object"}
        }})]);
        let prompt = render_prompt(&req, true);
        assert!(prompt.contains("be brief"));
        assert!(prompt.contains("click ok"));
        assert!(prompt.contains("screenshot attached to this chat as an image item"));
        assert!(!prompt.contains("screenshot image not attached"));
        assert!(render_prompt(&req, false).contains("screenshot image not attached"));
        assert!(!prompt.contains("base64,AAAA"));
        assert!(prompt.contains("result for tool call call_1"));
        assert!(prompt.contains("```tool_calls"));
        assert_eq!(tool_names(&req), vec!["click".to_string()]);
    }

    #[test]
    fn latest_image_extracted_validated_and_rejected_when_bad() {
        use base64::Engine as _;
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0];
        jpeg.extend_from_slice(&[0u8; 32]);
        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg);
        let req = ChatRequest::new(vec![
            json!({"role": "user", "content": [
                {"type": "image_url", "image_url": {"url": "data:image/png;base64,iVBORw0KGgo="}}
            ]}),
            json!({"role": "user", "content": [
                {"type": "text", "text": "olha"},
                {"type": "image_url", "image_url": {"url": format!("data:image/jpeg;base64,{b64}")}}
            ]}),
        ]);
        let image = extract_latest_image(&req).unwrap().expect("image");
        assert_eq!(image.mime_type, "image/jpeg");
        assert_eq!(image.bytes, jpeg.len());
        assert_eq!(image.data_base64, b64);
        // Wrong magic for the declared mime is refused, not attached.
        let bad = ChatRequest::new(vec![json!({"role": "user", "content": [
            {"type": "image_url", "image_url": {"url": format!("data:image/png;base64,{b64}")}}
        ]})]);
        assert!(extract_latest_image(&bad).is_err());
        // No image at all is a clean None.
        let none = ChatRequest::user_prompt("oi");
        assert_eq!(extract_latest_image(&none).unwrap(), None);
        // Anthropic source shape also extracts.
        let anthropic = ChatRequest::new(vec![json!({"role": "user", "content": [
            {"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": b64}}
        ]})]);
        assert!(extract_latest_image(&anthropic).unwrap().is_some());
    }

    #[test]
    fn chunk_frames_split_and_reassemble_large_payloads() {
        let payload = vec![7u8; NOISE_CHUNK_PAYLOAD * 2 + 123];
        let frames = chunk_frames(&payload, 42);
        assert_eq!(frames.len(), 3);
        let mut chunks: HashMap<i64, HashMap<u32, Vec<u8>>> = HashMap::new();
        let mut joined = None;
        for frame in &frames {
            assert!(frame.len() < 65535);
            let decoded = NoiseTransportFrame::decode(frame.as_slice()).unwrap();
            assert_eq!(decoded.chunk_id, 42);
            joined = reassemble_chunk(
                &mut chunks,
                decoded.chunk_id,
                decoded.chunk_index,
                decoded.total_chunks,
                decoded.payload,
            );
        }
        assert_eq!(joined, Some(payload));
        assert_eq!(chunk_frames(b"small", 1).len(), 1);
    }

    #[test]
    fn plain_single_user_prompt_is_unchanged() {
        let req = ChatRequest::user_prompt("pong?");
        assert_eq!(render_prompt(&req, false), "pong?");
    }

    #[test]
    fn tool_call_fence_parses_only_listed_tools() {
        let allowed = vec!["click".to_string()];
        let reply = "Vou clicar.\n```tool_calls\n[{\"name\":\"click\",\"arguments\":{\"target\":{\"point\":{\"x\":0.5,\"y\":0.25}}}}]\n```";
        let (clean, calls) = parse_tool_calls(reply, &allowed);
        assert_eq!(clean, "Vou clicar.");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0]["function"]["name"], "click");
        assert!(calls[0]["function"]["arguments"]
            .as_str()
            .unwrap()
            .contains("0.25"));
        let (_, none) = parse_tool_calls(
            "```tool_calls\n[{\"name\":\"shell\",\"arguments\":{}}]\n```",
            &allowed,
        );
        assert!(none.is_empty());
        let chunks = final_chunks_reconciled(reply.to_string(), 7, &allowed, "");
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[1].kind, ChunkKind::ToolCall);
    }

    #[test]
    fn streamable_prefix_holds_back_tool_fence() {
        let allowed = vec!["click".to_string()];
        assert_eq!(
            streamable_prefix("Vou clicar agora", &allowed),
            "Vou clicar agora"
        );
        assert_eq!(streamable_prefix("Vou clicar ", &allowed), "Vou clicar");
        assert_eq!(
            streamable_prefix("Vou clicar.\n``", &allowed),
            "Vou clicar."
        );
        assert_eq!(
            streamable_prefix("Vou clicar.\n```tool_ca", &allowed),
            "Vou clicar."
        );
        assert_eq!(
            streamable_prefix(
                "Vou clicar.\n```tool_calls\n[{\"name\":\"click\"}]\n```",
                &allowed
            ),
            "Vou clicar."
        );
        // A code fence that is not tool_calls is released once disambiguated.
        assert_eq!(
            streamable_prefix("Veja:\n```rust\nfn main() {}", &allowed),
            "Veja:\n```rust\nfn main() {}"
        );
        assert_eq!(streamable_prefix("  oi  ", &[]), "  oi");
    }

    #[test]
    fn final_chunks_reconcile_streamed_prefix() {
        let allowed = vec!["click".to_string()];
        let reply = "Vou clicar.\n```tool_calls\n[{\"name\":\"click\",\"arguments\":{}}]\n```";
        // Everything already streamed: no duplicate delta, calls + final.
        let chunks = final_chunks_reconciled(reply.to_string(), 7, &allowed, "Vou clicar.");
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0].kind, ChunkKind::ToolCall);
        assert_eq!(chunks[1].kind, ChunkKind::Final);
        // Partial prefix streamed: only the suffix delta follows.
        let chunks = final_chunks_reconciled(reply.to_string(), 7, &allowed, "Vou");
        assert_eq!(chunks[0].kind, ChunkKind::TextDelta);
        assert_eq!(chunks[0].text, " clicar.");
    }

    #[test]
    fn cookies_json_jar_and_kv_formats() {
        let (_d, p) = temp_cookie(r#"{"cookies":{"hatch_sess":"a","other":"b"}}"#);
        let loaded = load_cookies(&p).unwrap();
        assert!(loaded.contains("hatch_sess=a"));
        assert!(cookie_keys(&p).contains("hatch_sess"));
        let jar = "# Netscape HTTP Cookie File\n#HttpOnly_.muse.ai\tTRUE\t/\tTRUE\t0\thatch_sess\tsecret\nother.com\tTRUE\t/\tTRUE\t0\thatch_sess\twrong\n";
        let (_d, p) = temp_cookie(jar);
        assert_eq!(load_cookies(&p).unwrap(), "hatch_sess=secret");
        let (_d, p) = temp_cookie("hatch_sess=abc; other=def\n");
        assert!(load_cookies(&p).unwrap().contains("hatch_sess=abc"));
        let (_d, p) = temp_cookie("other=def\n");
        let err = load_cookies(&p).unwrap_err();
        assert!(!err.contains("def"));
    }

    #[test]
    fn golden_transport_frame_and_envelope() {
        // NoiseTransportFrame{chunk_id:1, chunk_index:0, total_chunks:1,
        // payload:"hi"} — proto3 omits zero chunk_index.
        let frame = frame_payload(1, 0, 1, b"hi");
        assert_eq!(frame, vec![0x08, 0x01, 0x18, 0x01, 0x22, 0x02, b'h', b'i']);
        let decoded = NoiseTransportFrame::decode(frame.as_slice()).unwrap();
        assert_eq!(decoded.chunk_id, 1);
        assert_eq!(decoded.payload, b"hi");
        let outer = ServiceRequest {
            service: 0,
            payload: vec![1, 2, 3],
        };
        let bytes = outer.encode_to_vec();
        assert_eq!(bytes, vec![0x12, 0x03, 1, 2, 3]);
        let frame = ServiceFrame {
            stream_id: 7,
            kind: Some(service_frame::Kind::Request(ApplicationRequest {
                verb: "GET".into(),
                path: "/goals".into(),
                headers: vec![],
                body: vec![],
                end_body: true,
            })),
        };
        let decoded = ServiceFrame::decode(frame.encode_to_vec().as_slice()).unwrap();
        assert_eq!(decoded, frame);
    }

    #[test]
    fn chunk_reassembly_out_of_order() {
        let mut chunks = HashMap::new();
        assert!(reassemble_chunk(&mut chunks, 9, 1, 2, b"world".to_vec()).is_none());
        let joined = reassemble_chunk(&mut chunks, 9, 0, 2, b"hello ".to_vec()).unwrap();
        assert_eq!(joined, b"hello world");
        assert_eq!(
            reassemble_chunk(&mut chunks, 10, 0, 1, b"one".to_vec()).unwrap(),
            b"one"
        );
    }

    #[test]
    fn reply_parsing_baseline_and_fallback() {
        let raw = serde_json::to_vec(&json!({"ok": true, "result": {"chat_events": [
            {"seq": 1, "role": "assistant", "text": "old", "status": "completed"},
            {"seq": 2, "role": "assistant", "text": "new", "status": "completed"}
        ]}}))
        .unwrap();
        assert_eq!(reply_from_raw(&raw, 1), Some(("new".into(), 2)));
        assert_eq!(reply_from_raw(&raw, 2), None);
        let inline = serde_json::to_vec(&json!({"result": {"text": "direct"}})).unwrap();
        assert_eq!(reply_from_raw(&inline, 0), Some(("direct".into(), 0)));
        let followup = serde_json::to_vec(&json!({"chat_events": [
            {"seq": 3, "role": "assistant", "text": "fu", "status": "completed", "reply_to_message_id": "x"}
        ]}))
        .unwrap();
        assert_eq!(reply_from_raw(&followup, 0), None);
        // Live shape: top-level reply carries an empty reply_to marker.
        let live = serde_json::to_vec(&json!({"chat_events": [
            {"seq": 4, "role": "assistant", "event_name": "message.assistant",
             "text": "ok", "payload": {"status": "completed"},
             "reply_to_message_id": ""}
        ]}))
        .unwrap();
        assert_eq!(reply_from_raw(&live, 0), Some(("ok".into(), 4)));
    }

    #[test]
    fn routes_carry_request_body_and_stream_mode() {
        assert_eq!(routes().len(), 402);
        let chat = route_for("chat.stream").unwrap();
        assert_eq!(chat.http.as_deref(), Some("POST"));
        assert_eq!(chat.stream_mode.as_deref(), Some("subscription"));
        assert_eq!(logical_route("chat.send"), Some("chat.stream"));
        assert_eq!(service_id("daemon"), Some(0));
        assert_eq!(service_id("yolk"), Some(5));
    }

    #[test]
    fn path_params_substitute_from_query_and_are_consumed() {
        let (path, query) = substitute_path_params(
            "/api/session/list/{id}".to_string(),
            None,
            Some(json!({"id": "abc-123", "limit": 1})),
        );
        assert_eq!(path, "/api/session/list/abc-123");
        assert_eq!(query, Some(json!({"limit": 1})));
        let (path, _) = substitute_path_params(
            "/api/chat/{thread_id}/seen".to_string(),
            Some(&json!({"thread_id": "t 1"})),
            None,
        );
        assert_eq!(path, "/api/chat/t%201/seen");
        // Plain placeholder: slashes are percent-encoded too.
        let (path, _) = substitute_path_params(
            "/api/session/list/{id}".to_string(),
            None,
            Some(json!({"id": "a/b c"})),
        );
        assert_eq!(path, "/api/session/list/a%2Fb%20c");
    }

    #[test]
    fn path_params_wildcard_encodes_per_segment_preserving_slashes() {
        // fs.raw shape: key "*path" against "/fs/raw/{*path}".
        let (path, query) = substitute_path_params(
            "/fs/raw/{*path}".to_string(),
            None,
            Some(json!({"*path": "workspace/out/my cat #1.png", "download": 1})),
        );
        assert_eq!(path, "/fs/raw/workspace/out/my%20cat%20%231.png");
        assert_eq!(query, Some(json!({"download": 1})));
        // Bare key name also matches a wildcard placeholder.
        let (path, query) = substitute_path_params(
            "/peer-spaces/{host_muse}/{slug}/{*subpath}".to_string(),
            None,
            Some(json!({
                "host_muse": "m 1",
                "slug": "s/2",
                "subpath": "a b/c+d.png"
            })),
        );
        assert_eq!(path, "/peer-spaces/m%201/s%2F2/a%20b/c%2Bd.png");
        assert_eq!(query, Some(json!({})));
    }

    #[test]
    fn gateway_error_detail_extracts_code_and_message() {
        let raw = br#"{"ok":false,"error":{"code":"invalid_params","message":"`method` must be `/api/session/start`"}}"#;
        assert_eq!(
            gateway_error_detail(raw),
            " code=invalid_params message=`method` must be `/api/session/start`"
        );
        assert_eq!(gateway_error_detail(b"not json"), " detail=[not json]");
        assert_eq!(gateway_error_detail(b""), "");
        assert_eq!(gateway_error_detail(br#"{"ok":true}"#), "");
    }

    #[test]
    fn gateway_error_detail_surfaces_422_loc_msg_without_input() {
        let raw = br#"{"detail":[{"loc":["body","content"],"msg":"Field required","type":"missing","input":{"data":"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"}},{"loc":["body","items",0,"type"],"msg":"Input should be 'text'","type":"literal_error","input":"image"}]}"#;
        let detail = gateway_error_detail(raw);
        assert!(
            detail.contains("body.content: Field required (missing)"),
            "{detail}"
        );
        assert!(detail.contains("body.items.0.type"), "{detail}");
        assert!(!detail.contains("AAAA"), "{detail}");
        let plain = gateway_error_detail(br#"{"detail":"path not allowed"}"#);
        assert_eq!(plain, " detail=[path not allowed]");
    }

    #[test]
    fn brain_session_id_extraction_common_shapes() {
        assert_eq!(
            extract_session_id(&json!({"session_id": "s1"})).as_deref(),
            Some("s1")
        );
        assert_eq!(
            extract_session_id(&json!({"id": "s2"})).as_deref(),
            Some("s2")
        );
        assert_eq!(
            extract_session_id(&json!({"ok": true, "result": {"session_id": "s3"}})).as_deref(),
            Some("s3")
        );
        assert_eq!(
            extract_session_id(&json!({"result": {"session": {"id": "s4"}}})).as_deref(),
            Some("s4")
        );
        assert_eq!(extract_session_id(&json!({"result": {}})), None);
        assert_eq!(extract_session_id(&json!({"session_id": "  "})), None);
    }

    #[test]
    fn brain_session_slug_and_persistence_roundtrip() {
        assert_eq!(brain_session_slug("DeskDive"), "deskdive");
        assert_eq!(brain_session_slug("Meu Agente! 2"), "meu-agente-2");
        assert_eq!(brain_session_slug("!!!"), "brain");
        let dir = tempfile_dir::Dir::new();
        let path = brain_session_path_in(dir.path(), "DeskDive");
        assert!(path.ends_with("brain-session-deskdive.json"));
        assert_eq!(read_persisted_brain_session(&path), None);
        persist_brain_session(&path, "DeskDive", "sess-123").unwrap();
        assert_eq!(
            read_persisted_brain_session(&path).as_deref(),
            Some("sess-123")
        );
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        std::fs::write(&path, "not json").unwrap();
        assert_eq!(read_persisted_brain_session(&path), None);
    }

    #[test]
    fn brain_session_adopts_existing_title_and_start_envelope() {
        let list = json!({"sessions": [
            {"session_id": "primary-1", "title": "DeskDive", "is_primary": true},
            {"session_id": "arch-1", "title": "DeskDive", "archived": true},
            {"session_id": "side-1", "title": "deskdive", "is_primary": false}
        ]});
        assert_eq!(
            find_session_by_title(&list, "DeskDive").as_deref(),
            Some("side-1")
        );
        assert_eq!(find_session_by_title(&list, "Other"), None);
        let body = brain_session_start_body("DeskDive");
        assert_eq!(body["method"], "/api/session/start");
        assert_eq!(body["params"]["title"], "DeskDive");
    }

    #[test]
    fn brain_persona_only_when_dedicated() {
        assert_eq!(apply_brain_persona("oi".to_string(), None), "oi");
        let dedicated = apply_brain_persona("oi".to_string(), Some("DeskDive"));
        assert!(dedicated.contains("Você é o DeskDive"));
        assert!(dedicated.contains("pt-BR"));
        assert!(dedicated.contains("HUD"));
        assert!(dedicated.ends_with("oi"));
    }

    #[tokio::test]
    async fn auth_check_rotation_persists_and_merges_in_flight() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // Mock auth: auth/check rotates hatch_sess via Set-Cookie; the
        // later hatch/token call must already carry the fresh value.
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http.local_addr().unwrap();
        let seen_srv = seen.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = http.accept().await else {
                    break;
                };
                let seen = seen_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    seen.lock().unwrap().push(request.clone());
                    let (body, extra) = if request.contains("/api/session") {
                        (r#"{"vm_id":"vm-test"}"#, "")
                    } else if request.contains("/api/auth/check") {
                        (
                            r#"{"access_token":"access-test"}"#,
                            "set-cookie: hatch_sess=rotated-value; Path=/; Max-Age=2592000; HttpOnly\r\n",
                        )
                    } else {
                        (r#"{"token":"hatch-test"}"#, "")
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        let (_dir, cookie_path) = temp_cookie("other=keep; hatch_sess=stale-value\n");
        let base = format!("http://{http_addr}");
        let auth = NoiseAuth::with_endpoints_and_cookie_path(
            AuthEndpoints {
                session: format!("{base}/api/session"),
                auth_check: format!("{base}/api/auth/check"),
                hatch_token: format!("{base}/api/hatch/token"),
                wake: format!("{base}/api/hatch/vm/wake"),
            },
            Some(cookie_path.clone()),
        );
        // Keep-alive tick alone: auth/check only, rotation persisted.
        assert!(auth.refresh_cookie_once().await.unwrap());
        assert_eq!(
            std::fs::read_to_string(&cookie_path).unwrap(),
            "other=keep; hatch_sess=rotated-value\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&cookie_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Full authenticate from the stale value: rotation merges
        // in-flight, so hatch/token carries the fresh cookie.
        let cookies = "other=keep; hatch_sess=stale-value";
        let (vm_id, _token) = auth.authenticate(cookies, None).await.unwrap();
        assert_eq!(vm_id, "vm-test");
        let requests = seen.lock().unwrap().clone();
        let hatch_req = requests
            .iter()
            .find(|r| r.contains("/api/hatch/token"))
            .expect("hatch/token called");
        assert!(
            hatch_req.contains("hatch_sess=rotated-value"),
            "{hatch_req}"
        );
        assert!(!hatch_req.contains("stale-value"));
        let report = auth.report().await;
        assert!(report.cookie_rotated);
        assert!(!format!("{report:?}").contains("rotated-value"));
    }

    #[tokio::test]
    async fn local_auth_websocket_handshake_and_read() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // HTTP auth mock: session/auth-check/hatch-token by path.
        let http = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http_addr = http.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = http.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..n]).to_string();
                    let body = if request.contains("/api/session") {
                        r#"{"vm_id":"vm-test"}"#
                    } else if request.contains("/api/auth/check") {
                        r#"{"access_token":"access-test"}"#
                    } else {
                        r#"{"token":"hatch-test"}"#
                    };
                    let response = format!(
                        "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                        body.len(),
                        body
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        // Websocket Noise responder answering one goals.list read.
        let ws_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let ws_addr = ws_listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (stream, _) = ws_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut peer = NoisePeer::responder().unwrap();
            let msg1 = match ws.next().await.unwrap().unwrap() {
                WsMessage::Binary(d) => d.to_vec(),
                _ => panic!("binary handshake"),
            };
            peer.read_handshake(&msg1).unwrap();
            let msg2 = peer.write_handshake(&[]).unwrap();
            ws.send(WsMessage::Binary(msg2.into())).await.unwrap();
            let msg3 = match ws.next().await.unwrap().unwrap() {
                WsMessage::Binary(d) => d.to_vec(),
                _ => panic!("binary handshake"),
            };
            peer.read_handshake(&msg3).unwrap();
            assert!(peer.is_finished());
            let mut transport = peer.finish().unwrap();
            let ciphertext = match ws.next().await.unwrap().unwrap() {
                WsMessage::Binary(d) => d.to_vec(),
                _ => panic!("binary envelope"),
            };
            let plaintext = transport.decrypt(&ciphertext).unwrap();
            let frame = NoiseTransportFrame::decode(plaintext.as_slice()).unwrap();
            let outer = ServiceRequest::decode(frame.payload.as_slice()).unwrap();
            let request = ServiceFrame::decode(outer.payload.as_slice()).unwrap();
            match request.kind {
                Some(service_frame::Kind::Request(app)) => {
                    assert_eq!(app.verb, "GET");
                    assert_eq!(app.path, "/goals");
                }
                _ => panic!("application request"),
            }
            let body = serde_json::to_vec(&json!({
                "ok": true,
                "result": {"goals": [{"id": "g1", "title": "Goal"}]}
            }))
            .unwrap();
            let response = ServiceFrame {
                stream_id: request.stream_id,
                kind: Some(service_frame::Kind::Response(ApplicationResponse {
                    status: 200,
                    headers: vec![],
                    body,
                    end_body: true,
                })),
            };
            let outer = ServiceResponse {
                payload: response.encode_to_vec(),
            };
            let frame = frame_payload(42, 0, 1, &outer.encode_to_vec());
            let ciphertext = transport.encrypt(&frame).unwrap();
            ws.send(WsMessage::Binary(ciphertext.into())).await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });
        let (_dir, cookie_path) = temp_cookie("hatch_sess=test-cookie\n");
        let base = format!("http://{http_addr}");
        let config = NoiseClientConfig {
            cookie_path,
            ws_url: format!("ws://{ws_addr}/v1/noise"),
            endpoints: AuthEndpoints {
                session: format!("{base}/api/session"),
                auth_check: format!("{base}/api/auth/check"),
                hatch_token: format!("{base}/api/hatch/token"),
                wake: format!("{base}/api/hatch/vm/wake"),
            },
            vm_id: None,
        };
        let engine = NoiseEngine::with_config(config);
        let goals = engine.goals().await.unwrap();
        assert_eq!(goals.len(), 1);
        assert_eq!(goals[0]["id"], "g1");
        let report = engine.client().report().await;
        assert_eq!(report.auth.session_status, Some(200));
        assert_eq!(report.auth.auth_check_status, Some(200));
        assert_eq!(report.auth.hatch_token_status, Some(200));
        assert!(report.websocket_upgrade);
        assert!(report.noise_handshake);
        engine.close().await;
    }
}
