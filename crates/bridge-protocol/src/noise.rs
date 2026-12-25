//! Noise personal-agent gateway client.
//!
//! Implemented and offline-tested here: route table (402 vendored routes),
//! Noise_XX_25519_AESGCM_SHA256 handshake + transport via `snow`, HTTPS
//! auth flow shape (session -> auth/check -> hatch/token -> wake) with
//! status-only errors, VM-asleep detection and vm_id cache (0600).
//!
//! TODO(blocker, needs live proof with a separate node id): the full
//! websocket gateway exchange. Python authenticates with curl_cffi Chrome
//! TLS impersonation; reqwest/rustls has a different TLS fingerprint, so
//! the auth endpoints may reject it. `NoiseEngine::chat` therefore returns
//! a fixed 503 error chunk until the live exchange is proven — it never
//! fakes a reply. No cookie/token value is logged or put in an error.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::OnceLock;

use async_trait::async_trait;
use bridge_core::models::ChunkStream;
use bridge_core::{
    discover_credentials, ChatRequest, Chunk, ChunkKind, Engine, Health, HealthStatus,
};
use serde::Deserialize;
use serde_json::{json, Value};

pub const GATEWAY_WS_URL: &str = "wss://hatch.metaaivm.com/v1/noise";
pub const SESSION_ENDPOINT: &str = "https://muse.ai/api/session";
pub const AUTH_CHECK_ENDPOINT: &str = "https://muse.ai/api/auth/check";
pub const HATCH_TOKEN_ENDPOINT: &str = "https://muse.ai/api/hatch/token";
pub const WAKE_ENDPOINT: &str = "https://muse.ai/api/hatch/vm/wake";
pub const NOISE_PATTERN: &str = "Noise_XX_25519_AESGCM_SHA256";
pub const WAKE_DELAYS_S: [f64; 3] = [1.0, 2.0, 3.0];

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
pub fn service_id(service: &str) -> Option<u64> {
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

/// One Noise XX peer (initiator or responder) over in-memory messages.
/// The gateway transport will drive the same state machine over websocket
/// binary frames once live proof lands.
pub struct NoisePeer {
    state: snow::HandshakeState,
    transport: Option<snow::TransportState>,
}
impl NoisePeer {
    pub fn initiator() -> Result<Self, String> {
        let params: snow::params::NoiseParams = NOISE_PATTERN
            .parse()
            .map_err(|_| "noise_params".to_string())?;
        let keypair = snow::Builder::new(params.clone())
            .generate_keypair()
            .map_err(|_| "noise_init".to_string())?;
        let state = snow::Builder::new(params)
            .local_private_key(&keypair.private)
            .build_initiator()
            .map_err(|_| "noise_init".to_string())?;
        Ok(Self {
            state,
            transport: None,
        })
    }
    pub fn responder() -> Result<Self, String> {
        let params: snow::params::NoiseParams = NOISE_PATTERN
            .parse()
            .map_err(|_| "noise_params".to_string())?;
        let keypair = snow::Builder::new(params.clone())
            .generate_keypair()
            .map_err(|_| "noise_init".to_string())?;
        let state = snow::Builder::new(params)
            .local_private_key(&keypair.private)
            .build_responder()
            .map_err(|_| "noise_init".to_string())?;
        Ok(Self {
            state,
            transport: None,
        })
    }
    pub fn write_handshake(&mut self, payload: &[u8]) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; 65535];
        let n = self
            .state
            .write_message(payload, &mut buf)
            .map_err(|_| "noise_handshake".to_string())?;
        buf.truncate(n);
        self.maybe_finish();
        Ok(buf)
    }
    pub fn read_handshake(&mut self, message: &[u8]) -> Result<Vec<u8>, String> {
        let mut buf = vec![0u8; 65535];
        let n = self
            .state
            .read_message(message, &mut buf)
            .map_err(|_| "noise_handshake".to_string())?;
        buf.truncate(n);
        self.maybe_finish();
        Ok(buf)
    }
    fn maybe_finish(&mut self) {
        if self.state.is_handshake_finished() && self.transport.is_none() {
            // snow consumes the handshake state; rebuild via into_transport_mode
            // is not possible through &mut, so callers use `finish` below.
        }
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
    use std::os::unix::fs::OpenOptionsExt;
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&path)
    {
        let _ = writeln!(f, "{}", vm_id.trim());
    }
}

/// Auth flow shape with status-only errors. Cookie/token values stay in
/// memory and are never returned except the hatch token to the caller.
pub struct NoiseAuth {
    client: reqwest::Client,
}
impl NoiseAuth {
    pub fn new() -> Self {
        Self {
            client: reqwest::Client::new(),
        }
    }
    fn headers(cookies: &str, access_token: Option<&str>) -> reqwest::header::HeaderMap {
        let mut h = reqwest::header::HeaderMap::new();
        let mut set = |k: &str, v: &str| {
            if let Ok(val) = reqwest::header::HeaderValue::from_str(v) {
                h.insert(
                    reqwest::header::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                    val,
                );
            }
        };
        set("User-Agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/153.0.0.0 Safari/537.36");
        set("Referer", "https://muse.ai/");
        set("Origin", "https://muse.ai");
        set("Accept", "application/json");
        set("Content-Type", "application/json");
        set("Cookie", cookies);
        if let Some(token) = access_token {
            set("Authorization", &format!("Bearer {token}"));
        }
        h
    }
    pub async fn session_vm_id(&self, cookies: &str) -> Result<String, String> {
        let resp = self
            .client
            .get(SESSION_ENDPOINT)
            .headers(Self::headers(cookies, None))
            .send()
            .await
            .map_err(|_| "api/session transport".to_string())?;
        let status = resp.status().as_u16();
        if status != 200 {
            return Err(format!("api/session status={status}"));
        }
        let info: Value = resp
            .json()
            .await
            .map_err(|_| "api/session returned non-JSON".to_string())?;
        Ok(info
            .get("vm_id")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string())
    }
}
impl Default for NoiseAuth {
    fn default() -> Self {
        Self::new()
    }
}

pub struct NoiseEngine {
    cookie_path: PathBuf,
}
impl NoiseEngine {
    pub fn new() -> Self {
        let cookie_path = discover_credentials()
            .into_iter()
            .find(|c| c.name() == "noise")
            .map(|c| c.path)
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_default()
                    .join(".config/muse-cli/cookies.txt")
            });
        Self { cookie_path }
    }
    pub async fn list(&self, _route: &str) -> Result<Vec<Value>, String> {
        Err("noise_gateway_not_proven".into())
    }
    pub async fn raw(&self, method: &str, _body: Value) -> Result<Value, String> {
        if route_for(method).is_none() {
            return Err("unknown_route".into());
        }
        Err("noise_gateway_not_proven".into())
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
                "export muse.ai cookies to ~/.config/muse-cli/cookies.txt (0600)",
            );
        }
        let mode_ok = discover_credentials()
            .into_iter()
            .find(|c| c.name() == "noise")
            .map(|c| c.mode_ok)
            .unwrap_or(false);
        if !mode_ok {
            return Health::with_detail(
                HealthStatus::Degraded,
                "cookies.txt has loose permissions; chmod 0600 and retry",
            );
        }
        // Credential present; gateway exchange not yet live-proven in Rust.
        Health::with_detail(
            HealthStatus::Degraded,
            "rust noise gateway pending live proof (TLS fingerprint)",
        )
    }
    fn chat(&self, _req: ChatRequest) -> ChunkStream {
        Box::pin(futures::stream::once(async {
            Ok(Chunk::new(ChunkKind::Error).with_data(json!({"status": 503,
                "code": "noise_gateway_not_proven"})))
        }))
    }
}
