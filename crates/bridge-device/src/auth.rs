//! Device enrolment and token refresh, ported from device/auth.py.
//!
//! Flow: SDK token at gadgets.muse.ai (browser cookie), OTP login on
//! hatch-api.meta.ai, device-token mint + fetch_vms on api.muse.ai.
//! State is the `agent` section of the private 0600 device.json, mutated
//! under an in-process mutex plus an flock sidecar and committed with a
//! unique temp file + rename. No cookie, OTP, token or response body is
//! ever logged, returned or put in an error: failures are fixed codes.

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{json, Map, Value};

pub const SDK_TOKENS_URL: &str = "https://gadgets.muse.ai/api/sdk-tokens";
pub const AUTH_ROOT: &str = "https://hatch-api.meta.ai";
pub const DEVICE_ROOT: &str = "https://api.muse.ai";
const SDK_LABEL: &str = "muser CLI";
const SDK_TERMS_VERSION: &str = "2026-10-02-en";
const API_VERSION: &str = "1.0.0";
const SECTION: &str = "agent";
const MAX_STATE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthError(pub &'static str);
impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for AuthError {}
pub type AuthResult<T> = Result<T, AuthError>;
fn err<T>(code: &'static str) -> AuthResult<T> {
    Err(AuthError(code))
}

/// Normalise a 6-digit OTP (fullwidth digits, spaces/dashes stripped);
/// the value is never echoed in the error.
pub fn normalize_otp(value: &str) -> AuthResult<String> {
    let cleaned: String = value
        .chars()
        .map(|c| {
            if ('\u{ff10}'..='\u{ff19}').contains(&c) {
                char::from_u32(c as u32 - 0xfee0).unwrap_or(c)
            } else {
                c
            }
        })
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    if cleaned.len() == 6 && cleaned.chars().all(|c| c.is_ascii_digit()) {
        Ok(cleaned)
    } else {
        err("otp_format")
    }
}

fn safe_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 4096
        && value.chars().all(|c| (c as u32) >= 32 && (c as u32) != 127)
}
fn safe_text(value: &str) -> bool {
    !value.is_empty()
        && value.chars().count() <= 256
        && value.chars().all(|c| (c as u32) >= 32 && (c as u32) != 127)
}
pub fn valid_node_id(value: &str) -> bool {
    value.strip_prefix("homelink-").is_some_and(|rest| {
        !rest.is_empty()
            && rest.len() <= 128
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    })
}
fn token_of(obj: Option<&Value>, key: &str) -> String {
    obj.and_then(|o| o.get(key))
        .and_then(|v| v.as_str())
        .filter(|v| safe_token(v))
        .unwrap_or_default()
        .to_string()
}
fn text_of(obj: Option<&Value>, key: &str) -> String {
    obj.and_then(|o| o.get(key))
        .and_then(|v| v.as_str())
        .filter(|v| safe_text(v))
        .unwrap_or_default()
        .to_string()
}
fn payload_of(obj: &Value) -> &Value {
    match obj.get("payload") {
        Some(p) if p.is_object() => p,
        _ => obj,
    }
}
fn device_pair(obj: Option<&Value>) -> Option<(String, String)> {
    let access = token_of(obj, "access_token");
    let refresh = token_of(obj, "refresh_token");
    if access.is_empty() || refresh.is_empty() {
        None
    } else {
        Some((access, refresh))
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmCredentials {
    pub vm_id: String,
    pub vm_auth_token: String,
}
fn vm_pair(obj: Option<&Value>) -> Option<VmCredentials> {
    let vm_id = text_of(obj, "vm_id");
    let vm_auth_token = token_of(obj, "vm_auth_token");
    if vm_id.is_empty() || vm_auth_token.is_empty() {
        None
    } else {
        Some(VmCredentials {
            vm_id,
            vm_auth_token,
        })
    }
}
fn refresh_suffix(value: &str) -> String {
    let stripped = value.strip_prefix("hatch_refresh:").unwrap_or(value);
    if safe_token(stripped) {
        stripped.to_string()
    } else {
        String::new()
    }
}
fn select_vm(list: Option<&Value>, previous: Option<&VmCredentials>) -> Option<VmCredentials> {
    let items = list?.as_array()?;
    let wanted = previous.map(|p| p.vm_id.as_str()).unwrap_or_default();
    let stale = previous
        .map(|p| p.vm_auth_token.as_str())
        .unwrap_or_default();
    let mut fallback = None;
    for item in items {
        if let Some(pair) = vm_pair(Some(item)) {
            if pair.vm_auth_token == stale {
                continue;
            }
            if !wanted.is_empty() && pair.vm_id == wanted {
                return Some(pair);
            }
            if fallback.is_none() {
                fallback = Some(pair);
            }
        }
    }
    fallback
}
fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut buf);
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

/// Injectable HTTP layer (offline tests). Implementations must return
/// only fixed error codes; response bodies never reach an error.
#[async_trait]
pub trait AuthHttp: Send + Sync {
    async fn request(
        &self,
        method: &str,
        url: &str,
        bearer: Option<&str>,
        body: Option<Value>,
        failure: &'static str,
    ) -> AuthResult<Value>;
}

/// Load a Cookie header value from a jar; require hatch_sess
/// (engines/noise.py load_cookies). The value is never logged.
pub fn load_cookies(path: &Path) -> AuthResult<String> {
    let text = fs::read_to_string(path).map_err(|_| AuthError("cookie_unavailable"))?;
    let raw = text.trim();
    if raw.starts_with('{') {
        if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
            let values = match parsed.get("cookies") {
                Some(c) if c.is_object() => c.clone(),
                _ => parsed.clone(),
            };
            if let Some(map) = values.as_object() {
                if map
                    .get("hatch_sess")
                    .and_then(|v| v.as_str())
                    .is_some_and(|v| !v.is_empty())
                {
                    let pairs: Vec<String> = map
                        .iter()
                        .filter_map(|(k, v)| v.as_str().map(|v| format!("{k}={v}")))
                        .collect();
                    return Ok(pairs.join("; "));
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
        let cols: Vec<&str> = line.split('\t').collect();
        if cols.len() >= 7 {
            jar_rows = true;
            if !cols[5].is_empty() {
                parts.push(format!("{}={}", cols[5], cols[6]));
            }
        }
    }
    if jar_rows {
        if parts.iter().any(|p| p.starts_with("hatch_sess=")) {
            return Ok(parts.join("; "));
        }
        return err("cookie_unavailable");
    }
    if raw.contains("hatch_sess=") {
        return Ok(raw.to_string());
    }
    err("cookie_unavailable")
}

pub struct ReqwestAuthHttp {
    client: reqwest::Client,
    cookie_path: PathBuf,
}
impl ReqwestAuthHttp {
    pub fn new(cookie_path: PathBuf) -> Self {
        bridge_core::install_tls_crypto_provider();
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(25))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            client,
            cookie_path,
        }
    }
}
#[async_trait]
impl AuthHttp for ReqwestAuthHttp {
    async fn request(
        &self,
        method: &str,
        url: &str,
        bearer: Option<&str>,
        body: Option<Value>,
        failure: &'static str,
    ) -> AuthResult<Value> {
        let mut req = match method {
            "GET" => self.client.get(url),
            _ => self.client.post(url),
        };
        req = req
            .header("X-API-Version", API_VERSION)
            .header("Accept", "application/json");
        if let Some(token) = bearer {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        if url.starts_with("https://gadgets.muse.ai/") {
            req = req
                .header("Origin", "https://gadgets.muse.ai")
                .header("Referer", "https://gadgets.muse.ai/")
                .header("Sec-Fetch-Site", "same-origin")
                .header("Sec-Fetch-Mode", "cors")
                .header("Sec-Fetch-Dest", "empty");
            if self.cookie_path.is_file() {
                let cookie = load_cookies(&self.cookie_path).map_err(|_| AuthError(failure))?;
                req = req.header("Cookie", cookie);
            }
        }
        if let Some(body) = body {
            req = req.json(&body);
        }
        let response = req.send().await.map_err(|_| AuthError(failure))?;
        if !matches!(response.status().as_u16(), 200 | 201) {
            return err(failure);
        }
        let payload: Value = response.json().await.map_err(|_| AuthError(failure))?;
        if payload.is_object() {
            Ok(payload)
        } else {
            err(failure)
        }
    }
}

fn state_mutex() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}
/// Held for a whole read/HTTP/write cycle: in-process mutex plus an
/// flock on a stable sidecar (the state file itself is replaced).
struct StateGuard {
    _mutex: tokio::sync::MutexGuard<'static, ()>,
    file: Option<fs::File>,
}
impl Drop for StateGuard {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            use std::os::unix::io::AsRawFd;
            extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            unsafe { flock(file.as_raw_fd(), 8) };
        }
    }
}

pub struct DeviceAuth {
    path: PathBuf,
    http: Arc<dyn AuthHttp>,
}
impl DeviceAuth {
    pub fn new(path: PathBuf, cookie_path: PathBuf) -> Self {
        Self {
            path,
            http: Arc::new(ReqwestAuthHttp::new(cookie_path)),
        }
    }
    pub fn with_http(path: PathBuf, http: Arc<dyn AuthHttp>) -> Self {
        Self { path, http }
    }
    pub fn path(&self) -> &Path {
        &self.path
    }

    async fn lock(&self) -> StateGuard {
        let mutex = state_mutex().lock().await;
        let mut file = None;
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        let lock_path = self.path.with_file_name(format!(
            "{}.lock",
            self.path.file_name().unwrap_or_default().to_string_lossy()
        ));
        if let Ok(opened) = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)
        {
            let _ = opened.set_permissions(fs::Permissions::from_mode(0o600));
            use std::os::unix::io::AsRawFd;
            extern "C" {
                fn flock(fd: i32, operation: i32) -> i32;
            }
            // Blocking flock on a tokio worker: state cycles are short and
            // single-writer by design (the Python daemon does the same).
            if unsafe { flock(opened.as_raw_fd(), 2) } == 0 {
                file = Some(opened);
            }
        }
        StateGuard {
            _mutex: mutex,
            file,
        }
    }

    fn read_raw(&self) -> Map<String, Value> {
        let Ok(meta) = fs::symlink_metadata(&self.path) else {
            return Map::new();
        };
        if !meta.file_type().is_file()
            || meta.nlink() > 1
            || meta.permissions().mode() & 0o077 != 0
            || meta.len() > MAX_STATE_BYTES
        {
            return Map::new();
        }
        fs::read_to_string(&self.path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }
    fn agent(&self) -> Map<String, Value> {
        self.read_raw()
            .get(SECTION)
            .and_then(|v| v.as_object().cloned())
            .unwrap_or_default()
    }
    fn write_agent(&self, agent: &Map<String, Value>) -> AuthResult<()> {
        let mut raw = self.read_raw();
        raw.insert(SECTION.to_string(), Value::Object(agent.clone()));
        let parent = self
            .path
            .parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| PathBuf::from("."));
        fs::create_dir_all(&parent).map_err(|_| AuthError("state_write_failed"))?;
        let _ = fs::set_permissions(&parent, fs::Permissions::from_mode(0o700));
        if let Ok(meta) = fs::symlink_metadata(&self.path) {
            if !meta.file_type().is_file() {
                return err("state_write_failed");
            }
        }
        let tmp = parent.join(format!(
            ".{}.{}.tmp",
            self.path.file_name().unwrap_or_default().to_string_lossy(),
            random_hex(8)
        ));
        let text = format!("{}\n", Value::Object(raw));
        let write = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(text.as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &self.path)?;
            fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600))
        })();
        if write.is_err() {
            let _ = fs::remove_file(&tmp);
            return err("state_write_failed");
        }
        Ok(())
    }

    async fn sdk_token(&self, mut agent: Map<String, Value>) -> AuthResult<Map<String, Value>> {
        if token_of(Some(&Value::Object(agent.clone())), "sdk_token").starts_with("mgst_") {
            return Ok(agent);
        }
        let listed = self
            .http
            .request("GET", SDK_TOKENS_URL, None, None, "sdk_tokens_unavailable")
            .await?;
        let mut existing = String::new();
        let mut token_id = String::new();
        if let Some(tokens) = listed.get("tokens").and_then(|v| v.as_array()) {
            for item in tokens {
                let candidate = token_of(Some(item), "token");
                if candidate.starts_with("mgst_") {
                    existing = candidate;
                    token_id = text_of(Some(item), "id");
                    break;
                }
            }
        }
        if existing.is_empty() {
            let issued = self
                .http
                .request(
                    "POST",
                    SDK_TOKENS_URL,
                    None,
                    Some(json!({"label": SDK_LABEL, "termsVersion": SDK_TERMS_VERSION})),
                    "sdk_issue_failed",
                )
                .await?;
            existing = token_of(Some(&issued), "token");
            token_id = text_of(issued.get("sdkToken"), "id");
            if !existing.starts_with("mgst_") {
                return err("sdk_issue_failed");
            }
        }
        agent.insert("sdk_token".into(), json!(existing));
        agent.insert("sdk_token_id".into(), json!(token_id));
        self.write_agent(&agent)?;
        Ok(agent)
    }

    async fn browser_start(&self, mut agent: Map<String, Value>, contact: &str) -> AuthResult<()> {
        let device_id = random_hex(16);
        let waterfall_id = random_hex(16);
        let params = json!({"device_id": device_id, "waterfall_id": waterfall_id});
        let started = self
            .http
            .request(
                "POST",
                &format!("{AUTH_ROOT}/hatch/auth/start"),
                None,
                Some(params.clone()),
                "auth_start_failed",
            )
            .await?;
        let access_token = token_of(Some(&started), "access_token");
        if access_token.is_empty() {
            return err("auth_start_failed");
        }
        self.http
            .request(
                "POST",
                &format!("{AUTH_ROOT}/hatch/auth/login_options"),
                Some(&access_token),
                Some(params.clone()),
                "login_options_failed",
            )
            .await?;
        let mut body = params.as_object().cloned().unwrap_or_default();
        body.insert("contact_point".into(), json!(contact));
        let sent = self
            .http
            .request(
                "POST",
                &format!("{AUTH_ROOT}/hatch/auth/send_otp"),
                Some(&access_token),
                Some(Value::Object(body)),
                "send_otp_failed",
            )
            .await?;
        let auth_state = token_of(Some(&sent), "auth_state");
        if auth_state.is_empty() {
            return err("send_otp_failed");
        }
        let created = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0);
        agent.insert(
            "pending".into(),
            json!({
            "device_id": device_id, "waterfall_id": waterfall_id,
            "access_token": access_token, "auth_state": auth_state,
            "created_at": created }),
        );
        self.write_agent(&agent)
    }

    async fn confirm(&self, mut agent: Map<String, Value>, code: &str) -> AuthResult<()> {
        let pending = agent.get("pending").cloned().unwrap_or(Value::Null);
        let auth_state = token_of(Some(&pending), "auth_state");
        let device_id = text_of(Some(&pending), "device_id");
        let waterfall_id = text_of(Some(&pending), "waterfall_id");
        let access_token = token_of(Some(&pending), "access_token");
        if auth_state.is_empty()
            || device_id.is_empty()
            || waterfall_id.is_empty()
            || access_token.is_empty()
        {
            return err("login_not_started");
        }
        let confirmed = self
            .http
            .request(
                "POST",
                &format!("{AUTH_ROOT}/hatch/auth/confirm_otp"),
                Some(&access_token),
                Some(json!({"device_id": device_id, "waterfall_id": waterfall_id,
                "auth_state": auth_state, "otp_code": code,
                "supports_account_selection": true})),
                "confirm_otp_failed",
            )
            .await?;
        for flag in [
            "account_selection_required",
            "two_factor_required",
            "checkpoint_required",
            "requires_birthday",
            "requires_name",
        ] {
            if confirmed
                .get(flag)
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
            {
                return err("additional_auth_required");
            }
        }
        let abra_token = token_of(Some(&confirmed), "abra_access_token");
        if abra_token.is_empty() {
            return err("confirm_otp_failed");
        }
        let mut node_id = text_of(Some(&Value::Object(agent.clone())), "node_id");
        if !valid_node_id(&node_id) {
            node_id = format!("homelink-{}", random_hex(6));
            agent.insert("node_id".into(), json!(node_id));
        }
        let sdk_token = token_of(Some(&Value::Object(agent.clone())), "sdk_token");
        if sdk_token.is_empty() {
            return err("sdk_issue_failed");
        }
        let minted = self
            .http
            .request(
                "POST",
                &format!("{DEVICE_ROOT}/device_token/mint"),
                Some(&abra_token),
                Some(json!({"device_id": node_id, "sdk_token": sdk_token})),
                "mint_failed",
            )
            .await?;
        let pair = device_pair(Some(payload_of(&minted))).ok_or(AuthError("mint_failed"))?;
        // Fetch before committing: a failed fetch must not leave a
        // half-enrolled state that a consumed OTP can never repair.
        let fetched = self
            .http
            .request(
                "GET",
                &format!("{DEVICE_ROOT}/fetch_vms"),
                Some(&pair.0),
                None,
                "fetch_vms_failed",
            )
            .await?;
        let vm = select_vm(fetched.get("vm_list"), None).ok_or(AuthError("fetch_vms_failed"))?;
        agent.insert(
            "device".into(),
            json!({"access_token": pair.0, "refresh_token": pair.1}),
        );
        agent.insert(
            "vm".into(),
            json!({"vm_id": vm.vm_id, "vm_auth_token": vm.vm_auth_token}),
        );
        agent.remove("pending");
        self.write_agent(&agent)
    }

    /// Renew the device token pair and VM auth token. The whole cycle
    /// holds the state lock (a refresh token is single-use: a concurrent
    /// daemon/CLI refresh must not double-spend it), a compare-and-swap
    /// guards the commit, and failures keep the previous state untouched.
    pub async fn refresh(&self) -> AuthResult<Value> {
        let _guard = self.lock().await;
        let agent = self.agent();
        let agent_value = Value::Object(agent.clone());
        let old_pair = device_pair(agent.get("device"));
        let old_vm = vm_pair(agent.get("vm"));
        let sdk_token = token_of(Some(&agent_value), "sdk_token");
        let node_id = text_of(Some(&agent_value), "node_id");
        let (Some(old_pair), true, true) =
            (old_pair, !sdk_token.is_empty(), valid_node_id(&node_id))
        else {
            return err("not_enrolled");
        };
        let refresh_token = refresh_suffix(&old_pair.1);
        if refresh_token.is_empty() {
            return err("not_enrolled");
        }
        let bearer = format!("hatch_refresh:{refresh_token}");
        let refreshed = self
            .http
            .request(
                "POST",
                &format!("{DEVICE_ROOT}/device_token/refresh"),
                Some(&bearer),
                Some(json!({"device_id": node_id, "sdk_token": sdk_token})),
                "refresh_failed",
            )
            .await?;
        let pair = device_pair(Some(payload_of(&refreshed))).ok_or(AuthError("refresh_failed"))?;
        if pair.0 == old_pair.0 && refresh_suffix(&pair.1) == refresh_suffix(&old_pair.1) {
            return err("refresh_failed");
        }
        let fetched = self
            .http
            .request(
                "GET",
                &format!("{DEVICE_ROOT}/fetch_vms"),
                Some(&pair.0),
                None,
                "fetch_vms_failed",
            )
            .await?;
        let vm = select_vm(fetched.get("vm_list"), old_vm.as_ref())
            .ok_or(AuthError("fetch_vms_failed"))?;
        let current = self.agent();
        if device_pair(current.get("device")).as_ref() != Some(&old_pair)
            || vm_pair(current.get("vm")) != old_vm
        {
            return err("refresh_conflict");
        }
        let mut updated = current;
        updated.insert(
            "device".into(),
            json!({"access_token": pair.0, "refresh_token": pair.1}),
        );
        updated.insert(
            "vm".into(),
            json!({"vm_id": vm.vm_id, "vm_auth_token": vm.vm_auth_token}),
        );
        self.write_agent(&updated)?;
        Ok(json!({"status": "refreshed", "enrolled": true,
                  "message": "device token refreshed"}))
    }

    /// Send a verification code, or confirm one when `otp` is supplied.
    /// Returns a fixed, secret-free status dict.
    pub async fn enroll(&self, contact: Option<&str>, otp: Option<&str>) -> AuthResult<Value> {
        let _guard = self.lock().await;
        let agent = self.agent();
        if let Some(otp) = otp {
            let code = normalize_otp(otp)?;
            self.confirm(agent, &code).await?;
            return Ok(json!({"status": "enrolled", "enrolled": true,
                             "message": "device enrolled"}));
        }
        let contact = contact.unwrap_or_default().trim();
        if contact.is_empty()
            || contact.chars().count() > 320
            || contact
                .chars()
                .any(|c| (c as u32) < 32 || (c as u32) == 127)
        {
            return err("invalid_contact");
        }
        if vm_pair(agent.get("vm")).is_some() && device_pair(agent.get("device")).is_some() {
            return Ok(json!({"status": "already_enrolled", "enrolled": true,
                             "message": "already enrolled"}));
        }
        let agent = self.sdk_token(agent).await?;
        self.browser_start(agent, contact).await?;
        Ok(json!({"status": "code_sent", "enrolled": false,
                  "message": "verification code sent; confirm with --otp"}))
    }

    /// Enrolment flags only: no token, id, contact or OTP value.
    pub fn status(&self) -> Value {
        let agent = self.agent();
        let agent_value = Value::Object(agent.clone());
        json!({
            "enrolled": vm_pair(agent.get("vm")).is_some()
                && device_pair(agent.get("device")).is_some(),
            "sdk_token_ready": !token_of(Some(&agent_value), "sdk_token").is_empty(),
            "device_pair_ready": device_pair(agent.get("device")).is_some(),
            "vm_ready": vm_pair(agent.get("vm")).is_some(),
            "code_pending": agent.get("pending")
                .is_some_and(|p| !token_of(Some(p), "auth_state").is_empty()),
        })
    }
    pub fn vm_credentials(&self) -> AuthResult<VmCredentials> {
        vm_pair(self.agent().get("vm")).ok_or(AuthError("not_enrolled"))
    }
    pub fn node_id(&self) -> AuthResult<String> {
        let agent = Value::Object(self.agent());
        let node_id = text_of(Some(&agent), "node_id");
        if valid_node_id(&node_id) {
            Ok(node_id)
        } else {
            err("not_enrolled")
        }
    }
}
