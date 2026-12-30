//! mitmproxy-inspired proxy observability for the DeskDive brain HTTP
//! surface, ported to pure Rust (no Python mitmproxy in the path).
//!
//! What came from mitmproxy and where it landed:
//! - *Flows*: every request becomes one redacted [`FlowRecord`] (id,
//!   method, path, status, duration, sizes, model, tool-call count,
//!   classified error) appended as JSONL to a rotated 0600 file and kept
//!   in a small in-memory ring for `GET /v1/proxy/flows`. Bodies,
//!   prompts, keys and cookies are never recorded.
//! - *Event log / options*: runtime knobs are env options
//!   ([`ProxyOptions::from_env`]), mirroring mitmproxy's options system.
//! - *Client replay*: only with `MUSE_BRIDGE_PROXY_DEBUG=1` are request
//!   bodies captured (0600, capped, pruned) so
//!   `POST /v1/proxy/replay/{flow_id}` can re-send one. Off by default.
//! - *Intercept/modify and addons*: deliberately NOT ported. This proxy
//!   sits on an authenticated local brain path; arbitrary in-flight
//!   mutation or plugin code would break the redaction/auth invariants.
//!   The hook points are the flow record, metrics and classified errors.
//!
//! Concurrency gate, total timeout and classified JSON errors live in
//! `http.rs` and use the state defined here.

use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Semaphore;

pub const DEBUG_ENV: &str = "MUSE_BRIDGE_PROXY_DEBUG";
pub const TIMEOUT_ENV: &str = "MUSE_BRIDGE_PROXY_TIMEOUT_SECS";
pub const QUEUE_TIMEOUT_ENV: &str = "MUSE_BRIDGE_PROXY_QUEUE_TIMEOUT_SECS";
pub const MAX_CONCURRENT_ENV: &str = "MUSE_BRIDGE_PROXY_MAX_CONCURRENT";
pub const FLOWS_PATH_ENV: &str = "MUSE_BRIDGE_FLOWS_PATH";
pub const REPLAY_DIR_ENV: &str = "MUSE_BRIDGE_PROXY_REPLAY_DIR";

const DEFAULT_TIMEOUT_SECS: u64 = 600;
const DEFAULT_QUEUE_TIMEOUT_SECS: u64 = 15;
const DEFAULT_FLOW_MAX_BYTES: u64 = 5 * 1024 * 1024;
const RECENT_FLOWS_CAP: usize = 100;
const LATENCY_RING_CAP: usize = 512;
const REPLAY_MAX_BODY_BYTES: usize = 1024 * 1024;
const REPLAY_MAX_FILES: usize = 50;

fn config_dir() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_default()
        .join(".config/muse-cli-bridge")
}

fn env_u64(name: &str, default: u64, min: u64, max: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(default)
        .clamp(min, max)
}

/// Runtime options (mitmproxy's options, env-backed). The `Default`
/// impl is test-safe: no flow file, no debug capture. Production
/// (`ServerState::from_env`) uses [`ProxyOptions::from_env`], which
/// enables the rotated flow log under `~/.config/muse-cli-bridge/`.
#[derive(Debug, Clone)]
pub struct ProxyOptions {
    pub debug: bool,
    pub timeout: Duration,
    pub queue_timeout: Duration,
    pub max_concurrent: usize,
    pub flow_log_path: Option<PathBuf>,
    pub flow_max_bytes: u64,
    pub replay_dir: Option<PathBuf>,
}

impl Default for ProxyOptions {
    fn default() -> Self {
        Self {
            debug: false,
            timeout: Duration::from_secs(DEFAULT_TIMEOUT_SECS),
            queue_timeout: Duration::from_secs(DEFAULT_QUEUE_TIMEOUT_SECS),
            max_concurrent: 1,
            flow_log_path: None,
            flow_max_bytes: DEFAULT_FLOW_MAX_BYTES,
            replay_dir: None,
        }
    }
}

impl ProxyOptions {
    pub fn from_env() -> Self {
        let debug = matches!(
            std::env::var(DEBUG_ENV).ok().as_deref().map(str::trim),
            Some("1") | Some("true") | Some("yes")
        );
        let flow_log_path = match std::env::var(FLOWS_PATH_ENV) {
            Ok(v) if matches!(v.trim(), "off" | "none" | "") => None,
            Ok(v) => Some(PathBuf::from(v.trim())),
            Err(_) => Some(config_dir().join("flows.jsonl")),
        };
        // Replay capture exists only under explicit debug: it stores
        // request bodies (prompts), so it must never be implicit.
        let replay_dir = if debug {
            Some(
                std::env::var(REPLAY_DIR_ENV)
                    .ok()
                    .filter(|v| !v.trim().is_empty())
                    .map(|v| PathBuf::from(v.trim()))
                    .unwrap_or_else(|| config_dir().join("replay")),
            )
        } else {
            None
        };
        Self {
            debug,
            timeout: Duration::from_secs(env_u64(TIMEOUT_ENV, DEFAULT_TIMEOUT_SECS, 1, 3600)),
            queue_timeout: Duration::from_secs(env_u64(
                QUEUE_TIMEOUT_ENV,
                DEFAULT_QUEUE_TIMEOUT_SECS,
                0,
                600,
            )),
            max_concurrent: env_u64(MAX_CONCURRENT_ENV, 6, 1, 16) as usize,
            flow_log_path,
            flow_max_bytes: DEFAULT_FLOW_MAX_BYTES,
            replay_dir,
        }
    }
}

/// Mutable per-flow facts handlers fill in while the request runs
/// (mitmproxy's flow object, redacted by construction: no body fields).
#[derive(Debug, Default)]
pub struct FlowMeta {
    pub model: Option<String>,
    pub tool_calls: usize,
    pub request_bytes: Option<u64>,
    pub stream: Option<bool>,
}

pub type SharedFlowMeta = Arc<Mutex<FlowMeta>>;

/// Carried in request extensions from the middleware to handlers.
#[derive(Clone)]
pub struct FlowCtx {
    pub id: String,
    pub meta: SharedFlowMeta,
}

/// One completed flow. Serialized to the JSONL flow log and returned by
/// `GET /v1/proxy/flows`. Contains metadata only — never body, prompt,
/// key or cookie material.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FlowRecord {
    pub ts_unix_ms: u64,
    pub flow_id: String,
    pub method: String,
    pub path: String,
    pub status: u16,
    pub duration_ms: u64,
    pub request_bytes: Option<u64>,
    pub response_bytes: u64,
    pub model: Option<String>,
    pub tool_calls: usize,
    pub stream: Option<bool>,
    pub error: Option<String>,
    /// Client key id that admitted the request (never key material).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
}

/// Classify an HTTP status into a stable, secret-free error class.
pub fn classify_error(status: u16) -> Option<&'static str> {
    match status {
        200..=399 => None,
        400 => Some("bad_request"),
        401 => Some("auth"),
        403 => Some("scope"),
        404 => Some("not_found"),
        409 => Some("conflict"),
        429 => Some("brain_busy"),
        502 => Some("upstream"),
        503 => Some("unavailable"),
        504 => Some("timeout"),
        500..=599 => Some("server"),
        _ => Some("client"),
    }
}

#[derive(Debug)]
struct Metrics {
    started: Instant,
    total: u64,
    errors: u64,
    latencies_ms: VecDeque<u64>,
    last_error: Option<(String, u64)>,
    in_flight: usize,
}

impl Metrics {
    fn new() -> Self {
        Self {
            started: Instant::now(),
            total: 0,
            errors: 0,
            latencies_ms: VecDeque::new(),
            last_error: None,
            in_flight: 0,
        }
    }

    fn record(&mut self, record: &FlowRecord) {
        self.total += 1;
        if let Some(class) = &record.error {
            self.errors += 1;
            self.last_error = Some((class.clone(), record.ts_unix_ms / 1000));
        }
        if self.latencies_ms.len() == LATENCY_RING_CAP {
            self.latencies_ms.pop_front();
        }
        self.latencies_ms.push_back(record.duration_ms);
    }

    fn snapshot(&self) -> Value {
        let (avg, p95) = if self.latencies_ms.is_empty() {
            (0.0, 0)
        } else {
            let mut sorted: Vec<u64> = self.latencies_ms.iter().copied().collect();
            sorted.sort_unstable();
            let avg = sorted.iter().sum::<u64>() as f64 / sorted.len() as f64;
            let idx = ((sorted.len() as f64 * 0.95).ceil() as usize).clamp(1, sorted.len()) - 1;
            (avg, sorted[idx])
        };
        json!({
            "uptime_secs": self.started.elapsed().as_secs(),
            "requests_total": self.total,
            "requests_error": self.errors,
            "latency_avg_ms": (avg * 10.0).round() / 10.0,
            "latency_p95_ms": p95,
            "in_flight": self.in_flight,
            "last_error": self.last_error.as_ref().map(|(class, at)| json!({"class": class, "at_unix": at})),
        })
    }
}

/// Append-only JSONL flow log with one-generation size rotation.
/// File mode 0600, parent dir 0700 (unix). Write failures never fail
/// the request; they are reported on stderr without values.
#[derive(Debug)]
struct FlowLog {
    path: PathBuf,
    max_bytes: u64,
}

impl FlowLog {
    fn append(&self, record: &FlowRecord) {
        if let Err(e) = self.append_inner(record) {
            eprintln!("bridge proxy flow log write failed kind={:?}", e.kind());
        }
    }

    fn append_inner(&self, record: &FlowRecord) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
        if let Ok(meta) = std::fs::metadata(&self.path) {
            if meta.len() >= self.max_bytes {
                let rotated = self.path.with_extension("jsonl.1");
                let _ = std::fs::remove_file(&rotated);
                std::fs::rename(&self.path, &rotated)?;
            }
        }
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&self.path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
        let line = serde_json::to_string(record).unwrap_or_default();
        writeln!(file, "{line}")
    }
}

/// A debug-captured request for client replay. Only ever written when
/// debug is explicitly on; stored 0600 under the replay dir.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayCapture {
    pub method: String,
    pub path: String,
    pub body: Value,
}

/// Replay bodies must never persist screenshots: image payloads
/// (image_url parts, data_base64 fields, data: URIs anywhere) are
/// replaced with a marker before anything touches disk.
pub fn sanitize_replay_body(body: &Value) -> Value {
    match body {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| {
                    let value = if matches!(key.as_str(), "image_url" | "data_base64") {
                        json!("[image redacted]")
                    } else {
                        sanitize_replay_body(value)
                    };
                    (key.clone(), value)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(sanitize_replay_body).collect()),
        Value::String(text) if text.starts_with("data:image/") => {
            Value::String("[image redacted]".to_string())
        }
        other => other.clone(),
    }
}

fn safe_flow_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// Shared proxy state: options, metrics, recent flows, brain gate.
pub struct ProxyState {
    options: ProxyOptions,
    metrics: Mutex<Metrics>,
    recent: Mutex<VecDeque<FlowRecord>>,
    flow_log: Option<FlowLog>,
    gate: Arc<Semaphore>,
}

impl ProxyState {
    pub fn new(options: ProxyOptions) -> Self {
        let flow_log = options.flow_log_path.clone().map(|path| FlowLog {
            path,
            max_bytes: options.flow_max_bytes,
        });
        let gate = Arc::new(Semaphore::new(options.max_concurrent.max(1)));
        Self {
            options,
            metrics: Mutex::new(Metrics::new()),
            recent: Mutex::new(VecDeque::new()),
            flow_log,
            gate,
        }
    }

    pub fn options(&self) -> &ProxyOptions {
        &self.options
    }

    pub fn gate(&self) -> Arc<Semaphore> {
        self.gate.clone()
    }

    pub fn flow_started(&self) {
        if let Ok(mut m) = self.metrics.lock() {
            m.in_flight += 1;
        }
    }

    /// Record a completed flow: metrics + recent ring + JSONL log.
    pub fn record_flow(&self, record: FlowRecord) {
        if let Ok(mut m) = self.metrics.lock() {
            m.in_flight = m.in_flight.saturating_sub(1);
            m.record(&record);
        }
        if let Ok(mut recent) = self.recent.lock() {
            if recent.len() == RECENT_FLOWS_CAP {
                recent.pop_front();
            }
            recent.push_back(record.clone());
        }
        if let Some(log) = &self.flow_log {
            log.append(&record);
        }
    }

    pub fn recent_flows(&self, limit: usize) -> Vec<FlowRecord> {
        match self.recent.lock() {
            Ok(recent) => recent.iter().rev().take(limit).cloned().collect(),
            Err(_) => Vec::new(),
        }
    }

    pub fn metrics_json(&self) -> Value {
        match self.metrics.lock() {
            Ok(m) => m.snapshot(),
            Err(_) => json!({}),
        }
    }

    /// Debug-only replay capture. No-op unless debug is on and a replay
    /// dir is configured. Caps body size and file count (oldest pruned).
    pub fn capture_replay(&self, flow_id: &str, method: &str, path: &str, body: &Value) {
        if !self.options.debug || !safe_flow_id(flow_id) {
            return;
        }
        let Some(dir) = &self.options.replay_dir else {
            return;
        };
        let capture = ReplayCapture {
            method: method.to_string(),
            path: path.to_string(),
            body: sanitize_replay_body(body),
        };
        let Ok(text) = serde_json::to_string(&capture) else {
            return;
        };
        if text.len() > REPLAY_MAX_BODY_BYTES {
            return;
        }
        if std::fs::create_dir_all(dir).is_err() {
            return;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
        let file_path = dir.join(format!("{flow_id}.json"));
        let mut opts = std::fs::OpenOptions::new();
        opts.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        if let Ok(mut file) = opts.open(&file_path) {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = file.set_permissions(std::fs::Permissions::from_mode(0o600));
            }
            let _ = file.write_all(text.as_bytes());
        }
        prune_replay_dir(dir);
    }

    pub fn load_replay(&self, flow_id: &str) -> Option<ReplayCapture> {
        if !safe_flow_id(flow_id) {
            return None;
        }
        let dir = self.options.replay_dir.as_ref()?;
        let text = std::fs::read_to_string(dir.join(format!("{flow_id}.json"))).ok()?;
        if text.len() > REPLAY_MAX_BODY_BYTES {
            return None;
        }
        serde_json::from_str(&text).ok()
    }
}

fn prune_replay_dir(dir: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<(SystemTime, PathBuf)> = entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|x| x == "json"))
        .filter_map(|e| {
            let modified = e.metadata().and_then(|m| m.modified()).ok()?;
            Some((modified, e.path()))
        })
        .collect();
    if files.len() <= REPLAY_MAX_FILES {
        return;
    }
    files.sort_by_key(|(t, _)| *t);
    for (_, path) in files.iter().take(files.len() - REPLAY_MAX_FILES) {
        let _ = std::fs::remove_file(path);
    }
}

pub fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Dedicated brain session indicator for `/health`: whether
/// `MUSE_BRIDGE_BRAIN_SESSION_NAME` is configured and whether the
/// persisted session file exists. The session id itself is never read
/// or exposed. Slug rules mirror `bridge-protocol`'s brain session path.
pub fn dedicated_session_status() -> Value {
    let name = std::env::var("MUSE_BRIDGE_BRAIN_SESSION_NAME")
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty());
    let Some(name) = name else {
        return json!({"configured": false, "persisted": false, "active": false});
    };
    let mut slug = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
        } else if !slug.is_empty() && !slug.ends_with('-') {
            slug.push('-');
        }
    }
    let slug = slug.trim_matches('-');
    let slug = if slug.is_empty() { "brain" } else { slug };
    let persisted = config_dir()
        .join(format!("brain-session-{slug}.json"))
        .exists();
    json!({"configured": true, "persisted": persisted, "active": persisted})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(status: u16, duration_ms: u64) -> FlowRecord {
        FlowRecord {
            ts_unix_ms: now_unix_ms(),
            flow_id: "flow1".into(),
            method: "POST".into(),
            path: "/v1/chat/completions".into(),
            status,
            duration_ms,
            request_bytes: Some(42),
            response_bytes: 7,
            model: Some("muse".into()),
            tool_calls: 1,
            stream: Some(false),
            error: classify_error(status).map(str::to_string),
            key_id: None,
        }
    }

    #[test]
    fn classify_and_metrics() {
        assert_eq!(classify_error(200), None);
        assert_eq!(classify_error(401), Some("auth"));
        assert_eq!(classify_error(429), Some("brain_busy"));
        assert_eq!(classify_error(504), Some("timeout"));
        let state = ProxyState::new(ProxyOptions::default());
        for i in 1..=20u64 {
            state.flow_started();
            state.record_flow(record(if i == 20 { 502 } else { 200 }, i * 10));
        }
        let m = state.metrics_json();
        assert_eq!(m["requests_total"], 20);
        assert_eq!(m["requests_error"], 1);
        assert_eq!(m["latency_p95_ms"], 190);
        assert_eq!(m["last_error"]["class"], "upstream");
        assert_eq!(m["in_flight"], 0);
        assert_eq!(state.recent_flows(5).len(), 5);
    }

    #[test]
    fn flow_log_jsonl_redacted_and_rotates() {
        let dir = std::env::temp_dir().join(format!("bridge-proxy-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("flows.jsonl");
        let state = ProxyState::new(ProxyOptions {
            flow_log_path: Some(path.clone()),
            flow_max_bytes: 200,
            ..ProxyOptions::default()
        });
        state.record_flow(record(200, 5));
        state.record_flow(record(401, 1));
        let text = std::fs::read_to_string(&path).unwrap();
        let parsed: FlowRecord = serde_json::from_str(text.lines().last().unwrap()).unwrap();
        assert_eq!(parsed.error.as_deref(), Some("auth"));
        assert!(!text.contains("prompt"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // Second write crossed the tiny cap, so a rotated generation exists
        // once another flow lands.
        state.record_flow(record(200, 5));
        assert!(dir.join("flows.jsonl.1").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replay_capture_only_in_debug() {
        let dir = std::env::temp_dir().join(format!("bridge-replay-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let off = ProxyState::new(ProxyOptions {
            replay_dir: Some(dir.clone()),
            ..ProxyOptions::default()
        });
        off.capture_replay(
            "abc123",
            "POST",
            "/v1/chat/completions",
            &json!({"messages": []}),
        );
        assert!(
            off.load_replay("abc123").is_none(),
            "debug off captures nothing"
        );
        let on = ProxyState::new(ProxyOptions {
            debug: true,
            replay_dir: Some(dir.clone()),
            ..ProxyOptions::default()
        });
        on.capture_replay(
            "abc123",
            "POST",
            "/v1/chat/completions",
            &json!({"messages": []}),
        );
        let loaded = on.load_replay("abc123").expect("captured");
        assert_eq!(loaded.path, "/v1/chat/completions");
        assert!(
            on.load_replay("../etc/passwd").is_none(),
            "path traversal refused"
        );
        on.capture_replay(
            "img123",
            "POST",
            "/v1/chat/completions",
            &json!({"messages": [{"role": "user", "content": [
                {"type": "text", "text": "olha"},
                {"type": "image_url", "image_url": {"url": "data:image/jpeg;base64,SECRETSHOT"}},
                {"type": "image", "data_base64": "SECRETSHOT2", "mime_type": "image/jpeg"}
            ]}]}),
        );
        let loaded = on.load_replay("img123").expect("captured");
        let text = loaded.body.to_string();
        assert!(!text.contains("SECRETSHOT"), "replay leaked image: {text}");
        assert!(text.contains("[image redacted]"));
        assert!(text.contains("olha"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
