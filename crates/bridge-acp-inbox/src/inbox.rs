//! Async agent inbox: delegation between agents with lease + idempotency.
//!
//! Semantics (at-least-once delivery, exactly-once enqueue):
//! - `enqueue` is idempotent on `idempotency_key`: same key + same payload
//!   returns the original message (`deduplicated: true`); same key +
//!   different payload is a hard `IdempotencyConflict`, never an overwrite.
//! - `claim` leases pending messages to one agent for `lease_ttl_secs`.
//!   Only the holder of the lease token may `ack`/`nack`/`extend`.
//! - Expired leases return the message to pending automatically (lazy
//!   sweep on every operation), so a crashed agent never wedges the queue.
//! - `nack` requeues with optional delay; after `max_attempts` claims the
//!   message goes to dead-letter (`Dead`) instead of looping forever.
//! - Persistence is a single JSON file written atomically (tmp + rename +
//!   fsync). A corrupt file is an error, never silently reset — losing
//!   queued delegations quietly would be worse than failing loud.
//!
//! Payloads and lease tokens are never logged and are redacted in `Debug`.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

pub const MAX_PAYLOAD_BYTES: usize = 256 * 1024;
pub const DEFAULT_MAX_ATTEMPTS: u32 = 5;
pub const DEFAULT_LEASE_TTL_SECS: u64 = 120;

pub fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Pending,
    Claimed,
    Done,
    Dead,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub idempotency_key: String,
    pub from_agent: String,
    pub to_agent: String,
    /// Opaque delegation payload (usually JSON text). Never logged.
    pub payload: String,
    pub status: Status,
    pub attempts: u32,
    pub max_attempts: u32,
    pub created_at: u64,
    pub available_at: u64,
    pub claimed_by: Option<String>,
    pub lease_expires_at: Option<u64>,
    /// Lease token; redacted in Debug, only returned to the claimer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_token: Option<String>,
    pub completed_at: Option<u64>,
    pub last_error: Option<String>,
}

impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Message")
            .field("id", &self.id)
            .field("idempotency_key", &self.idempotency_key)
            .field("from_agent", &self.from_agent)
            .field("to_agent", &self.to_agent)
            .field(
                "payload",
                &format_args!("<{} bytes redacted>", self.payload.len()),
            )
            .field("status", &self.status)
            .field("attempts", &self.attempts)
            .field("claimed_by", &self.claimed_by)
            .field(
                "lease_token",
                &self.lease_token.as_ref().map(|_| "<redacted>"),
            )
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub enum InboxError {
    Io(std::io::Error),
    Corrupt(String),
    Invalid(String),
    NotFound(String),
    IdempotencyConflict(String),
    LeaseMismatch(String),
    LeaseExpired(String),
    WrongState(String),
}

impl fmt::Display for InboxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "inbox io: {e}"),
            Self::Corrupt(m) => write!(f, "inbox store corrupt (not reset): {m}"),
            Self::Invalid(m) => write!(f, "invalid: {m}"),
            Self::NotFound(id) => write!(f, "message not found: {id}"),
            Self::IdempotencyConflict(k) => {
                write!(
                    f,
                    "idempotency key already used with different payload: {k}"
                )
            }
            Self::LeaseMismatch(id) => write!(f, "lease token mismatch for {id}"),
            Self::LeaseExpired(id) => write!(f, "lease expired for {id}"),
            Self::WrongState(m) => write!(f, "wrong state: {m}"),
        }
    }
}
impl std::error::Error for InboxError {}
impl From<std::io::Error> for InboxError {
    fn from(e: std::io::Error) -> Self {
        Self::Io(e)
    }
}
pub type Result<T> = std::result::Result<T, InboxError>;

#[derive(Debug, Clone, Serialize)]
pub struct EnqueueOutcome {
    pub message_id: String,
    pub deduplicated: bool,
    pub status: Status,
}

#[derive(Debug, Clone, Serialize)]
pub struct Claim {
    pub message_id: String,
    pub from_agent: String,
    pub payload: String,
    pub attempts: u32,
    pub lease_token: String,
    pub lease_expires_at: u64,
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct Stats {
    pub pending: usize,
    pub claimed: usize,
    pub done: usize,
    pub dead: usize,
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    next_seq: u64,
    messages: BTreeMap<String, Message>,
    /// idempotency_key -> message_id
    by_key: BTreeMap<String, String>,
}

/// File-backed inbox. Safe to share across threads in one process; for
/// multi-process use, serialize through the bridge daemon (single writer)
/// or open one `Inbox` per process and rely on atomic rename — last writer
/// wins, so single-writer is the supported mode.
pub struct Inbox {
    path: PathBuf,
    inner: Mutex<Store>,
    audit: std::sync::Arc<dyn crate::audit::AuditSink>,
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '@'))
}

fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            let _ = f.read_exact(&mut buf);
        }
    }
    if buf.iter().all(|b| *b == 0) {
        // Fallback: time/pid xorshift (lease token, not a credential).
        let mut x = now_unix() ^ (std::process::id() as u64) << 32 ^ 0x9e37_79b9_7f4a_7c15;
        for b in buf.iter_mut() {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *b = x as u8;
        }
    }
    buf.iter().map(|b| format!("{b:02x}")).collect()
}

impl Inbox {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_audit(path, std::sync::Arc::new(crate::audit::NullAudit))
    }

    pub fn open_with_audit(
        path: impl AsRef<Path>,
        audit: std::sync::Arc<dyn crate::audit::AuditSink>,
    ) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        let store = if path.exists() {
            let raw = fs::read_to_string(&path)?;
            if raw.trim().is_empty() {
                Store::default()
            } else {
                serde_json::from_str(&raw)
                    .map_err(|e| InboxError::Corrupt(format!("{}: {e}", path.display())))?
            }
        } else {
            Store::default()
        };
        Ok(Self {
            path,
            inner: Mutex::new(store),
            audit,
        })
    }

    fn persist(&self, store: &Store) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp = self
            .path
            .with_extension(format!("tmp.{}", std::process::id()));
        let raw = serde_json::to_string(store).map_err(|e| InboxError::Corrupt(e.to_string()))?;
        {
            let mut f = fs::File::create(&tmp)?;
            f.write_all(raw.as_bytes())?;
            f.sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        #[cfg(unix)]
        if let Some(parent) = self.path.parent() {
            if let Ok(d) = fs::File::open(parent) {
                let _ = d.sync_all();
            }
        }
        Ok(())
    }

    /// Return expired claims to pending (or dead if attempts exhausted).
    fn sweep(store: &mut Store, now: u64) {
        for m in store.messages.values_mut() {
            if m.status == Status::Claimed && m.lease_expires_at.map(|e| e <= now).unwrap_or(true) {
                m.claimed_by = None;
                m.lease_token = None;
                m.lease_expires_at = None;
                m.status = if m.attempts >= m.max_attempts {
                    Status::Dead
                } else {
                    Status::Pending
                };
                if m.status == Status::Pending {
                    m.available_at = now;
                }
            }
        }
    }

    pub fn enqueue(
        &self,
        idempotency_key: &str,
        from_agent: &str,
        to_agent: &str,
        payload: &str,
    ) -> Result<EnqueueOutcome> {
        self.enqueue_at(
            idempotency_key,
            from_agent,
            to_agent,
            payload,
            None,
            now_unix(),
        )
    }

    pub fn enqueue_at(
        &self,
        idempotency_key: &str,
        from_agent: &str,
        to_agent: &str,
        payload: &str,
        max_attempts: Option<u32>,
        now: u64,
    ) -> Result<EnqueueOutcome> {
        if !valid_name(idempotency_key) || !valid_name(from_agent) || !valid_name(to_agent) {
            return Err(InboxError::Invalid(
                "idempotency_key/from/to must be 1..=128 chars of [A-Za-z0-9._:@-]".into(),
            ));
        }
        if payload.len() > MAX_PAYLOAD_BYTES {
            return Err(InboxError::Invalid(format!(
                "payload {} bytes > cap {MAX_PAYLOAD_BYTES}",
                payload.len()
            )));
        }
        let mut store = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::sweep(&mut store, now);
        if let Some(existing_id) = store.by_key.get(idempotency_key).cloned() {
            let existing = &store.messages[&existing_id];
            if existing.payload == payload
                && existing.from_agent == from_agent
                && existing.to_agent == to_agent
            {
                return Ok(EnqueueOutcome {
                    message_id: existing_id,
                    deduplicated: true,
                    status: existing.status,
                });
            }
            return Err(InboxError::IdempotencyConflict(idempotency_key.to_string()));
        }
        store.next_seq += 1;
        let id = format!("msg-{:06}-{}", store.next_seq, random_hex(4));
        let msg = Message {
            id: id.clone(),
            idempotency_key: idempotency_key.to_string(),
            from_agent: from_agent.to_string(),
            to_agent: to_agent.to_string(),
            payload: payload.to_string(),
            status: Status::Pending,
            attempts: 0,
            max_attempts: max_attempts.unwrap_or(DEFAULT_MAX_ATTEMPTS).max(1),
            created_at: now,
            available_at: now,
            claimed_by: None,
            lease_expires_at: None,
            lease_token: None,
            completed_at: None,
            last_error: None,
        };
        store.by_key.insert(idempotency_key.to_string(), id.clone());
        store.messages.insert(id.clone(), msg);
        self.persist(&store)?;
        self.audit.record(crate::audit::AuditEvent::new(
            "inbox.enqueue",
            id.clone(),
            format!("{from_agent}->{to_agent}"),
        ));
        Ok(EnqueueOutcome {
            message_id: id,
            deduplicated: false,
            status: Status::Pending,
        })
    }

    pub fn claim(&self, agent: &str, lease_ttl_secs: u64, max: usize) -> Result<Vec<Claim>> {
        self.claim_at(agent, lease_ttl_secs, max, now_unix())
    }

    pub fn claim_at(
        &self,
        agent: &str,
        lease_ttl_secs: u64,
        max: usize,
        now: u64,
    ) -> Result<Vec<Claim>> {
        if !valid_name(agent) {
            return Err(InboxError::Invalid("bad agent name".into()));
        }
        let ttl = lease_ttl_secs.clamp(5, 86_400);
        let mut store = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::sweep(&mut store, now);
        let mut claims = Vec::new();
        // BTreeMap iteration = id order = roughly FIFO (seq-prefixed ids).
        for m in store.messages.values_mut() {
            if claims.len() >= max.max(1) {
                break;
            }
            if m.status == Status::Pending && m.to_agent == agent && m.available_at <= now {
                let token = random_hex(16);
                m.status = Status::Claimed;
                m.attempts += 1;
                m.claimed_by = Some(agent.to_string());
                m.lease_expires_at = Some(now + ttl);
                m.lease_token = Some(token.clone());
                claims.push(Claim {
                    message_id: m.id.clone(),
                    from_agent: m.from_agent.clone(),
                    payload: m.payload.clone(),
                    attempts: m.attempts,
                    lease_token: token,
                    lease_expires_at: now + ttl,
                });
            }
        }
        if !claims.is_empty() {
            self.persist(&store)?;
            for c in &claims {
                self.audit.record(crate::audit::AuditEvent::new(
                    "inbox.claim",
                    c.message_id.clone(),
                    format!("agent={agent} attempt={}", c.attempts),
                ));
            }
        }
        Ok(claims)
    }

    fn leased<'a>(
        store: &'a mut Store,
        id: &str,
        token: &str,
        now: u64,
    ) -> Result<&'a mut Message> {
        let m = store
            .messages
            .get_mut(id)
            .ok_or_else(|| InboxError::NotFound(id.to_string()))?;
        if m.status != Status::Claimed {
            return Err(InboxError::WrongState(format!("{id} is {:?}", m.status)));
        }
        if m.lease_expires_at.map(|e| e <= now).unwrap_or(true) {
            return Err(InboxError::LeaseExpired(id.to_string()));
        }
        if m.lease_token.as_deref() != Some(token) {
            return Err(InboxError::LeaseMismatch(id.to_string()));
        }
        Ok(m)
    }

    pub fn ack(&self, id: &str, lease_token: &str) -> Result<()> {
        self.ack_at(id, lease_token, now_unix())
    }

    pub fn ack_at(&self, id: &str, lease_token: &str, now: u64) -> Result<()> {
        let mut store = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        {
            let m = Self::leased(&mut store, id, lease_token, now)?;
            m.status = Status::Done;
            m.completed_at = Some(now);
            m.claimed_by = None;
            m.lease_token = None;
            m.lease_expires_at = None;
        }
        self.persist(&store)?;
        self.audit
            .record(crate::audit::AuditEvent::new("inbox.ack", id, ""));
        Ok(())
    }

    /// Requeue after failure. `delay_secs` backs off redelivery; exhausting
    /// `max_attempts` dead-letters instead.
    pub fn nack(
        &self,
        id: &str,
        lease_token: &str,
        delay_secs: u64,
        error: Option<&str>,
    ) -> Result<Status> {
        self.nack_at(id, lease_token, delay_secs, error, now_unix())
    }

    pub fn nack_at(
        &self,
        id: &str,
        lease_token: &str,
        delay_secs: u64,
        error: Option<&str>,
        now: u64,
    ) -> Result<Status> {
        let mut store = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let status = {
            let m = Self::leased(&mut store, id, lease_token, now)?;
            // Cap stored error text; callers must not put secrets in it.
            m.last_error = error.map(|e| e.chars().take(512).collect());
            m.claimed_by = None;
            m.lease_token = None;
            m.lease_expires_at = None;
            m.status = if m.attempts >= m.max_attempts {
                Status::Dead
            } else {
                Status::Pending
            };
            m.available_at = now + delay_secs.min(86_400);
            m.status
        };
        self.persist(&store)?;
        self.audit.record(crate::audit::AuditEvent::new(
            "inbox.nack",
            id,
            format!("->{status:?}"),
        ));
        Ok(status)
    }

    /// Heartbeat: extend a live lease. Returns the new expiry.
    pub fn extend_lease_at(
        &self,
        id: &str,
        lease_token: &str,
        extra_secs: u64,
        now: u64,
    ) -> Result<u64> {
        let mut store = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let expiry = {
            let m = Self::leased(&mut store, id, lease_token, now)?;
            let e = now + extra_secs.clamp(5, 86_400);
            m.lease_expires_at = Some(e);
            e
        };
        self.persist(&store)?;
        Ok(expiry)
    }

    pub fn get(&self, id: &str) -> Option<Message> {
        let mut store = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::sweep(&mut store, now_unix());
        store.messages.get(id).cloned().map(|mut m| {
            m.lease_token = None; // never hand the token back out
            m
        })
    }

    pub fn list(&self, agent: Option<&str>, status: Option<Status>) -> Vec<Message> {
        let mut store = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::sweep(&mut store, now_unix());
        store
            .messages
            .values()
            .filter(|m| agent.map(|a| m.to_agent == a).unwrap_or(true))
            .filter(|m| status.map(|s| m.status == s).unwrap_or(true))
            .cloned()
            .map(|mut m| {
                m.lease_token = None;
                m
            })
            .collect()
    }

    pub fn stats(&self) -> Stats {
        let mut store = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        Self::sweep(&mut store, now_unix());
        let mut s = Stats::default();
        for m in store.messages.values() {
            match m.status {
                Status::Pending => s.pending += 1,
                Status::Claimed => s.claimed += 1,
                Status::Done => s.done += 1,
                Status::Dead => s.dead += 1,
            }
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_inbox(name: &str) -> (Inbox, PathBuf) {
        let dir =
            std::env::temp_dir().join(format!("bridge-inbox-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("inbox.json");
        (Inbox::open(&path).unwrap(), path)
    }

    #[test]
    fn enqueue_idempotent_and_conflict() {
        let (ib, _) = tmp_inbox("idem");
        let a = ib
            .enqueue_at("k1", "main", "worker", "do x", None, 100)
            .unwrap();
        let b = ib
            .enqueue_at("k1", "main", "worker", "do x", None, 101)
            .unwrap();
        assert_eq!(a.message_id, b.message_id);
        assert!(b.deduplicated);
        assert!(matches!(
            ib.enqueue_at("k1", "main", "worker", "do y", None, 102),
            Err(InboxError::IdempotencyConflict(_))
        ));
        assert_eq!(ib.stats().pending, 1);
    }

    #[test]
    fn claim_ack_and_token_guard() {
        let (ib, _) = tmp_inbox("ack");
        ib.enqueue_at("k1", "main", "worker", "job", None, 100)
            .unwrap();
        assert!(ib.claim_at("other", 60, 1, 100).unwrap().is_empty());
        let claims = ib.claim_at("worker", 60, 1, 100).unwrap();
        assert_eq!(claims.len(), 1);
        assert!(matches!(
            ib.ack_at(&claims[0].message_id, "wrong-token", 101),
            Err(InboxError::LeaseMismatch(_))
        ));
        ib.ack_at(&claims[0].message_id, &claims[0].lease_token, 101)
            .unwrap();
        assert_eq!(ib.stats().done, 1);
        // Done messages are never redelivered.
        assert!(ib.claim_at("worker", 60, 1, 200).unwrap().is_empty());
    }

    #[test]
    fn lease_expiry_redelivers_then_dead_letters() {
        let (ib, _) = tmp_inbox("lease");
        ib.enqueue_at("k1", "main", "worker", "job", Some(2), 100)
            .unwrap();
        let c1 = ib.claim_at("worker", 10, 1, 100).unwrap();
        // Still leased at t=105: nobody else gets it.
        assert!(ib.claim_at("worker", 10, 1, 105).unwrap().is_empty());
        // Expired at t=111: redelivered, attempt 2.
        let c2 = ib.claim_at("worker", 10, 1, 111).unwrap();
        assert_eq!(c2[0].attempts, 2);
        assert_ne!(c1[0].lease_token, c2[0].lease_token);
        // Old token is useless now.
        assert!(ib
            .ack_at(&c1[0].message_id, &c1[0].lease_token, 112)
            .is_err());
        // Second expiry exhausts max_attempts=2 -> dead.
        assert!(ib.claim_at("worker", 10, 1, 200).unwrap().is_empty());
        assert_eq!(ib.stats().dead, 1);
    }

    #[test]
    fn nack_delay_and_extend() {
        let (ib, _) = tmp_inbox("nack");
        ib.enqueue_at("k1", "main", "worker", "job", None, 100)
            .unwrap();
        let c = ib.claim_at("worker", 10, 1, 100).unwrap();
        let exp = ib
            .extend_lease_at(&c[0].message_id, &c[0].lease_token, 100, 105)
            .unwrap();
        assert_eq!(exp, 205);
        let st = ib
            .nack_at(&c[0].message_id, &c[0].lease_token, 50, Some("boom"), 110)
            .unwrap();
        assert_eq!(st, Status::Pending);
        assert!(
            ib.claim_at("worker", 10, 1, 150).unwrap().is_empty(),
            "delayed"
        );
        assert_eq!(ib.claim_at("worker", 10, 1, 161).unwrap().len(), 1);
    }

    #[test]
    fn persistence_and_corrupt_store() {
        let (ib, path) = tmp_inbox("persist");
        let out = ib
            .enqueue_at("k1", "main", "worker", "job", None, 100)
            .unwrap();
        drop(ib);
        let ib2 = Inbox::open(&path).unwrap();
        assert_eq!(ib2.stats().pending, 1);
        // Idempotency survives restart.
        let again = ib2
            .enqueue_at("k1", "main", "worker", "job", None, 200)
            .unwrap();
        assert!(again.deduplicated);
        assert_eq!(again.message_id, out.message_id);
        fs::write(&path, "{not json").unwrap();
        assert!(matches!(Inbox::open(&path), Err(InboxError::Corrupt(_))));
    }

    #[test]
    fn debug_redacts_payload_and_token() {
        let (ib, _) = tmp_inbox("redact");
        ib.enqueue_at("k1", "main", "worker", "SECRET-PAYLOAD", None, 100)
            .unwrap();
        let claims = ib.claim_at("worker", 60, 1, 100).unwrap();
        let msg = ib.get(&claims[0].message_id).unwrap();
        let dbg = format!("{msg:?}");
        assert!(!dbg.contains("SECRET-PAYLOAD"));
        assert!(!dbg.contains(&claims[0].lease_token));
        assert!(msg.lease_token.is_none(), "get() must not leak token");
    }
}
