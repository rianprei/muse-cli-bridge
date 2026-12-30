//! Per-client API keys for the loopback HTTP surface (item 4).
//!
//! Pattern follows www222fff/muse2api's per-client keys (MIT): the
//! plaintext key is shown exactly once at creation, only its SHA-256
//! hash and a short display prefix are persisted, and usage is
//! aggregated per key. On top of that pattern this store adds a
//! per-key daily request limit (`daily_limit`, UTC day) enforced at
//! admission time, before the engine is touched.
//!
//! Invariants:
//! - The store file is `0600` under a `0700` directory, written
//!   atomically (temp file + rename), and a symlink target is refused.
//! - Plaintext keys are never stored, logged, or returned after
//!   creation. Verification compares hashes in constant time over
//!   *every* stored key (no early exit), so timing does not reveal
//!   which key matched.
//! - Usage counters (`total_requests`, `requests_today`,
//!   `errors_today`, `last_used_at`) persist with the key, so the
//!   daily limit survives a restart. Admission increments and
//!   persists synchronously: localhost volume makes that cheap, and
//!   a crash cannot refund quota.
//! - Audit/flow records carry only the key *id*, never key material.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

pub const KEYS_FILE_ENV: &str = "MUSE_BRIDGE_CLIENT_KEYS_FILE";
pub const KEY_PREFIX: &str = "mbk-";
const DISPLAY_PREFIX_LEN: usize = 12; // "mbk-" + 8 chars, muse2api-style
const MAX_KEYS: usize = 256;
const MAX_NAME_LEN: usize = 80;

pub fn default_keys_path() -> PathBuf {
    if let Ok(raw) = std::env::var(KEYS_FILE_ENV) {
        let raw = raw.trim();
        if !raw.is_empty() {
            return PathBuf::from(raw);
        }
    }
    dirs::home_dir()
        .unwrap_or_default()
        .join(".config/muse-cli-bridge/client-keys.json")
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// UTC day number for a unix timestamp; the daily window boundary.
pub fn utc_day(secs: u64) -> u64 {
    secs / 86_400
}

/// Seconds until the next UTC midnight (Retry-After for a spent key).
pub fn secs_until_utc_midnight(secs: u64) -> u64 {
    86_400 - (secs % 86_400)
}

fn hash_hex(key: &str) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(key.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Constant-time equality over equal-length hash strings.
fn ct_eq_str(a: &str, b: &str) -> bool {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let mut diff = (a.len() ^ b.len()) as u32;
    for i in 0..a.len().max(b.len()) {
        diff |= (a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0)) as u32;
    }
    diff == 0
}

fn generate_plaintext() -> String {
    // Two v4 UUIDs = 244 bits of OS randomness, hex-encoded. Pure
    // Rust, no extra rand dependency (uuid already pulls getrandom).
    format!(
        "{KEY_PREFIX}{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ClientKey {
    pub id: String,
    pub name: String,
    /// Display prefix only (`mbk-xxxxxxxx`); never enough to auth.
    pub prefix: String,
    /// SHA-256 hex of the plaintext. Never leaves this module in a
    /// public view.
    hash: String,
    pub scopes: Vec<String>,
    /// Max admitted requests per UTC day; `None` = unlimited.
    pub daily_limit: Option<u64>,
    pub revoked: bool,
    pub created_at: u64,
    pub last_used_at: u64,
    pub total_requests: u64,
    pub total_errors: u64,
    /// UTC day the `*_today` counters belong to.
    pub usage_day: u64,
    pub requests_today: u64,
    pub errors_today: u64,
}

impl ClientKey {
    /// Public view: no hash, no plaintext, usage included.
    pub fn public(&self, now: u64) -> Value {
        let today = if self.usage_day == utc_day(now) {
            self.requests_today
        } else {
            0
        };
        let errors_today = if self.usage_day == utc_day(now) {
            self.errors_today
        } else {
            0
        };
        json!({
            "id": self.id,
            "name": self.name,
            "prefix": self.prefix,
            "scopes": self.scopes,
            "daily_limit": self.daily_limit,
            "revoked": self.revoked,
            "created_at": self.created_at,
            "last_used_at": self.last_used_at,
            "usage": {
                "total_requests": self.total_requests,
                "total_errors": self.total_errors,
                "requests_today": today,
                "errors_today": errors_today,
                "daily_limit": self.daily_limit,
                "remaining_today": self.daily_limit.map(|l| l.saturating_sub(today)),
                "resets_at": (utc_day(now) + 1) * 86_400,
            },
        })
    }

    fn roll_day(&mut self, now: u64) {
        let day = utc_day(now);
        if self.usage_day != day {
            self.usage_day = day;
            self.requests_today = 0;
            self.errors_today = 0;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmitError {
    /// Daily limit spent; retry after this many seconds.
    DailyLimit { retry_after_secs: u64, limit: u64 },
    /// Store could not persist the admission; fail closed.
    StoreUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub key_id: String,
    pub name: String,
    pub scopes: Vec<String>,
    pub daily_limit: Option<u64>,
    pub requests_today: u64,
}

/// File-backed key store. `path: None` = in-memory only (tests and
/// the open-by-default surface before any key is created).
pub struct ClientKeyStore {
    path: Option<PathBuf>,
    keys: Mutex<Vec<ClientKey>>,
    /// (mtime, len) of the store file as last seen by this process.
    /// The CLI (`keys create`) and the HTTP server are separate
    /// processes over one file: refresh-on-change makes CLI-created
    /// keys work without a server restart (and CLI revocations bite
    /// immediately).
    stamp: Mutex<Option<(SystemTime, u64)>>,
}

fn file_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

fn read_keys_file(path: &Path) -> Result<Vec<ClientKey>, String> {
    if !path.exists() {
        return Ok(Vec::new());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let meta = std::fs::symlink_metadata(path)
            .map_err(|_| "client keys file unreadable".to_string())?;
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("client keys file is not a regular file".into());
        }
        if meta.permissions().mode() & 0o077 != 0 {
            return Err("client keys file must be mode 0600".into());
        }
    }
    let text =
        std::fs::read_to_string(path).map_err(|_| "client keys file unreadable".to_string())?;
    if text.trim().is_empty() {
        Ok(Vec::new())
    } else {
        serde_json::from_str::<Vec<ClientKey>>(&text)
            .map_err(|_| "client keys file is malformed".to_string())
    }
}

impl ClientKeyStore {
    pub fn in_memory() -> Self {
        Self {
            path: None,
            keys: Mutex::new(Vec::new()),
            stamp: Mutex::new(None),
        }
    }

    /// Load from `path` if it exists. A malformed or loose-permission
    /// file is an error, never a silent empty store: silently dropping
    /// keys would either lock clients out or, worse, reopen the
    /// surface. Callers decide how to fail.
    pub fn load(path: PathBuf) -> Result<Self, String> {
        let keys = read_keys_file(&path)?;
        let stamp = file_stamp(&path);
        Ok(Self {
            path: Some(path),
            keys: Mutex::new(keys),
            stamp: Mutex::new(stamp),
        })
    }

    /// Reload from disk when another process (the `keys` CLI)
    /// rewrote the store file. A malformed rewrite fails closed:
    /// keys clear rather than a revoked key staying valid.
    fn refresh(&self) {
        let Some(path) = &self.path else {
            return;
        };
        let current = file_stamp(path);
        {
            let Ok(stamp) = self.stamp.lock() else {
                return;
            };
            if *stamp == current {
                return;
            }
        }
        let loaded = read_keys_file(path).unwrap_or_default();
        if let Ok(mut keys) = self.keys.lock() {
            *keys = loaded;
        }
        if let Ok(mut stamp) = self.stamp.lock() {
            *stamp = current;
        }
    }

    pub fn from_env() -> Result<Self, String> {
        Self::load(default_keys_path())
    }

    pub fn is_empty(&self) -> bool {
        self.refresh();
        self.keys.lock().map(|k| k.is_empty()).unwrap_or(true)
    }

    pub fn len(&self) -> usize {
        self.refresh();
        self.keys.lock().map(|k| k.len()).unwrap_or(0)
    }

    fn persist_locked(&self, keys: &[ClientKey]) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        write_private(path, keys)?;
        if let Ok(mut stamp) = self.stamp.lock() {
            *stamp = file_stamp(path);
        }
        Ok(())
    }

    /// Create a key. Returns the public view plus the plaintext,
    /// which the caller must show exactly once and never log.
    pub fn create(
        &self,
        name: &str,
        scopes: Vec<String>,
        daily_limit: Option<u64>,
    ) -> Result<(Value, String), String> {
        self.refresh();
        let name = sanitize_name(name)?;
        let scopes = sanitize_scopes(scopes);
        let plaintext = generate_plaintext();
        let now = now_secs();
        let key = ClientKey {
            id: format!("key_{}", &uuid::Uuid::new_v4().simple().to_string()[..12]),
            name,
            prefix: plaintext.chars().take(DISPLAY_PREFIX_LEN).collect(),
            hash: hash_hex(&plaintext),
            scopes,
            daily_limit,
            revoked: false,
            created_at: now,
            last_used_at: 0,
            total_requests: 0,
            total_errors: 0,
            usage_day: utc_day(now),
            requests_today: 0,
            errors_today: 0,
        };
        let mut keys = self.keys.lock().map_err(|_| "key store poisoned")?;
        if keys.len() >= MAX_KEYS {
            return Err("too many client keys".into());
        }
        let public = key.public(now);
        keys.push(key);
        if let Err(err) = self.persist_locked(&keys) {
            keys.pop();
            return Err(err);
        }
        Ok((public, plaintext))
    }

    /// Verify a presented key without consuming quota. Returns the
    /// admission identity; `admit` is the quota-consuming step.
    pub fn verify(&self, presented: &str) -> Option<(String, Vec<String>)> {
        if presented.is_empty() {
            return None;
        }
        self.refresh();
        let digest = hash_hex(presented);
        let keys = self.keys.lock().ok()?;
        let mut found: Option<(String, Vec<String>)> = None;
        // No early exit: timing must not reveal which key matched.
        for key in keys.iter() {
            if ct_eq_str(&digest, &key.hash) && !key.revoked {
                found = Some((key.id.clone(), key.scopes.clone()));
            }
        }
        found
    }

    /// Consume one request from `key_id`'s daily budget.
    pub fn admit(&self, key_id: &str, now: u64) -> Result<Admission, AdmitError> {
        self.refresh();
        let mut keys = self.keys.lock().map_err(|_| AdmitError::StoreUnavailable)?;
        let Some(key) = keys.iter_mut().find(|k| k.id == key_id && !k.revoked) else {
            return Err(AdmitError::StoreUnavailable);
        };
        key.roll_day(now);
        if let Some(limit) = key.daily_limit {
            if key.requests_today >= limit {
                return Err(AdmitError::DailyLimit {
                    retry_after_secs: secs_until_utc_midnight(now),
                    limit,
                });
            }
        }
        key.requests_today += 1;
        key.total_requests += 1;
        key.last_used_at = now;
        let admission = Admission {
            key_id: key.id.clone(),
            name: key.name.clone(),
            scopes: key.scopes.clone(),
            daily_limit: key.daily_limit,
            requests_today: key.requests_today,
        };
        // Persist before admitting: a crash must not refund quota.
        // On failure roll the counters back and fail closed.
        if self.persist_locked(&keys).is_err() {
            if let Some(key) = keys.iter_mut().find(|k| k.id == key_id) {
                key.requests_today = key.requests_today.saturating_sub(1);
                key.total_requests = key.total_requests.saturating_sub(1);
            }
            return Err(AdmitError::StoreUnavailable);
        }
        Ok(admission)
    }

    /// Record a completed request's outcome for usage. Best-effort:
    /// the admission already counted the request.
    pub fn record_outcome(&self, key_id: &str, status: u16, now: u64) {
        if status < 400 {
            return;
        }
        self.refresh();
        if let Ok(mut keys) = self.keys.lock() {
            if let Some(key) = keys.iter_mut().find(|k| k.id == key_id) {
                key.roll_day(now);
                key.errors_today += 1;
                key.total_errors += 1;
                let _ = self.persist_locked(&keys);
            }
        }
    }

    pub fn list_public(&self, now: u64) -> Vec<Value> {
        self.refresh();
        self.keys
            .lock()
            .map(|keys| keys.iter().map(|k| k.public(now)).collect())
            .unwrap_or_default()
    }

    pub fn usage_public(&self, now: u64) -> Value {
        self.refresh();
        let data: Vec<Value> = self
            .keys
            .lock()
            .map(|keys| {
                keys.iter()
                    .map(|k| {
                        let public = k.public(now);
                        json!({
                            "key_id": k.id,
                            "name": k.name,
                            "prefix": k.prefix,
                            "revoked": k.revoked,
                            "usage": public["usage"].clone(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        json!({ "data": data })
    }

    pub fn get_public(&self, key_id: &str, now: u64) -> Option<Value> {
        self.refresh();
        self.keys
            .lock()
            .ok()?
            .iter()
            .find(|k| k.id == key_id)
            .map(|k| k.public(now))
    }

    /// Patch name / revoked / daily_limit / scopes. `daily_limit` is
    /// `Some(None)` to clear the limit, `None` to leave it.
    pub fn update(
        &self,
        key_id: &str,
        name: Option<&str>,
        revoked: Option<bool>,
        daily_limit: Option<Option<u64>>,
        scopes: Option<Vec<String>>,
    ) -> Result<Option<Value>, String> {
        self.refresh();
        let mut keys = self.keys.lock().map_err(|_| "key store poisoned")?;
        let Some(key) = keys.iter_mut().find(|k| k.id == key_id) else {
            return Ok(None);
        };
        if let Some(name) = name {
            key.name = sanitize_name(name)?;
        }
        if let Some(revoked) = revoked {
            key.revoked = revoked;
        }
        if let Some(limit) = daily_limit {
            key.daily_limit = limit;
        }
        if let Some(scopes) = scopes {
            key.scopes = sanitize_scopes(scopes);
        }
        let public = key.public(now_secs());
        self.persist_locked(&keys)?;
        Ok(Some(public))
    }

    pub fn delete(&self, key_id: &str) -> Result<bool, String> {
        self.refresh();
        let mut keys = self.keys.lock().map_err(|_| "key store poisoned")?;
        let before = keys.len();
        keys.retain(|k| k.id != key_id);
        if keys.len() == before {
            return Ok(false);
        }
        self.persist_locked(&keys)?;
        Ok(true)
    }
}

fn sanitize_name(name: &str) -> Result<String, String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_NAME_LEN {
        return Err("key name must be 1..=80 chars".into());
    }
    if name.chars().any(|c| c.is_control()) {
        return Err("key name must not contain control characters".into());
    }
    Ok(name.to_string())
}

pub fn sanitize_scopes(scopes: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = scopes
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "models" | "chat" | "health"))
        .collect();
    out.sort();
    out.dedup();
    if out.is_empty() {
        out = vec!["models".into(), "chat".into(), "health".into()];
    }
    out
}

fn write_private(path: &Path, keys: &[ClientKey]) -> Result<(), String> {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err("refusing to write client keys through a symlink".into());
        }
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|_| "client keys directory unavailable".to_string())?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
            }
        }
    }
    let text = serde_json::to_string_pretty(keys).map_err(|_| "key store encode")?;
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    let write = (|| -> std::io::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        use std::io::Write;
        let mut file = options.open(&tmp)?;
        file.write_all(text.as_bytes())?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if write.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err("client keys file could not be written".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (PathBuf, ClientKeyStore) {
        let dir = std::env::temp_dir().join(format!(
            "bridge-client-keys-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("client-keys.json");
        let store = ClientKeyStore::load(path.clone()).unwrap();
        (path, store)
    }

    #[test]
    fn create_shows_plaintext_once_and_persists_hash_only() {
        let (path, store) = temp_store();
        let (public, plaintext) = store
            .create("opencode", vec!["chat".into()], Some(10))
            .unwrap();
        assert!(plaintext.starts_with(KEY_PREFIX));
        assert_eq!(public["prefix"], &plaintext[..DISPLAY_PREFIX_LEN]);
        assert!(public.get("hash").is_none());
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(
            !on_disk.contains(&plaintext),
            "plaintext must never persist"
        );
        assert!(on_disk.contains(&hash_hex(&plaintext)));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // Reload: verify works, wrong key and revoked key do not.
        let reloaded = ClientKeyStore::load(path).unwrap();
        let (id, scopes) = reloaded.verify(&plaintext).unwrap();
        assert_eq!(scopes, vec!["chat".to_string()]);
        assert!(reloaded.verify("mbk-wrong").is_none());
        reloaded.update(&id, None, Some(true), None, None).unwrap();
        assert!(reloaded.verify(&plaintext).is_none());
    }

    #[test]
    fn daily_limit_enforced_and_rolls_at_utc_midnight() {
        let store = ClientKeyStore::in_memory();
        let (public, plaintext) = store.create("limited", vec![], Some(2)).unwrap();
        let id = public["id"].as_str().unwrap().to_string();
        let (verified, _) = store.verify(&plaintext).unwrap();
        assert_eq!(verified, id);
        let day0 = 86_400 * 20_000 + 3_600;
        assert_eq!(store.admit(&id, day0).unwrap().requests_today, 1);
        assert_eq!(store.admit(&id, day0 + 1).unwrap().requests_today, 2);
        match store.admit(&id, day0 + 2) {
            Err(AdmitError::DailyLimit {
                retry_after_secs,
                limit,
            }) => {
                assert_eq!(limit, 2);
                assert_eq!(retry_after_secs, 86_400 - 3_602);
            }
            other => panic!("expected daily limit, got {other:?}"),
        }
        // Next UTC day: budget resets, totals keep counting.
        let next = store.admit(&id, day0 + 86_400).unwrap();
        assert_eq!(next.requests_today, 1);
        let usage = store.usage_public(day0 + 86_400);
        assert_eq!(usage["data"][0]["usage"]["total_requests"], 3);
        assert_eq!(usage["data"][0]["usage"]["remaining_today"], 1);
    }

    #[test]
    fn unlimited_key_and_error_usage() {
        let store = ClientKeyStore::in_memory();
        let (public, _) = store.create("open", vec![], None).unwrap();
        let id = public["id"].as_str().unwrap().to_string();
        for i in 0..50 {
            store.admit(&id, 1_700_000_000 + i).unwrap();
        }
        store.record_outcome(&id, 502, 1_700_000_100);
        store.record_outcome(&id, 200, 1_700_000_101);
        let view = store.get_public(&id, 1_700_000_102).unwrap();
        assert_eq!(view["usage"]["total_requests"], 50);
        assert_eq!(view["usage"]["total_errors"], 1);
        assert_eq!(view["usage"]["remaining_today"], Value::Null);
    }

    #[test]
    fn malformed_or_loose_file_fails_closed() {
        let dir = std::env::temp_dir().join(format!(
            "bridge-client-keys-bad-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("keys.json");
        std::fs::write(&path, "not json").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(ClientKeyStore::load(path.clone()).is_err());
        std::fs::write(&path, "[]").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(ClientKeyStore::load(path).is_err());
        }
    }

    #[test]
    fn scopes_default_and_sanitize() {
        assert_eq!(
            sanitize_scopes(vec!["CHAT".into(), "bogus".into(), "chat".into()]),
            vec!["chat".to_string()]
        );
        assert_eq!(sanitize_scopes(vec![]).len(), 3);
    }
    #[test]
    fn external_cli_changes_are_seen_without_restart() {
        let (path, server) = temp_store();
        assert!(server.is_empty());
        // A second store over the same file = the `keys` CLI process.
        let cli = ClientKeyStore::load(path.clone()).unwrap();
        let (public, plaintext) = cli
            .create("opencode", vec!["models".into()], Some(5))
            .unwrap();
        let id = public["id"].as_str().unwrap().to_string();
        assert_eq!(server.verify(&plaintext).map(|(k, _)| k), Some(id.clone()));
        // Revocation from the CLI bites immediately too.
        cli.update(&id, None, Some(true), None, None).unwrap();
        assert!(server.verify(&plaintext).is_none());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
