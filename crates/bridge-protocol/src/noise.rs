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
//! Connections are multiplexed: one reader task per websocket
//! decrypts and dispatches frames by stream id, so a conversation's
//! dedicated connection carries its subscribe streams, chat sends,
//! history polls and native `client.invoke` results concurrently.
//! That is what makes one-conversation-one-connection (and native
//! tool calling, see `native_tools.rs`) possible without frames for
//! one stream being dropped while another exchange waits.

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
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
type WsSink = futures::stream::SplitSink<WsStream, WsMessage>;
type FrameTx = tokio::sync::mpsc::UnboundedSender<ServiceFrame>;
type FrameRx = tokio::sync::mpsc::UnboundedReceiver<ServiceFrame>;

/// One multiplexed gateway connection. A single reader task owns
/// decryption and dispatches each `ServiceFrame` to the waiter
/// registered for its stream id; writers serialize encrypt+send so
/// Noise nonces stay in wire order. Streams that nobody waits on
/// (a stopped subscription) are dropped by the reader, never queued.
pub(crate) struct GatewayConnection {
    writer: Mutex<WsSink>,
    noise: Arc<std::sync::Mutex<NoiseTransport>>,
    next_stream: AtomicI64,
    pending: std::sync::Mutex<HashMap<i64, FrameTx>>,
    closed: AtomicBool,
    reader: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl GatewayConnection {
    fn new(ws: WsStream, noise: NoiseTransport) -> Arc<Self> {
        let (sink, mut source) = ws.split();
        let conn = Arc::new(Self {
            writer: Mutex::new(sink),
            noise: Arc::new(std::sync::Mutex::new(noise)),
            next_stream: AtomicI64::new(1),
            pending: std::sync::Mutex::new(HashMap::new()),
            closed: AtomicBool::new(false),
            reader: Mutex::new(None),
        });
        let reader_conn = conn.clone();
        let handle = tokio::spawn(async move {
            let mut chunks: HashMap<i64, HashMap<u32, Vec<u8>>> = HashMap::new();
            loop {
                let message = match source.next().await {
                    Some(Ok(message)) => message,
                    _ => break,
                };
                let data = match message {
                    WsMessage::Binary(data) => data.to_vec(),
                    WsMessage::Ping(data) => {
                        let mut writer = reader_conn.writer.lock().await;
                        let _ = writer.send(WsMessage::Pong(data)).await;
                        continue;
                    }
                    WsMessage::Pong(_) => continue,
                    WsMessage::Close(_) => break,
                    _ => continue,
                };
                let frame = {
                    let plaintext = match reader_conn
                        .noise
                        .lock()
                        .map_err(|_| "noise_decrypt".to_string())
                        .and_then(|mut n| n.decrypt(&data))
                    {
                        Ok(p) => p,
                        Err(_) => break,
                    };
                    let Ok(transport_frame) = NoiseTransportFrame::decode(plaintext.as_slice())
                    else {
                        break;
                    };
                    let Some(payload) = reassemble_chunk(
                        &mut chunks,
                        transport_frame.chunk_id,
                        transport_frame.chunk_index,
                        transport_frame.total_chunks,
                        transport_frame.payload,
                    ) else {
                        continue;
                    };
                    let Ok(response) = ServiceResponse::decode(payload.as_slice()) else {
                        break;
                    };
                    match ServiceFrame::decode(response.payload.as_slice()) {
                        Ok(frame) => frame,
                        Err(_) => break,
                    }
                };
                let waiter = reader_conn
                    .pending
                    .lock()
                    .ok()
                    .and_then(|pending| pending.get(&frame.stream_id).cloned());
                if let Some(waiter) = waiter {
                    if waiter.send(frame).is_err() {
                        if let Ok(mut pending) = reader_conn.pending.lock() {
                            pending.retain(|_, tx| !tx.is_closed());
                        }
                    }
                }
                // No waiter: a stopped subscription or a late frame
                // for a finished exchange. Dropped, by design.
            }
            reader_conn.closed.store(true, Ordering::Relaxed);
            if let Ok(mut pending) = reader_conn.pending.lock() {
                pending.clear();
            }
        });
        if let Ok(mut slot) = conn.reader.try_lock() {
            *slot = Some(handle);
        }
        conn
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Relaxed)
    }

    async fn close(&self) {
        self.closed.store(true, Ordering::Relaxed);
        if let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
        if let Some(handle) = self.reader.lock().await.take() {
            handle.abort();
        }
        let mut writer = self.writer.lock().await;
        let _ = writer.close().await;
    }

    fn unregister(&self, stream_id: i64) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.remove(&stream_id);
        }
    }

    async fn send_envelope(&self, service: i32, frame_bytes: &[u8]) -> Result<(), String> {
        if self.is_closed() {
            return Err("gateway closed".into());
        }
        let outer = ServiceRequest {
            service,
            payload: frame_bytes.to_vec(),
        };
        let chunk_id = uuid::Uuid::new_v4().as_u128() as i64;
        // Hold the writer across encrypt+send: Noise transport
        // nonces are sequential, so ciphertext must hit the wire in
        // encryption order even with concurrent streams.
        let mut writer = self.writer.lock().await;
        for frame in chunk_frames(&outer.encode_to_vec(), chunk_id) {
            let ciphertext = self
                .noise
                .lock()
                .map_err(|_| "noise_encrypt".to_string())
                .and_then(|mut n| n.encrypt(&frame))?;
            tokio::time::timeout(
                IO_TIMEOUT,
                writer.send(WsMessage::Binary(ciphertext.into())),
            )
            .await
            .map_err(|_| "gateway write timed out".to_string())?
            .map_err(|_| {
                self.closed.store(true, Ordering::Relaxed);
                "gateway write failed".to_string()
            })?;
        }
        Ok(())
    }

    /// Open one stream and register its waiter *before* sending, so
    /// a fast reply (or an invoke on a fresh subscription) can never
    /// arrive before anyone is listening.
    async fn open(
        &self,
        method: &str,
        body: Option<&Value>,
        query: Option<&Value>,
    ) -> Result<(i64, FrameRx), String> {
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
        let stream_id = self.next_stream.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<ServiceFrame>();
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(stream_id, tx);
        }
        let frame = ServiceFrame {
            stream_id,
            kind: Some(service_frame::Kind::Request(request)),
        };
        let service = service_id(route.service.as_deref().unwrap_or("daemon")).unwrap_or(0);
        if let Err(err) = self.send_envelope(service, &frame.encode_to_vec()).await {
            self.unregister(stream_id);
            return Err(err);
        }
        Ok((stream_id, rx))
    }

    async fn exchange(
        &self,
        method: &str,
        body: Option<&Value>,
        query: Option<&Value>,
        timeout: Duration,
    ) -> Result<Vec<u8>, String> {
        let deadline = Instant::now() + timeout;
        let exchange_started = Instant::now();
        let frame_debug = std::env::var_os("MUSE_BRIDGE_STREAM_DEBUG").is_some();
        let (stream_id, mut rx) = self.open(method, body, query).await?;
        let result = async {
            let mut status: Option<i32> = None;
            let mut done = false;
            let mut chunks: Vec<u8> = Vec::new();
            let mut error_body: Vec<u8> = Vec::new();
            while !done && Instant::now() < deadline {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let frame = match tokio::time::timeout(remaining, rx.recv()).await {
                    Ok(Some(frame)) => frame,
                    Ok(None) => return Err("gateway closed".to_string()),
                    Err(_) => return Err("gateway response timed out".to_string()),
                };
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
                    Some(service_frame::Kind::Reset(_)) => {
                        return Err("gateway status=-1".into())
                    }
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
        .await;
        self.unregister(stream_id);
        result
    }

    async fn request(
        &self,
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
///
/// Native mode (`native=true`): tools are registered as
/// device_commands, so the prompt carries no schemas and no reply
/// fence — the model calls tools through the native catalog. History
/// tool calls/results are rendered as plain markers for context.
#[cfg(test)]
fn render_prompt(req: &ChatRequest, image_attached: bool) -> String {
    render_prompt_mode(req, image_attached, false)
}

fn render_prompt_mode(req: &ChatRequest, image_attached: bool, native: bool) -> String {
    let tools = if native {
        &[][..]
    } else {
        req.tools.as_deref().unwrap_or_default()
    };
    if tools.is_empty() && req.messages.len() <= 1 && !native {
        return prompt_from(req);
    }
    if native && req.messages.len() <= 1 {
        // Single-turn native: the system prompt still matters, but a
        // lone user message keeps the raw prompt shape.
        let has_system = req
            .messages
            .iter()
            .any(|m| m.get("role").and_then(Value::as_str) == Some("system"));
        if !has_system {
            return prompt_from(req);
        }
    }
    let mut out = String::from(if native {
        "[Request via muse-cli-bridge]\nFollow the system instructions and conversation below exactly. Tools are available natively; call them when needed instead of describing actions.\n"
    } else {
        "[Brain request via muse-cli-bridge]\nYou are the brain of a desktop-control client. Follow the system instructions and conversation below exactly.\n"
    });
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
            if native {
                for call in calls {
                    let name = call
                        .get("function")
                        .and_then(|f| f.get("name"))
                        .or_else(|| call.get("name"))
                        .and_then(Value::as_str)
                        .unwrap_or("tool");
                    out.push_str(&format!("[called tool {name}]\n"));
                }
            } else {
                out.push_str(&format!(
                    "```tool_calls\n{}\n```\n",
                    Value::Array(calls.clone())
                ));
            }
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
    connection: Mutex<Option<Arc<GatewayConnection>>>,
    connect_lock: Mutex<()>,
    report: Mutex<LiveReport>,
    /// Bumped on every fresh connection. Native tool registration is
    /// bound to the connection, so a generation change forces
    /// re-registration of device_commands.
    generation: AtomicU64,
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
            generation: AtomicU64::new(0),
        }
    }
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }
    pub async fn is_connected(&self) -> bool {
        self.connection
            .lock()
            .await
            .as_ref()
            .is_some_and(|conn| !conn.is_closed())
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
    pub(crate) async fn ensure_connected(&self) -> Result<Arc<GatewayConnection>, String> {
        if let Some(conn) = self.connection.lock().await.clone() {
            if !conn.is_closed() {
                return Ok(conn);
            }
        }
        let _guard = self.connect_lock.lock().await;
        if let Some(conn) = self.connection.lock().await.clone() {
            if !conn.is_closed() {
                return Ok(conn);
            }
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
        let conn = GatewayConnection::new(ws, noise);
        self.generation.fetch_add(1, Ordering::Relaxed);
        *self.connection.lock().await = Some(conn.clone());
        Ok(conn)
    }
    pub async fn close(&self) {
        if let Some(conn) = self.connection.lock().await.take() {
            conn.close().await;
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
        let conn = self.ensure_connected().await?;
        match conn.request(method, body, query).await {
            Ok(raw) => Ok(raw),
            Err(err) => {
                // Only a dead connection is dropped. A single stream
                // timing out must not kill the conversation's other
                // streams (subscribe / pending invoke) on the same
                // multiplexed connection.
                if conn.is_closed() {
                    let mut guard = self.connection.lock().await;
                    if guard
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(current, &conn))
                    {
                        *guard = None;
                    }
                }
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
    /// Open a subscription stream on this client's connection and
    /// return its frame receiver. The caller owns establishment
    /// proof (first frame) and record forwarding; used by the pool
    /// so global + session subscriptions share one connection.
    pub(crate) async fn open_subscription(
        &self,
        method: &str,
        body: &Value,
    ) -> Result<(Arc<GatewayConnection>, i64, FrameRx), String> {
        let conn = self.ensure_connected().await?;
        let (sid, rx) = conn.open(method, Some(body), None).await?;
        Ok((conn, sid, rx))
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
        let conn = self.ensure_connected().await?;
        let (sid, mut rx) = conn.open(method, Some(body), None).await?;
        let mut buf: Vec<u8> = Vec::new();
        let result = async {
            while !stop.load(Ordering::Relaxed) {
                let frame = match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await
                {
                    Ok(Some(frame)) => frame,
                    Ok(None) => return Ok(()),
                    Err(_) => continue,
                };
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
        .await;
        conn.unregister(sid);
        result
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

// --- connection pool: one conversation = one connection -----------------------
//
// Native invokes are routed by connection, not by session
// (Echiiiro453/muse-gateway, MIT), so each conversation owns a
// dedicated NoiseClient (its own websocket, node UUID and registered
// device_commands) for its whole lifetime. Parallel conversations
// run on parallel connections with zero cross-bleed; turns inside
// one conversation serialize on the entry's turn lock. Standby
// entries are pre-warmed (connected + session materialized) and
// adopted by the next new conversation, then replenished.

pub const MAX_CONNS_ENV: &str = "MUSE_BRIDGE_MAX_CONNS";
pub const PREWARM_ENV: &str = "MUSE_BRIDGE_PREWARM_N";
pub const NATIVE_TOOLS_ENV: &str = "MUSE_BRIDGE_NATIVE_TOOLS";
pub const POOL_WAIT_ENV: &str = "MUSE_BRIDGE_POOL_WAIT_SECS";
pub const DEVICE_NAME_ENV: &str = "MUSE_BRIDGE_DEVICE_NAME";
const PENDING_INVOKE_TTL: Duration = Duration::from_secs(15 * 60);
const INVOKE_COLLECT_WINDOW: Duration = Duration::from_millis(400);

fn env_usize(name: &str, default: usize, min: usize, max: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

pub fn native_tools_enabled() -> bool {
    !matches!(
        std::env::var(NATIVE_TOOLS_ENV)
            .ok()
            .as_deref()
            .map(str::trim),
        Some("0") | Some("false") | Some("off") | Some("no")
    )
}

fn nodes_path() -> PathBuf {
    if let Ok(raw) = std::env::var("MUSE_BRIDGE_NODES_FILE") {
        if !raw.trim().is_empty() {
            return PathBuf::from(raw.trim());
        }
    }
    dirs::home_dir()
        .unwrap_or_default()
        .join(".config/muse-cli-bridge/gateway-nodes.json")
}

/// Persistent node UUIDs, one per pool slot. Without persistence the
/// account would accumulate a new paired device on every restart.
fn load_or_create_nodes(max_conns: usize) -> Vec<String> {
    let path = nodes_path();
    let mut nodes: Vec<String> = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .and_then(|v| {
            v.get("nodes").and_then(Value::as_array).map(|items| {
                items
                    .iter()
                    .filter_map(|n| n.as_str().map(str::to_string))
                    .filter(|n| uuid::Uuid::parse_str(n).is_ok())
                    .collect()
            })
        })
        .unwrap_or_default();
    let mut changed = false;
    while nodes.len() < max_conns {
        nodes.push(uuid::Uuid::new_v4().to_string());
        changed = true;
    }
    nodes.truncate(max_conns);
    if changed {
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        let payload = json!({"nodes": nodes}).to_string();
        let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
        use std::io::Write;
        let written = (|| -> std::io::Result<()> {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            file.write_all(payload.as_bytes())?;
            file.write_all(b"\n")?;
            std::fs::rename(&tmp, &path)
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }
    nodes
}

struct PoolEntry {
    client: Arc<NoiseClient>,
    slot: usize,
    node_id: String,
    session_id: Mutex<Option<String>>,
    turn: Mutex<()>,
    /// invoke_id -> (command_id, issued_at); the daemon turn stays
    /// alive awaiting invoke-result while the HTTP client executes.
    pending: Mutex<HashMap<String, (String, Instant)>>,
    /// (connection generation, commands fingerprint) last registered.
    registered: Mutex<Option<(u64, String)>>,
    records: tokio::sync::broadcast::Sender<Value>,
    global_sub: Mutex<Option<(u64, Arc<AtomicBool>)>>,
    session_sub: Mutex<Option<(u64, String, Arc<AtomicBool>)>>,
    last_used: Mutex<Instant>,
    in_flight: AtomicBool,
    standby: AtomicBool,
}

impl PoolEntry {
    fn new(client: Arc<NoiseClient>, slot: usize, node_id: String) -> Self {
        let (records, _) = tokio::sync::broadcast::channel(1024);
        Self {
            client,
            slot,
            node_id,
            session_id: Mutex::new(None),
            turn: Mutex::new(()),
            pending: Mutex::new(HashMap::new()),
            registered: Mutex::new(None),
            records,
            global_sub: Mutex::new(None),
            session_sub: Mutex::new(None),
            last_used: Mutex::new(Instant::now()),
            in_flight: AtomicBool::new(false),
            standby: AtomicBool::new(false),
        }
    }
    async fn touch(&self) {
        *self.last_used.lock().await = Instant::now();
    }
    async fn pending_len(&self) -> usize {
        self.pending.lock().await.len()
    }
}

pub struct ConnPool {
    config: NoiseClientConfig,
    max_conns: usize,
    prewarm_n: usize,
    pool_wait: Duration,
    nodes: Vec<String>,
    entries: Mutex<HashMap<String, Arc<PoolEntry>>>,
    standby: Mutex<VecDeque<Arc<PoolEntry>>>,
}

impl ConnPool {
    pub fn new(config: NoiseClientConfig) -> Self {
        let max_conns = env_usize(MAX_CONNS_ENV, 6, 1, 16);
        Self {
            config,
            max_conns,
            prewarm_n: env_usize(PREWARM_ENV, 2, 0, 16).min(max_conns),
            pool_wait: Duration::from_secs(env_usize(POOL_WAIT_ENV, 30, 0, 600) as u64),
            nodes: load_or_create_nodes(max_conns),
            entries: Mutex::new(HashMap::new()),
            standby: Mutex::new(VecDeque::new()),
        }
    }

    pub async fn stats(&self) -> Value {
        json!({
            "max_conns": self.max_conns,
            "prewarm_target": self.prewarm_n,
            "conversations": self.entries.lock().await.len(),
            "standby": self.standby.lock().await.len(),
        })
    }

    fn new_entry(&self, slot: usize) -> Arc<PoolEntry> {
        Arc::new(PoolEntry::new(
            Arc::new(NoiseClient::new(self.config.clone())),
            slot,
            self.nodes
                .get(slot)
                .cloned()
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        ))
    }

    async fn used_slots(&self) -> HashSet<usize> {
        let mut slots: HashSet<usize> =
            self.entries.lock().await.values().map(|e| e.slot).collect();
        slots.extend(self.standby.lock().await.iter().map(|e| e.slot));
        slots
    }

    async fn free_slot(&self) -> Option<usize> {
        let used = self.used_slots().await;
        (0..self.max_conns).find(|slot| !used.contains(slot))
    }

    /// Acquire the entry for `key`, adopting a pre-warmed standby or
    /// evicting the least-recently-used idle conversation when the
    /// pool is full. Entries with a turn in flight or a pending
    /// native invoke are never evicted; if everything is busy the
    /// caller waits up to the pool timeout, then fails clearly
    /// instead of cross-bleeding into another conversation.
    async fn acquire(self: &Arc<Self>, key: &str) -> Result<Arc<PoolEntry>, String> {
        let deadline = Instant::now() + self.pool_wait;
        loop {
            if let Some(entry) = self.entries.lock().await.get(key).cloned() {
                entry.touch().await;
                return Ok(entry);
            }
            // Adopt a standby (pre-warmed connection + session).
            let adopted = {
                let mut standby = self.standby.lock().await;
                standby.pop_front()
            };
            if let Some(entry) = adopted {
                entry.standby.store(false, Ordering::Relaxed);
                entry.touch().await;
                self.entries
                    .lock()
                    .await
                    .insert(key.to_string(), entry.clone());
                self.spawn_replenish();
                return Ok(entry);
            }
            if let Some(slot) = self.free_slot().await {
                let entry = self.new_entry(slot);
                self.entries
                    .lock()
                    .await
                    .insert(key.to_string(), entry.clone());
                return Ok(entry);
            }
            // Pool full: evict LRU idle entry.
            let victim = {
                let entries = self.entries.lock().await;
                let mut candidates: Vec<(Instant, String, Arc<PoolEntry>)> = Vec::new();
                for (k, entry) in entries.iter() {
                    if !entry.in_flight.load(Ordering::Relaxed) && entry.pending_len().await == 0 {
                        candidates.push((*entry.last_used.lock().await, k.clone(), entry.clone()));
                    }
                }
                candidates.sort_by_key(|(at, _, _)| *at);
                candidates.into_iter().next()
            };
            if let Some((_, victim_key, victim)) = victim {
                self.entries.lock().await.remove(&victim_key);
                let client = victim.client.clone();
                tokio::spawn(async move { client.close().await });
                continue;
            }
            if Instant::now() >= deadline {
                return Err(
                    "connection pool busy: all conversations in flight, retry shortly".into(),
                );
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    fn spawn_replenish(self: &Arc<Self>) {
        if self.prewarm_n == 0 {
            return;
        }
        let pool = self.clone();
        tokio::spawn(async move {
            pool.prewarm().await;
        });
    }

    /// Pre-warm standby entries: connected websocket + materialized
    /// session, ready for adoption. Failures are logged with a fixed
    /// line and leave the pool short rather than failing startup.
    pub async fn prewarm(self: &Arc<Self>) -> usize {
        let mut warmed = 0;
        while self.standby.lock().await.len() < self.prewarm_n {
            let Some(slot) = self.free_slot().await else {
                break;
            };
            let entry = self.new_entry(slot);
            entry.standby.store(true, Ordering::Relaxed);
            // Reserve the slot before the slow connect so parallel
            // acquires/prewarms cannot double-book it.
            self.standby.lock().await.push_back(entry.clone());
            let ready = async {
                entry.client.ensure_connected().await?;
                let session =
                    create_session(&entry.client, &format!("muse-cli-bridge #{}", slot + 1))
                        .await?;
                *entry.session_id.lock().await = Some(session);
                Ok::<(), String>(())
            }
            .await;
            match ready {
                Ok(()) => {
                    entry.touch().await;
                    warmed += 1;
                }
                Err(err) => {
                    eprintln!("bridge pool prewarm slot={} failed: {err}", slot + 1);
                    self.standby
                        .lock()
                        .await
                        .retain(|e| !Arc::ptr_eq(e, &entry));
                    entry.client.close().await;
                    break;
                }
            }
        }
        warmed
    }

    pub async fn close_all(&self) {
        let entries: Vec<Arc<PoolEntry>> = {
            let mut map = self.entries.lock().await;
            map.drain().map(|(_, e)| e).collect()
        };
        let standby: Vec<Arc<PoolEntry>> = self.standby.lock().await.drain(..).collect();
        for entry in entries.into_iter().chain(standby) {
            entry.client.close().await;
        }
    }
}

/// Create a fresh gateway session (session.start, live-proven shape)
/// and name it best-effort.
async fn create_session(client: &NoiseClient, title: &str) -> Result<String, String> {
    let raw = client
        .request_raw(
            "session.start",
            Some(&brain_session_start_body(title)),
            None,
        )
        .await?;
    let parsed = json_body(&raw)?;
    if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(format!(
            "session.start failed: gateway error{}",
            gateway_error_detail(&raw)
        ));
    }
    let session_id = extract_session_id(&parsed)
        .ok_or_else(|| "session.start failed: no session id in gateway reply".to_string())?;
    let _ = client
        .request_raw(
            "session.rename",
            Some(&json!({"session_id": session_id, "title": title})),
            None,
        )
        .await;
    Ok(session_id)
}

/// Forward one subscription stream's NDJSON records into the entry
/// broadcast. Establishment is proven by the first frame: a non-2xx
/// response status is an error before any record is trusted.
async fn start_subscription(
    entry: &Arc<PoolEntry>,
    body: Value,
    stop: Arc<AtomicBool>,
) -> Result<(), String> {
    let (conn, sid, mut rx) = entry
        .client
        .open_subscription("chat.subscribe", &body)
        .await?;
    let first = tokio::time::timeout(Duration::from_secs(4), rx.recv())
        .await
        .map_err(|_| "subscribe not established".to_string())?
        .ok_or_else(|| "subscribe closed".to_string())?;
    let mut initial: Vec<ServiceFrame> = Vec::new();
    if let Some(service_frame::Kind::Response(resp)) = &first.kind {
        if !(200..300).contains(&resp.status) {
            conn.unregister(sid);
            return Err(format!("subscribe status={}", resp.status));
        }
    }
    initial.push(first);
    let records = entry.records.clone();
    tokio::spawn(async move {
        let mut buf: Vec<u8> = Vec::new();
        let mut frames: VecDeque<ServiceFrame> = initial.into_iter().collect();
        loop {
            let frame = match frames.pop_front() {
                Some(frame) => frame,
                None => {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
                        Ok(Some(frame)) => frame,
                        Ok(None) => break,
                        Err(_) => continue,
                    }
                }
            };
            match frame.kind {
                Some(service_frame::Kind::Response(resp)) => {
                    buf.extend_from_slice(&resp.body);
                    if resp.end_body && buf.is_empty() {
                        break;
                    }
                }
                Some(service_frame::Kind::BodyChunk(chunk)) => {
                    buf.extend_from_slice(&chunk.data);
                }
                Some(service_frame::Kind::Reset(_)) => break,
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
                        let _ = records.send(record);
                    }
                }
            }
        }
        conn.unregister(sid);
    });
    Ok(())
}

/// Global subscribe (no session): prerequisite for registering
/// device_commands; also the stream native invokes may arrive on.
async fn ensure_global_subscription(entry: &Arc<PoolEntry>) -> Result<(), String> {
    entry.client.ensure_connected().await?;
    let generation = entry.client.generation();
    {
        let current = entry.global_sub.lock().await;
        if let Some((gen, stop)) = current.as_ref() {
            if *gen == generation && !stop.load(Ordering::Relaxed) {
                return Ok(());
            }
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    start_subscription(
        entry,
        json!({"capabilities": ["delta_stream", "chat_cancel"]}),
        stop.clone(),
    )
    .await?;
    let mut current = entry.global_sub.lock().await;
    if let Some((_, old_stop)) = current.replace((generation, stop)) {
        old_stop.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// Per-session subscribe for delta records on this connection.
async fn ensure_session_subscription(
    entry: &Arc<PoolEntry>,
    session_id: &str,
) -> Result<(), String> {
    entry.client.ensure_connected().await?;
    let generation = entry.client.generation();
    {
        let current = entry.session_sub.lock().await;
        if let Some((gen, sid, stop)) = current.as_ref() {
            if *gen == generation && sid == session_id && !stop.load(Ordering::Relaxed) {
                return Ok(());
            }
        }
    }
    let stop = Arc::new(AtomicBool::new(false));
    start_subscription(
        entry,
        json!({"session_id": session_id, "capabilities": ["delta_stream", "chat_cancel"]}),
        stop.clone(),
    )
    .await?;
    let mut current = entry.session_sub.lock().await;
    if let Some((_, _, old_stop)) = current.replace((generation, session_id.to_string(), stop)) {
        old_stop.store(true, Ordering::Relaxed);
    }
    Ok(())
}

/// Register the conversation's tools as device_commands on its
/// dedicated connection. Skipped when neither the toolset nor the
/// connection generation changed since the last registration.
async fn ensure_tools_registered(
    entry: &Arc<PoolEntry>,
    tools: &[Value],
) -> Result<Vec<(String, String)>, String> {
    let (commands, names, collisions) = crate::native_tools::commands_from_tools(tools);
    for name in &collisions {
        eprintln!("bridge native_tools command_id collision: tool={name} dropped (first wins)");
    }
    if commands.is_empty() {
        return Err("no registrable tools".into());
    }
    ensure_global_subscription(entry).await?;
    let generation = entry.client.generation();
    let fingerprint = crate::native_tools::commands_fingerprint(&commands);
    {
        let registered = entry.registered.lock().await;
        if registered.as_ref() == Some(&(generation, fingerprint.clone())) {
            return Ok(names);
        }
    }
    let base_name = std::env::var(DEVICE_NAME_ENV)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "muse-cli-bridge".to_string());
    let display_name = format!("{base_name} #{}", entry.slot + 1);
    let body =
        crate::native_tools::register_capabilities_body(&entry.node_id, &display_name, &commands);
    let raw = entry
        .client
        .request_raw("client.register_capabilities", Some(&body), None)
        .await?;
    let parsed = json_body(&raw).unwrap_or_else(|_| json!({}));
    if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(format!(
            "register-capabilities failed: gateway error{}",
            gateway_error_detail(&raw)
        ));
    }
    *entry.registered.lock().await = Some((generation, fingerprint));
    eprintln!(
        "bridge native_tools registered slot={} commands={} generation={}",
        entry.slot + 1,
        commands.len(),
        generation
    );
    Ok(names)
}

/// Answer one native invoke on the conversation's connection.
async fn send_invoke_result(
    entry: &Arc<PoolEntry>,
    invoke_id: &str,
    payload: Option<&str>,
    error: Option<(&str, &str)>,
) -> Result<(), String> {
    let body = crate::native_tools::invoke_result_body(invoke_id, payload, error);
    let raw = entry
        .client
        .request_raw("client.invoke.result", Some(&body), None)
        .await?;
    let parsed = json_body(&raw).unwrap_or_else(|_| json!({}));
    if parsed.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(format!(
            "invoke-result failed: gateway error{}",
            gateway_error_detail(&raw)
        ));
    }
    Ok(())
}

// --- engine ------------------------------------------------------------------------
pub struct NoiseEngine {
    cookie_path: PathBuf,
    /// Control connection for non-chat routes (lists, raw). Chat
    /// turns never use it: each conversation owns a pooled
    /// connection so native invokes cannot cross-bleed.
    client: Arc<NoiseClient>,
    pool: Arc<ConnPool>,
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
            pool: Arc::new(ConnPool::new(config.clone())),
            client: Arc::new(NoiseClient::new(config)),
        }
    }
    pub fn client(&self) -> Arc<NoiseClient> {
        self.client.clone()
    }
    /// Pre-warm standby conversation connections (serve startup).
    /// Returns how many standbys are ready; never fails startup.
    pub async fn prewarm(&self) -> usize {
        self.pool.prewarm().await
    }
    pub async fn pool_stats(&self) -> Value {
        self.pool.stats().await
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
        [
            "chat",
            "code",
            "goals",
            "ideas",
            "feed",
            "sessions",
            "native_tools",
        ]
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
        let pool = self.pool.clone();
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<Chunk, bridge_core::BridgeError>>(64);
        tokio::spawn(async move {
            chat_stream(pool, req, tx).await;
        });
        Box::pin(futures::stream::unfold(rx, |mut rx| async move {
            rx.recv().await.map(|item| (item, rx))
        }))
    }
    async fn close(&self) {
        self.pool.close_all().await;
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

/// Emit collected native tool calls + final preamble text. Pending
/// invokes were stored when each invoke arrived, so the client's
/// next request can answer them via invoke-result.
async fn emit_native_tool_calls(tx: &ChunkTx, calls: Vec<Value>, preamble: &str) {
    let _ = tx
        .send(Ok(
            Chunk::new(ChunkKind::ToolCall).with_data(Value::Array(calls))
        ))
        .await;
    let _ = tx.send(Ok(Chunk::final_text(preamble.to_string()))).await;
}

/// Entry key for a request: brain conversations pin to the brain,
/// explicit sessions pin to the session (scoped by principal so two
/// client keys cannot share an entry), everything else pins to the
/// stable conversation key (system + first user + scoped user).
fn entry_key(req: &ChatRequest, dedicated_name: Option<&str>) -> String {
    if let Some(name) = dedicated_name {
        return format!("brain:{name}");
    }
    if let Some(session_id) = &req.session_id {
        let scope = match req.user.as_deref() {
            Some(user) if user.starts_with("key:") => {
                user.split(':').take(2).collect::<Vec<_>>().join(":")
            }
            Some(user) => user.to_string(),
            None => "open".to_string(),
        };
        return format!("session:{scope}:{session_id}");
    }
    format!(
        "conv:{}",
        crate::native_tools::conversation_key(&req.messages, req.user.as_deref())
    )
}

/// One turn, streamed: every chunk is pushed to `tx` in the cycle
/// that observes it. The conversation acquires its dedicated pooled
/// connection first (one conversation = one connection); turns of
/// the same conversation serialize, parallel conversations run on
/// parallel connections. Returns early when the receiver is gone
/// (client disconnect), so a dropped stream stops polling instead
/// of running the turn to completion in the background.
async fn chat_stream(pool: Arc<ConnPool>, req: ChatRequest, tx: ChunkTx) {
    // Dedicated brain session: only when the request has no session
    // of its own, the principal may use it (client keys never), and
    // MUSE_BRIDGE_BRAIN_SESSION_NAME is configured.
    let dedicated_name = if req.session_id.is_none() && req.dedicated_ok {
        brain_session_name()
    } else {
        None
    };
    let key = entry_key(&req, dedicated_name.as_deref());
    let entry = match pool.acquire(&key).await {
        Ok(entry) => entry,
        Err(err) => {
            let _ = tx
                .send(Ok(
                    Chunk::new(ChunkKind::Error).with_data(json!({"error": err}))
                ))
                .await;
            return;
        }
    };
    let _turn_guard = entry.turn.lock().await;
    entry.in_flight.store(true, Ordering::Relaxed);
    entry.touch().await;
    chat_turn(&entry, dedicated_name, req, tx).await;
    entry.in_flight.store(false, Ordering::Relaxed);
    entry.touch().await;
}

async fn chat_turn(
    entry: &Arc<PoolEntry>,
    dedicated_name: Option<String>,
    req: ChatRequest,
    tx: ChunkTx,
) {
    let client = entry.client.clone();
    let allowed_tools = tool_names(&req);
    let conv_tag = crate::native_tools::conversation_key(&req.messages, req.user.as_deref());
    let conv_tag = &conv_tag[..8];
    // Session resolution: explicit > dedicated brain > the entry's
    // materialized session (pre-warmed or created earlier) > a fresh
    // session for tool/multi-turn/user-scoped conversations. A plain
    // single-turn chat with no session keeps the legacy main chat.
    let needs_session = !allowed_tools.is_empty() || req.messages.len() > 1 || req.user.is_some();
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
            None => {
                let existing = entry.session_id.lock().await.clone();
                match existing {
                    Some(id) => Some(id),
                    None if needs_session => {
                        match create_session(&client, &format!("muse-cli-bridge conv {conv_tag}"))
                            .await
                        {
                            Ok(id) => {
                                *entry.session_id.lock().await = Some(id.clone());
                                Some(id)
                            }
                            Err(err) => {
                                eprintln!("bridge session create failed conv={conv_tag}: {err}");
                                None
                            }
                        }
                    }
                    None => None,
                }
            }
        },
    };
    if let Some(id) = &effective_session_id {
        *entry.session_id.lock().await = Some(id.clone());
    }
    // Native tool calling decision. Continuation: trailing tool
    // results matching pending invokes answer the daemon turn that
    // is still alive. Fresh native: register device_commands on
    // this conversation's connection. Any native setup failure
    // before the send falls back to the fenced emulation, loudly
    // in the log, never silently.
    let trailing = crate::native_tools::trailing_tool_results(&req.messages);
    {
        let mut pending = entry.pending.lock().await;
        pending.retain(|_, (_, at)| at.elapsed() < PENDING_INVOKE_TTL);
    }
    let pending_ids: HashSet<String> = entry.pending.lock().await.keys().cloned().collect();
    let continuation: Vec<(String, String)> = trailing
        .iter()
        .filter(|(id, _)| pending_ids.contains(id))
        .cloned()
        .collect();
    let mut native = false;
    let mut native_names: Vec<(String, String)> = Vec::new();
    let mut is_continuation = false;
    if !allowed_tools.is_empty() && native_tools_enabled() && effective_session_id.is_some() {
        match ensure_tools_registered(entry, &req.tools.clone().unwrap_or_default()).await {
            Ok(names) => {
                native = true;
                native_names = names;
                is_continuation = !continuation.is_empty() && continuation.len() == trailing.len();
            }
            Err(err) => {
                eprintln!(
                    "bridge native_tools fallback conv={conv_tag} reason={err} (emulated fence)"
                );
            }
        }
    }
    // In native mode the reply text carries no fence: stream and
    // finalize it raw. Emulated mode keeps the fence contract.
    let mut text_tools: Vec<String> = if native {
        Vec::new()
    } else {
        allowed_tools.clone()
    };
    // Vision: latest screenshot rides as a gateway image item
    // ({type:image, mime_type, data_base64}); invalid images degrade
    // to an explicit note, never a silent placeholder guess.
    let (image, image_error) = match extract_latest_image(&req) {
        Ok(image) => (image, None),
        Err(err) => (None, Some(err)),
    };
    let mut prompt = render_prompt_mode(&req, image.is_some(), native);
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
    // Subscribe phase setup: chat.subscribe pushes real delta
    // records (delta.message_start / delta.text_append /
    // delta.message_done, ~25ms cadence, proven live 2026-12-26)
    // and native client.invoke events, while chat.history only
    // exposes a frozen fragment then the completed text. Both the
    // global subscription (native registration/invokes) and the
    // per-session subscription live on this conversation's own
    // connection and forward into the entry broadcast; the turn
    // receiver is created before establishment so nothing is
    // missed, then pre-send records are drained.
    let stream_debug = std::env::var_os("MUSE_BRIDGE_STREAM_DEBUG").is_some();
    let mut records: Option<tokio::sync::broadcast::Receiver<Value>> = None;
    if let Some(session_id) = &effective_session_id {
        let mut rx = entry.records.subscribe();
        let mut established = true;
        if native {
            if let Err(err) = ensure_global_subscription(entry).await {
                eprintln!("bridge native_tools global subscribe failed conv={conv_tag}: {err}");
                established = false;
            }
        }
        if established {
            if let Err(err) = ensure_session_subscription(entry, session_id).await {
                if stream_debug {
                    eprintln!("[stream-debug] subscribe not established: {err}; history fallback");
                }
                established = false;
            }
        }
        if established {
            // Drain pre-send records: only this turn's deltas count.
            while rx.try_recv().is_ok() {}
            records = Some(rx);
        } else if native && !is_continuation {
            // Native without a live invoke stream would hang the
            // daemon turn: fall back to emulation before sending.
            // (Continuation already registered; its invoke-result
            // still goes out and history reconciles the reply.)
            eprintln!(
                "bridge native_tools fallback conv={conv_tag} reason=subscribe (emulated fence)"
            );
            native = false;
            text_tools = allowed_tools.clone();
            // Re-render with the fence contract the parser expects.
            let mut prompt = render_prompt_mode(&req, image.is_some(), false);
            if image.is_some() && !prompt.contains("screenshot attached") {
                prompt.push_str(
                    "\n[screenshot attached to this chat as an image item: look at it before deciding]",
                );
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
            body = json!({"items": items});
            if let Some(id) = &effective_session_id {
                body["session_id"] = json!(id);
            }
        }
    }
    let send_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let send_raw = if is_continuation {
        // Answer the still-live daemon turn with the client's tool
        // results on the same connection, then listen for its
        // continuation (final text or the next invoke).
        let mut sent = 0usize;
        let mut failure: Option<String> = None;
        for (invoke_id, result_text) in &continuation {
            match send_invoke_result(entry, invoke_id, Some(result_text), None).await {
                Ok(()) => {
                    sent += 1;
                    entry.pending.lock().await.remove(invoke_id);
                    eprintln!(
                        "bridge native_tools invoke-result conv={conv_tag} invoke={} ok=true",
                        &invoke_id[..invoke_id.len().min(8)]
                    );
                }
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            }
        }
        match failure {
            None => Vec::new(),
            Some(err) if sent == 0 => {
                // Nothing was accepted: the daemon turn is gone.
                // Fall through to a fresh turn carrying the results
                // in history instead of losing them.
                eprintln!(
                    "bridge native_tools continuation failed conv={conv_tag}: {err} (fresh turn)"
                );
                match client.request_raw("chat.send", Some(&body), None).await {
                    Ok(raw) => raw,
                    Err(err) => {
                        let _ = tx
                            .send(Ok(
                                Chunk::new(ChunkKind::Error).with_data(json!({"error": err}))
                            ))
                            .await;
                        return;
                    }
                }
            }
            Some(err) => {
                let _ = tx
                    .send(Ok(
                        Chunk::new(ChunkKind::Error).with_data(json!({"error": err}))
                    ))
                    .await;
                return;
            }
        }
    } else {
        match client.request_raw("chat.send", Some(&body), None).await {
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
    let mut collected_calls: Vec<Value> = Vec::new();
    if let Some(mut rec_rx) = records.take() {
        let session_id = effective_session_id.clone().unwrap_or_default();
        let mut accepted: HashSet<String> = HashSet::new();
        let mut accumulated: HashMap<String, String> = HashMap::new();
        let mut message_seq: HashMap<String, i64> = HashMap::new();
        let mut saw_start = false;
        let mut seen_invokes: HashSet<String> = HashSet::new();
        let mut invoke_collect_until: Option<Instant> = None;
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
            if let Some(until) = invoke_collect_until {
                if Instant::now() >= until && !collected_calls.is_empty() {
                    emit_native_tool_calls(
                        &tx,
                        std::mem::take(&mut collected_calls),
                        &emitted_total.clone(),
                    )
                    .await;
                    return;
                }
            }
            let record = match tokio::time::timeout(Duration::from_millis(100), rec_rx.recv()).await
            {
                Ok(Ok(record)) => record,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue 'subscribe,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => break 'subscribe,
                Err(_) => continue 'subscribe,
            };
            last_record = Instant::now();
            let event = record.get("event").and_then(Value::as_str).unwrap_or("");
            let payload = record.get("payload").cloned().unwrap_or_else(|| json!({}));
            if event != "client.invoke" {
                if let Some(sid) = payload.get("session_id").and_then(Value::as_str) {
                    if sid != session_id {
                        continue 'subscribe;
                    }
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
                        let target = streamable_prefix(full, &text_tools);
                        let already = emitted.get(&seq).cloned().unwrap_or_default();
                        match target.strip_prefix(&already) {
                            Some(delta) if !delta.is_empty() => {
                                let delta = delta.to_string();
                                emitted.insert(seq, target);
                                emitted_total.push_str(&delta);
                                let chunk = Chunk::text_delta(delta).with_data(json!({"seq": seq}));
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
                    if !collected_calls.is_empty() {
                        let preamble = if emitted_total.is_empty() {
                            full.clone()
                        } else {
                            emitted_total.clone()
                        };
                        emit_native_tool_calls(
                            &tx,
                            std::mem::take(&mut collected_calls),
                            &preamble,
                        )
                        .await;
                        return;
                    }
                    if full.is_empty() && emitted_total.is_empty() {
                        // Let the history poll decide (empty reply vs
                        // a final the subscription did not carry).
                        break 'subscribe;
                    }
                    let already = emitted.get(&seq).cloned().unwrap_or_default();
                    for chunk in final_chunks_reconciled(full, seq, &text_tools, &already) {
                        if tx.send(Ok(chunk)).await.is_err() {
                            return;
                        }
                    }
                    return;
                }
                "client.invoke" => {
                    if !native {
                        continue 'subscribe;
                    }
                    let Some(invoke) = crate::native_tools::parse_invoke(&record) else {
                        continue 'subscribe;
                    };
                    if !seen_invokes.insert(invoke.invoke_id.clone()) {
                        continue 'subscribe;
                    }
                    // Foreign-session invoke (another client of the
                    // account seeing our paired node): reject it so
                    // its turn does not hang, never execute it here.
                    if let Some(sid) = &invoke.session_id {
                        if sid != &session_id {
                            eprintln!(
                                "bridge native_tools invoke rejected conv={conv_tag} invoke={} reason=foreign_session",
                                &invoke.invoke_id[..invoke.invoke_id.len().min(8)]
                            );
                            let _ = send_invoke_result(
                                entry,
                                &invoke.invoke_id,
                                None,
                                Some(("foreign_session", "invoke belongs to another session")),
                            )
                            .await;
                            continue 'subscribe;
                        }
                    }
                    let Some((_, original)) = native_names
                        .iter()
                        .find(|(cid, _)| cid == &invoke.command_id)
                    else {
                        eprintln!(
                            "bridge native_tools invoke rejected conv={conv_tag} invoke={} reason=unknown_command",
                            &invoke.invoke_id[..invoke.invoke_id.len().min(8)]
                        );
                        let _ = send_invoke_result(
                            entry,
                            &invoke.invoke_id,
                            None,
                            Some((
                                "unknown_command",
                                "command not registered for this conversation",
                            )),
                        )
                        .await;
                        continue 'subscribe;
                    };
                    eprintln!(
                        "bridge native_tools invoke conv={conv_tag} invoke={} command={}",
                        &invoke.invoke_id[..invoke.invoke_id.len().min(8)],
                        invoke.command_id
                    );
                    entry.pending.lock().await.insert(
                        invoke.invoke_id.clone(),
                        (invoke.command_id.clone(), Instant::now()),
                    );
                    collected_calls
                        .push(crate::native_tools::invoke_to_tool_call(&invoke, original));
                    // Collect parallel invokes briefly before
                    // returning the batch to the client.
                    invoke_collect_until = Some(Instant::now() + INVOKE_COLLECT_WINDOW);
                    saw_start = true;
                }
                "agent.status" => {
                    if let Some(text) = payload.get("activity_text").and_then(Value::as_str) {
                        if !text.is_empty() {
                            let chunk = Chunk::new(ChunkKind::Activity).with_data(json!({
                                "type": "agent.status",
                                "title": text,
                            }));
                            if tx.send(Ok(chunk)).await.is_err() {
                                return;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if stream_debug {
            eprintln!("[stream-debug] subscribe phase ended; history fallback");
        }
    }
    if !collected_calls.is_empty() {
        emit_native_tool_calls(&tx, collected_calls, &emitted_total.clone()).await;
        return;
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
                        for chunk in final_chunks_reconciled(text, seq, &text_tools, &already) {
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
                            let target = streamable_prefix(&text, &text_tools);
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
                for chunk in final_chunks_reconciled(text, seq, &text_tools, &already) {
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
    fn entry_key_isolates_conversations_and_client_keys() {
        let mut req = ChatRequest {
            messages: vec![json!({"role": "user", "content": "hi"})],
            user: Some("key:key_1:alice".to_string()),
            ..ChatRequest::default()
        };
        let a = entry_key(&req, None);
        req.user = Some("key:key_2:alice".to_string());
        assert_ne!(a, entry_key(&req, None));
        // Explicit session is scoped by client key too.
        req.session_id = Some("sess-1".to_string());
        let s1 = entry_key(&req, None);
        req.user = Some("key:key_1:alice".to_string());
        assert_ne!(s1, entry_key(&req, None));
        assert_eq!(entry_key(&req, Some("brain")), "brain:brain");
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
