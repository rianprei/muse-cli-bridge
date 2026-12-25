//! Append-only event log and plan/grill/goal workflow for the pro TUI.
//!
//! Port of `src/muse_cli_bridge/workflow.py`. The log is a JSON-lines file
//! at `~/.config/muse-cli-bridge/events.jsonl` with mode `0600`. Each append
//! re-scans the file under an exclusive `flock` so `seq` is monotonic even
//! across instances and processes; credential-bearing mapping keys are
//! dropped by the shared [`crate::sanitize`] filter. The workflow drives an
//! [`Engine`] through `chat`, collects the streamed chunks and records only
//! secret-free metadata as events. Everything here is offline-safe: callers
//! inject the engine and the log path.

use std::collections::HashMap;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::config::{approval_inbox_path, ensure_private_dir, event_log_path, memory_dir};
use crate::errors::BridgeError;
use crate::models::{ChatRequest, ChunkKind, Engine};
use crate::sanitize::{redact_text, redact_text_with_limit, sanitize};

pub const MAX_PENDING_APPROVALS: usize = 256;
/// A grant is only good for a short window (daemon waits at most 120 s).
pub const APPROVAL_TTL_SECONDS: f64 = 300.0;
/// Default approval posture: queued pending, explicitly granted to run.
pub const APPROVAL_POLICY: &str = "on-request";
/// Upper bound on one serialised event line (and on a payload on its own).
pub const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
/// Fixed, content-free reply used when an engine emits no text at all.
pub const NO_TEXT_REPLY: &str = "[workflow error: no text response]";

const PLAN_SYSTEM: &str = "You are a meticulous planning assistant. Produce a concise, actionable plan with explicit steps and verification criteria. Do not ask questions.";
const GRILL_SYSTEM: &str = "You are a rigorous reviewer. Stress-test the plan for gaps, risky assumptions, missing rollback and unclear success criteria. Be specific.";
const GOAL_SYSTEM: &str = "You turn a short goal title into a concrete, measurable goal statement with a first next action. Keep it brief and do not ask questions.";
const AGENT_SYSTEM: &str = "You are an autonomous background assistant. Carry out the request concisely and report the outcome. Do not ask questions.";

/// An event payload or line exceeded [`MAX_PAYLOAD_BYTES`] (Python
/// `PayloadTooLarge`, a `ValueError`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PayloadTooLarge(pub String);

impl std::fmt::Display for PayloadTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for PayloadTooLarge {}

impl From<PayloadTooLarge> for BridgeError {
    fn from(err: PayloadTooLarge) -> Self {
        BridgeError::new(err.0).with_code("payload_too_large")
    }
}

fn encoded(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

fn system_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

// flock(2) via the C library directly: the workspace has no libc/fs2 dep,
// and cross-process monotonic seq / single-decision approvals need the real
// advisory lock Python uses. Linux/macOS both export it.
#[cfg(unix)]
mod flock {
    use std::os::unix::io::AsRawFd;

    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }

    pub const LOCK_SH: i32 = 1;
    pub const LOCK_EX: i32 = 2;
    pub const LOCK_UN: i32 = 8;

    pub fn lock(file: &std::fs::File, operation: i32) -> std::io::Result<()> {
        let rc = unsafe { flock(file.as_raw_fd(), operation) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    pub fn unlock(file: &std::fs::File) {
        let _ = lock(file, LOCK_UN);
    }
}

fn lock_exclusive(file: &fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        flock::lock(file, flock::LOCK_EX)
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

fn lock_shared(file: &fs::File) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        flock::lock(file, flock::LOCK_SH)
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        Ok(())
    }
}

fn unlock(file: &fs::File) {
    #[cfg(unix)]
    flock::unlock(file);
    #[cfg(not(unix))]
    let _ = file;
}

fn open_private_rw(path: &Path) -> std::io::Result<fs::File> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            ensure_private_dir(parent)?;
        }
    }
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

/// Append-only JSONL event log with cross-writer monotonic sequence numbers.
#[derive(Debug, Clone)]
pub struct EventLog {
    path: PathBuf,
}

impl EventLog {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        EventLog { path: path.into() }
    }

    pub fn default_log() -> Self {
        EventLog::new(event_log_path())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn scan_last_seq(file: &mut fs::File) -> i64 {
        let _ = file.seek(SeekFrom::Start(0));
        let mut raw = String::new();
        let _ = file.read_to_string(&mut raw);
        let mut last: i64 = 0;
        for line in raw.lines() {
            let Ok(item) = serde_json::from_str::<Value>(line) else {
                continue; // a torn/truncated line is not an event
            };
            if let Some(seq) = item.get("seq").and_then(|s| s.as_i64()) {
                last = last.max(seq);
            }
        }
        last
    }

    /// Write one event and return exactly what was written.
    pub fn append(
        &self,
        kind: &str,
        session: Option<&str>,
        payload: Option<&Value>,
    ) -> Result<Value, BridgeError> {
        if kind.len() > MAX_PAYLOAD_BYTES {
            return Err(PayloadTooLarge("event kind too large".into()).into());
        }
        let session = match session {
            Some(session) => {
                if session.len() > MAX_PAYLOAD_BYTES {
                    return Err(PayloadTooLarge("event session too large".into()).into());
                }
                Some(redact_text_with_limit(session, MAX_PAYLOAD_BYTES))
            }
            None => None,
        };
        // Only mapping payloads can be key-filtered; never log an arbitrary
        // scalar/list that might itself be a credential.
        let safe_payload = match payload {
            Some(value @ Value::Object(_)) => sanitize(value),
            _ => Value::Object(Map::new()),
        };
        if encoded(&safe_payload).len() > MAX_PAYLOAD_BYTES {
            return Err(PayloadTooLarge("event payload too large".into()).into());
        }

        let mut file = open_private_rw(&self.path)?;
        // The scan and the write must be one critical section: a cached
        // per-instance seq would collide with another writer/instance.
        lock_exclusive(&file)?;
        let result = (|| -> Result<Value, BridgeError> {
            let seq = Self::scan_last_seq(&mut file) + 1;
            let end = file.seek(SeekFrom::End(0))?;
            if end > 0 {
                file.seek(SeekFrom::End(-1))?;
                let mut last_byte = [0u8; 1];
                file.read_exact(&mut last_byte)?;
                if last_byte[0] != b'\n' {
                    // A crashed writer left a partial line. Terminate it so
                    // the new event stays a separate, replayable line.
                    file.seek(SeekFrom::End(0))?;
                    file.write_all(b"\n")?;
                }
            }
            let mut event = Map::new();
            event.insert("seq".into(), json!(seq));
            event.insert("ts".into(), json!(system_now()));
            event.insert("kind".into(), json!(kind));
            event.insert("payload".into(), safe_payload);
            if let Some(session) = &session {
                event.insert("session".into(), json!(session));
            }
            let event = Value::Object(event);
            let mut line = encoded(&event);
            if line.len() > MAX_PAYLOAD_BYTES {
                return Err(PayloadTooLarge("event too large".into()).into());
            }
            line.push(b'\n');
            file.seek(SeekFrom::End(0))?;
            file.write_all(&line)?;
            file.flush()?;
            file.sync_all()?;
            Ok(event)
        })();
        unlock(&file);
        result
    }

    /// Return events in sequence order, optionally filtered.
    pub fn replay(&self, session: Option<&str>, after_seq: i64) -> Vec<Value> {
        let Ok(raw) = fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        let mut events: Vec<Value> = Vec::new();
        for line in raw.lines() {
            let Ok(item) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(seq) = item.get("seq").and_then(|s| s.as_i64()) else {
                continue;
            };
            if seq <= after_seq {
                continue;
            }
            if let Some(session) = session {
                if item.get("session").and_then(|s| s.as_str()) != Some(session) {
                    continue;
                }
            }
            events.push(item);
        }
        events.sort_by_key(|event| event.get("seq").and_then(|s| s.as_i64()).unwrap_or(0));
        events
    }
}

type ApprovalRecord = HashMap<String, String>;
/// Insertion-ordered approval records (Python dict order drives pruning).
type ApprovalRecords = Vec<(String, ApprovalRecord)>;

fn record_get<'a>(records: &'a ApprovalRecords, id: &str) -> Option<&'a ApprovalRecord> {
    records.iter().find(|(key, _)| key == id).map(|(_, v)| v)
}

fn load_approval_records(raw: &str) -> ApprovalRecords {
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut records: ApprovalRecords = map
        .into_iter()
        .filter_map(|(key, value)| match value {
            Value::Object(fields) => Some((
                key,
                fields
                    .into_iter()
                    .map(|(k, v)| {
                        let text = match v {
                            Value::String(s) => s,
                            other => other.to_string(),
                        };
                        (k, text)
                    })
                    .collect(),
            )),
            _ => None,
        })
        .collect();
    // serde_json's default Map is key-sorted; restore numeric id order so
    // pruning victims and pending lists are deterministic across processes.
    records.sort_by_key(|(key, _)| {
        key.strip_prefix("apr-")
            .and_then(|n| n.parse::<u64>().ok())
            .unwrap_or(u64::MAX)
    });
    records
}

fn prune_approvals(records: &mut ApprovalRecords, protect: Option<&str>) {
    // Bound the inbox without evicting the record just written: keep the
    // last 64 decided records, then cap the total at MAX_PENDING_APPROVALS.
    let decided: Vec<String> = records
        .iter()
        .filter(|(key, value)| {
            Some(key.as_str()) != protect
                && value.get("status").map(|s| s.as_str()) != Some("pending")
        })
        .map(|(key, _)| key.clone())
        .collect();
    if decided.len() > 64 {
        let drop: Vec<&String> = decided[..decided.len() - 64].iter().collect();
        records.retain(|(key, _)| !drop.contains(&key));
    }
    while records.len() > MAX_PENDING_APPROVALS {
        let Some(victim) = records
            .iter()
            .position(|(key, _)| Some(key.as_str()) != protect)
        else {
            break;
        };
        records.remove(victim);
    }
}

fn allocate_id(records: &ApprovalRecords) -> Result<String, BridgeError> {
    // Allocate from the locked inbox, never from a local counter alone: two
    // processes sharing the inbox would collide and overwrite each other.
    // The numeric shape is required by the TUI's `apr-<digits>` validator.
    let next = records
        .iter()
        .filter_map(|(key, _)| key.strip_prefix("apr-")?.parse::<u64>().ok())
        .max()
        .unwrap_or(0)
        + 1;
    if next > 999_999_999_999 {
        return Err(BridgeError::new("approval id space exhausted"));
    }
    Ok(format!("apr-{next}"))
}

struct AgentState {
    session: String,
    status: String,
    reply_chars: Option<usize>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

/// Plan/grill/goal helpers backed by an injected chat engine.
pub struct Workflow<E: Engine> {
    engine: Arc<E>,
    pub log: EventLog,
    workdir: Option<PathBuf>,
    memory_dir: PathBuf,
    approval_path: Option<PathBuf>,
    approvals: Mutex<ApprovalRecords>,
    approval_counter: Mutex<u64>,
    agents: Arc<Mutex<HashMap<String, AgentState>>>,
    agent_counter: Mutex<u64>,
    clock: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl<E: Engine + 'static> Workflow<E> {
    pub fn new(engine: Arc<E>, log: EventLog) -> Self {
        Workflow {
            engine,
            log,
            workdir: None,
            memory_dir: memory_dir(),
            approval_path: None,
            approvals: Mutex::new(Vec::new()),
            approval_counter: Mutex::new(0),
            agents: Arc::new(Mutex::new(HashMap::new())),
            agent_counter: Mutex::new(0),
            clock: Arc::new(system_now),
        }
    }

    pub fn with_workdir(mut self, workdir: Option<PathBuf>) -> Self {
        self.workdir = workdir;
        self
    }

    pub fn with_memory_dir(mut self, memory_dir: PathBuf) -> Self {
        self.memory_dir = memory_dir;
        self
    }

    /// Durable `0600` approval inbox shared with the device CLI. `None`
    /// keeps the historical in-memory-only behaviour.
    pub fn with_approval_path(mut self, approval_path: Option<PathBuf>) -> Self {
        self.approval_path = approval_path;
        self
    }

    /// Injectable clock (expiry tests); production uses wall time.
    pub fn with_clock(mut self, clock: Arc<dyn Fn() -> f64 + Send + Sync>) -> Self {
        self.clock = clock;
        self
    }

    fn now(&self) -> f64 {
        (self.clock)()
    }

    async fn ask(&self, system: &str, user: &str) -> String {
        let mut request = ChatRequest::new(vec![
            json!({"role": "system", "content": system}),
            json!({"role": "user", "content": user}),
        ]);
        request.stream = true;
        request.workspace = self
            .workdir
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned());
        let mut deltas = String::new();
        let mut finals = String::new();
        let mut stream = self.engine.chat(request);
        while let Some(item) = stream.next().await {
            let Ok(chunk) = item else { break };
            match chunk.kind {
                ChunkKind::TextDelta => deltas.push_str(&chunk.text),
                ChunkKind::Final => finals.push_str(&chunk.text),
                _ => {}
            }
        }
        // Noise emits one `final`; streaming engines emit deltas. Prefer
        // deltas when both exist so a final summary is never double-counted.
        let text = if !deltas.is_empty() { deltas } else { finals };
        if text.is_empty() {
            NO_TEXT_REPLY.to_string()
        } else {
            text
        }
    }

    /// Create an actionable plan; emit requested/completed or failed.
    pub async fn plan(&self, prompt: &str) -> Result<String, BridgeError> {
        self.log.append(
            "plan.requested",
            None,
            Some(&json!({"prompt_chars": prompt.chars().count()})),
        )?;
        let reply = self
            .ask(
                PLAN_SYSTEM,
                &format!("Create an actionable plan for:\n\n{prompt}"),
            )
            .await;
        if reply == NO_TEXT_REPLY {
            self.log.append(
                "plan.failed",
                None,
                Some(&json!({"prompt_chars": prompt.chars().count()})),
            )?;
        } else {
            self.log.append(
                "plan.completed",
                None,
                Some(&json!({"reply_chars": reply.chars().count()})),
            )?;
        }
        Ok(reply)
    }

    /// Stress-test a plan; emit requested/completed or failed.
    pub async fn grill(&self, plan_text: &str) -> Result<String, BridgeError> {
        self.log.append(
            "grill.requested",
            None,
            Some(&json!({"plan_chars": plan_text.chars().count()})),
        )?;
        let reply = self
            .ask(
                GRILL_SYSTEM,
                &format!("Stress-test this plan:\n\n{plan_text}"),
            )
            .await;
        if reply == NO_TEXT_REPLY {
            self.log.append(
                "grill.failed",
                None,
                Some(&json!({"plan_chars": plan_text.chars().count()})),
            )?;
        } else {
            self.log.append(
                "grill.completed",
                None,
                Some(&json!({"reply_chars": reply.chars().count()})),
            )?;
        }
        Ok(reply)
    }

    /// Turn a title into a concrete goal; emit requested/completed/failed.
    pub async fn goal(&self, title: &str) -> Result<Value, BridgeError> {
        let reply = self
            .ask(
                GOAL_SYSTEM,
                &format!("Turn this goal title into a goal:\n\n{title}"),
            )
            .await;
        let ok = reply != NO_TEXT_REPLY;
        let event = self.log.append(
            if ok { "goal.completed" } else { "goal.failed" },
            None,
            Some(&json!({
                "title_chars": title.chars().count(),
                "reply_chars": reply.chars().count(),
            })),
        )?;
        Ok(json!({
            "title": title,
            "reply": reply,
            "seq": event.get("seq").cloned().unwrap_or(json!(0)),
            "status": if ok { "ok" } else { "error" },
        }))
    }

    // -- durable inbox (shared with the device CLI) --------------------------

    fn open_approval_file(&self) -> Result<fs::File, BridgeError> {
        let Some(path) = &self.approval_path else {
            return Err(BridgeError::new("no approval path configured"));
        };
        let file = open_private_rw(path)?;
        lock_exclusive(&file)?;
        if file.metadata().map(|m| m.len()).unwrap_or(0) > (MAX_PAYLOAD_BYTES * 4) as u64 {
            unlock(&file);
            return Err(BridgeError::new("approval inbox too large"));
        }
        Ok(file)
    }

    fn read_approval_file(&self) -> ApprovalRecords {
        let Some(path) = &self.approval_path else {
            return Vec::new();
        };
        let Ok(mut file) = fs::File::open(path) else {
            return Vec::new();
        };
        if lock_shared(&file).is_err() {
            return Vec::new();
        }
        let records =
            if file.metadata().map(|m| m.len()).unwrap_or(0) > (MAX_PAYLOAD_BYTES * 4) as u64 {
                Vec::new()
            } else {
                let mut raw = String::new();
                match file.read_to_string(&mut raw) {
                    Ok(_) => load_approval_records(&raw),
                    Err(_) => Vec::new(),
                }
            };
        unlock(&file);
        records
    }

    fn flush_approval_file(
        file: &mut fs::File,
        records: &ApprovalRecords,
    ) -> Result<(), BridgeError> {
        let mut map = Map::new();
        for (key, record) in records {
            let fields: Map<String, Value> = record
                .iter()
                .map(|(k, v)| (k.clone(), Value::String(v.clone())))
                .collect();
            map.insert(key.clone(), Value::Object(fields));
        }
        file.seek(SeekFrom::Start(0))?;
        file.set_len(0)?;
        file.write_all(&encoded(&Value::Object(map)))?;
        file.flush()?;
        file.sync_all()?;
        Ok(())
    }

    fn expires_at(record: &ApprovalRecord) -> f64 {
        record
            .get("expires_at")
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    }

    fn is_expired(&self, record: &ApprovalRecord, now: f64) -> bool {
        // Undated and malformed grants are stale: fail closed.
        let expiry = Self::expires_at(record);
        expiry <= 0.0 || now >= expiry
    }

    /// Apply one decision in place; return (status, expired event, decision event).
    fn decide_record(
        &self,
        record: &mut ApprovalRecord,
        final_status: &str,
        now: f64,
    ) -> (String, bool, bool) {
        if self.is_expired(record, now) {
            if record.get("status").map(|s| s.as_str()) != Some("expired") {
                record.insert("status".into(), "expired".into());
                return ("expired".into(), true, false);
            }
            return ("expired".into(), false, false);
        }
        let existing = record
            .get("status")
            .cloned()
            .unwrap_or_else(|| "pending".into());
        if existing != "pending" {
            // Never flip a decision or audit it twice.
            return (existing, false, false);
        }
        record.insert("status".into(), final_status.into());
        (final_status.into(), false, true)
    }

    // -- approvals -----------------------------------------------------------

    /// Queue a mutating `action` as pending and return its approval id.
    ///
    /// `detail` is the redacted, human-readable description of the exact
    /// action and is deliberately NOT written to the event log; it is exposed
    /// only through [`Workflow::pending_approvals`] and the private `0600`
    /// approval inbox. `fingerprint` binds a grant to this exact request.
    pub fn request_approval(
        &self,
        action: &str,
        detail: &str,
        fingerprint: &str,
    ) -> Result<String, BridgeError> {
        // Leave room for the surrounding event envelope so a request is never
        // written to the inbox without its matching audit entry.
        if action.len() > MAX_PAYLOAD_BYTES / 2 {
            return Err(PayloadTooLarge("approval action too large".into()).into());
        }
        let now = self.now();
        let mut record: ApprovalRecord = HashMap::from([
            ("action".into(), action.to_string()),
            ("detail".into(), redact_text(detail)),
            ("fingerprint".into(), fingerprint.to_string()),
            ("status".into(), "pending".into()),
            ("created_at".into(), now.to_string()),
            (
                "expires_at".into(),
                (now + APPROVAL_TTL_SECONDS).to_string(),
            ),
        ]);
        let approval_id = if self.approval_path.is_none() {
            let mut counter = self
                .approval_counter
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            *counter += 1;
            let approval_id = format!("apr-{}", *counter);
            record.insert("id".into(), approval_id.clone());
            self.approvals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((approval_id.clone(), record));
            approval_id
        } else {
            let mut file = self.open_approval_file()?;
            let result = (|| -> Result<String, BridgeError> {
                let mut raw = String::new();
                file.seek(SeekFrom::Start(0))?;
                file.read_to_string(&mut raw)?;
                let mut current = load_approval_records(&raw);
                let approval_id = allocate_id(&current)?;
                record.insert("id".into(), approval_id.clone());
                current.push((approval_id.clone(), record.clone()));
                prune_approvals(&mut current, Some(&approval_id));
                Self::flush_approval_file(&mut file, &current)?;
                Ok(approval_id)
            })();
            unlock(&file);
            let approval_id = result?;
            self.approvals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((approval_id.clone(), record));
            approval_id
        };
        self.log.append(
            "approval.requested",
            None,
            Some(&json!({"approval_id": approval_id, "action": action})),
        )?;
        Ok(approval_id)
    }

    /// Pending requests as `approval_id` / `action` / `detail` (full redacted
    /// detail, never a bare action name). Expired requests are omitted.
    pub fn pending_approvals(&self) -> Vec<Value> {
        let records = if self.approval_path.is_some() {
            self.read_approval_file()
        } else {
            self.approvals
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone()
        };
        let now = self.now();
        records
            .iter()
            .filter(|(_, record)| {
                record.get("status").map(|s| s.as_str()) == Some("pending")
                    && !self.is_expired(record, now)
            })
            .map(|(approval_id, record)| {
                json!({
                    "approval_id": approval_id,
                    "action": record.get("action").cloned().unwrap_or_default(),
                    "detail": redact_text(record.get("detail").map(|s| s.as_str()).unwrap_or("")),
                })
            })
            .collect()
    }

    fn approval_record(&self, approval_id: &str) -> Option<ApprovalRecord> {
        if self.approval_path.is_some() {
            if let Some(record) = record_get(&self.read_approval_file(), approval_id) {
                return Some(record.clone());
            }
        }
        record_get(
            &self.approvals.lock().unwrap_or_else(|e| e.into_inner()),
            approval_id,
        )
        .cloned()
    }

    /// An approval's state (optionally checking the bound action).
    pub fn approval_status(&self, approval_id: &str, action: Option<&str>) -> String {
        let Some(record) = self.approval_record(approval_id) else {
            return "unknown".into();
        };
        if let Some(action) = action {
            if record.get("action").map(|s| s.as_str()) != Some(action) {
                return "mismatch".into();
            }
        }
        if self.is_expired(&record, self.now()) {
            return "expired".into();
        }
        record
            .get("status")
            .cloned()
            .unwrap_or_else(|| "pending".into())
    }

    /// The request digest bound to a live approval (empty if stale).
    pub fn approval_fingerprint(&self, approval_id: &str) -> String {
        match self.approval_record(approval_id) {
            Some(record) if !self.is_expired(&record, self.now()) => {
                record.get("fingerprint").cloned().unwrap_or_default()
            }
            _ => String::new(),
        }
    }

    /// Transition a pending approval once, under an inter-process lock.
    /// (Python `approve` is async only for its in-memory lock; the durable
    /// path is synchronous flock work, so this is a plain fn.)
    pub fn approve(&self, approval_id: &str, decision: &str) -> Result<Value, BridgeError> {
        let final_status = match decision.trim().to_lowercase().as_str() {
            "approve" | "approved" | "allow" | "yes" => "approved",
            "deny" | "denied" | "reject" | "rejected" | "no" => "denied",
            _ => return Err(BridgeError::new("invalid decision")),
        };
        let now = self.now();
        let mut action = String::new();
        let mut status = "unknown".to_string();
        let mut expired_event = false;
        let mut decided_event = false;

        if self.approval_path.is_none() {
            let mut approvals = self.approvals.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((_, record)) = approvals.iter_mut().find(|(key, _)| key == approval_id) {
                action = record.get("action").cloned().unwrap_or_default();
                let (s, e, d) = self.decide_record(record, final_status, now);
                status = s;
                expired_event = e;
                decided_event = d;
            }
        } else {
            // Read, check and write in ONE flock section: two processes
            // deciding the same id cannot both win or double-audit.
            let mut file = self.open_approval_file()?;
            let result = (|| -> Result<Option<ApprovalRecord>, BridgeError> {
                let mut raw = String::new();
                file.seek(SeekFrom::Start(0))?;
                file.read_to_string(&mut raw)?;
                let mut current = load_approval_records(&raw);
                let mut updated = None;
                if let Some((_, record)) = current.iter_mut().find(|(key, _)| key == approval_id) {
                    action = record.get("action").cloned().unwrap_or_default();
                    let (s, e, d) = self.decide_record(record, final_status, now);
                    status = s;
                    expired_event = e;
                    decided_event = d;
                    updated = Some(record.clone());
                }
                if expired_event || decided_event {
                    prune_approvals(&mut current, Some(approval_id));
                    Self::flush_approval_file(&mut file, &current)?;
                }
                Ok(updated)
            })();
            unlock(&file);
            if let Some(record) = result? {
                let mut approvals = self.approvals.lock().unwrap_or_else(|e| e.into_inner());
                approvals.retain(|(key, _)| key != approval_id);
                approvals.push((approval_id.to_string(), record));
            }
        }

        if expired_event {
            self.log.append(
                "approval.expired",
                None,
                Some(&json!({"approval_id": approval_id, "action": action})),
            )?;
        }
        if decided_event {
            self.log.append(
                &format!("approval.{final_status}"),
                None,
                Some(&json!({"approval_id": approval_id, "action": action})),
            )?;
        }
        Ok(json!({
            "approval_id": approval_id,
            "action": action,
            "status": status,
        }))
    }

    // -- background agents ---------------------------------------------------

    /// Start a background chat agent and return its id. Needs a tokio runtime.
    pub fn background(&self, session: &str, prompt: &str) -> Result<String, BridgeError> {
        let agent_id = {
            let mut counter = self.agent_counter.lock().unwrap_or_else(|e| e.into_inner());
            *counter += 1;
            format!("agent-{}", *counter)
        };
        self.agents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                agent_id.clone(),
                AgentState {
                    session: session.to_string(),
                    status: "running".into(),
                    reply_chars: None,
                    handle: None,
                },
            );
        let engine = Arc::clone(&self.engine);
        let agents = Arc::clone(&self.agents);
        let log = self.log.clone();
        let workdir = self.workdir.clone();
        let task_agent_id = agent_id.clone();
        let task_session = session.to_string();
        let task_prompt = prompt.to_string();
        let handle = tokio::spawn(async move {
            let mut request = ChatRequest::new(vec![
                json!({"role": "system", "content": AGENT_SYSTEM}),
                json!({"role": "user", "content": task_prompt}),
            ]);
            request.workspace = workdir.map(|p| p.to_string_lossy().into_owned());
            let mut deltas = String::new();
            let mut finals = String::new();
            let mut failed = false;
            let mut stream = engine.chat(request);
            while let Some(item) = stream.next().await {
                match item {
                    Ok(chunk) => match chunk.kind {
                        ChunkKind::TextDelta => deltas.push_str(&chunk.text),
                        ChunkKind::Final => finals.push_str(&chunk.text),
                        _ => {}
                    },
                    Err(_) => {
                        failed = true;
                        break;
                    }
                }
            }
            let reply = if !deltas.is_empty() { deltas } else { finals };
            let reply = if reply.is_empty() {
                NO_TEXT_REPLY.to_string()
            } else {
                reply
            };
            // Never record exception text: it may carry credentials.
            let (status, kind) = if failed {
                ("failed", "agent.failed")
            } else {
                ("completed", "agent.completed")
            };
            if let Some(state) = agents
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get_mut(&task_agent_id)
            {
                state.status = status.into();
                state.reply_chars = Some(reply.chars().count());
            }
            let payload = if failed {
                json!({"agent_id": task_agent_id})
            } else {
                json!({
                    "agent_id": task_agent_id,
                    "session": task_session,
                    "reply_chars": reply.chars().count(),
                })
            };
            let _ = log.append(kind, None, Some(&payload));
        });
        if let Some(state) = self
            .agents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_mut(&agent_id)
        {
            state.handle = Some(handle);
        }
        self.log.append(
            "agent.started",
            None,
            Some(&json!({"agent_id": agent_id, "session": session})),
        )?;
        Ok(agent_id)
    }

    /// Secret-free status snapshot for a background agent.
    pub fn agent_status(&self, agent_id: &str) -> Value {
        match self
            .agents
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(agent_id)
        {
            Some(state) => json!({
                "agent_id": agent_id,
                "session": state.session,
                "status": state.status,
            }),
            None => json!({"agent_id": agent_id, "status": "unknown"}),
        }
    }

    /// Cancel a running agent; false for unknown/finished agents.
    pub async fn cancel_agent(&self, agent_id: &str) -> bool {
        let handle = {
            let mut agents = self.agents.lock().unwrap_or_else(|e| e.into_inner());
            match agents.get_mut(agent_id) {
                Some(state) => match state.handle.take() {
                    Some(handle) if !handle.is_finished() => {
                        state.status = "cancelled".into();
                        Some(handle)
                    }
                    other => {
                        state.handle = other;
                        None
                    }
                },
                None => None,
            }
        };
        match handle {
            Some(handle) => {
                handle.abort();
                let _ = handle.await;
                let _ = self.log.append(
                    "agent.cancelled",
                    None,
                    Some(&json!({"agent_id": agent_id})),
                );
                true
            }
            None => false,
        }
    }

    // -- memory --------------------------------------------------------------

    fn memory_path(&self, session: &str) -> PathBuf {
        // Hash the session so a hostile id can never escape the memory dir.
        let digest = Sha256::digest(session.as_bytes());
        let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
        self.memory_dir.join(format!("{hex}.jsonl"))
    }

    /// Append one private text to a session's `0600` memory file.
    pub fn remember(&self, session: &str, text: &str) -> Result<(), BridgeError> {
        ensure_private_dir(&self.memory_dir)?;
        let path = self.memory_path(session);
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        writeln!(file, "{}", json!({"text": text}))?;
        self.log.append(
            "memory.remembered",
            None,
            Some(&json!({"chars": text.chars().count()})),
        )?;
        Ok(())
    }

    /// A session's remembered texts joined by newlines.
    pub fn recall(&self, session: &str) -> String {
        let Ok(raw) = fs::read_to_string(self.memory_path(session)) else {
            return String::new();
        };
        raw.lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter_map(|item| {
                item.get("text")
                    .and_then(|t| t.as_str())
                    .map(|t| t.to_string())
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    // -- worktrees -----------------------------------------------------------

    /// Create a git worktree inside the workdir and return its path.
    pub fn worktree(&self, name: &str) -> Result<PathBuf, BridgeError> {
        // Names are used verbatim as a path component and branch suffix.
        let valid = !name.is_empty()
            && name
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_alphanumeric())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
        if !valid {
            return Err(BridgeError::new("invalid worktree name"));
        }
        let Some(workdir) = &self.workdir else {
            return Err(BridgeError::new("no workdir configured"));
        };
        let target = workdir.join(".worktrees").join(name);
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(workdir)
            .args(["worktree", "add"])
            .arg(&target)
            .arg("-b")
            .arg(format!("muse-{name}"))
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match status {
            Ok(status) if status.success() => {}
            _ => return Err(BridgeError::new("could not create worktree")),
        }
        self.log
            .append("worktree.created", None, Some(&json!({"name": name})))?;
        Ok(target)
    }

    /// Secret-free summary derived from the event log.
    pub fn status(&self) -> Value {
        let events = self.log.replay(None, 0);
        json!({
            "events": events.len(),
            "last_seq": events.last().and_then(|e| e.get("seq").cloned()).unwrap_or(json!(0)),
            "workdir": self.workdir.as_ref().map(|p| p.to_string_lossy().into_owned()),
        })
    }
}

/// Default durable approval inbox path (Python `DEFAULT_APPROVAL_PATH`).
pub fn default_approval_path() -> PathBuf {
    approval_inbox_path()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{file_mode, test_support::temp_dir};
    use crate::models::{Chunk, Health};
    use async_trait::async_trait;

    struct PlainEngine;

    #[async_trait]
    impl Engine for PlainEngine {
        fn name(&self) -> &str {
            "plain"
        }
        async fn health(&self) -> Health {
            Health::ok()
        }
        fn chat(&self, _req: ChatRequest) -> crate::models::ChunkStream {
            Box::pin(futures::stream::iter(vec![Ok(Chunk::final_text("done"))]))
        }
    }

    fn workflow(dir: &Path, durable: bool) -> Workflow<PlainEngine> {
        let wf = Workflow::new(
            Arc::new(PlainEngine),
            EventLog::new(dir.join("events.jsonl")),
        )
        .with_memory_dir(dir.join("memory"));
        if durable {
            wf.with_approval_path(Some(dir.join("approvals.json")))
        } else {
            wf
        }
    }

    #[test]
    fn event_log_seq_replay_and_sanitize() {
        let dir = temp_dir("wf-log");
        let log = EventLog::new(dir.join("events.jsonl"));
        let first = log
            .append(
                "probe",
                Some("s1"),
                Some(&json!({"ok": true, "token": "drop"})),
            )
            .unwrap();
        assert_eq!(first["seq"], json!(1));
        assert_eq!(first["payload"], json!({"ok": true}));
        log.append("probe", Some("s2"), None).unwrap();
        assert_eq!(log.replay(None, 0).len(), 2);
        assert_eq!(log.replay(Some("s1"), 0).len(), 1);
        assert_eq!(log.replay(None, 1).len(), 1);
        assert_eq!(file_mode(&dir.join("events.jsonl")), Some(0o600));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn torn_tail_is_quarantined_and_new_event_stays_replayable() {
        let dir = temp_dir("wf-torn");
        let path = dir.join("events.jsonl");
        std::fs::write(
            &path,
            "{\"seq\": 1, \"kind\": \"a\", \"payload\": {}}\n{\"seq\": 2, \"ki",
        )
        .unwrap();
        let log = EventLog::new(&path);
        let event = log.append("probe", None, None).unwrap();
        assert_eq!(event["seq"], json!(2));
        let kinds: Vec<_> = log
            .replay(None, 0)
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["a", "probe"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_inputs_are_rejected_before_writing() {
        // Port of test_oversized_inputs_are_rejected_before_writing.
        let dir = temp_dir("wf-oversized");
        let log_path = dir.join("events.jsonl");
        let log = EventLog::new(&log_path);
        let blob = "x".repeat(MAX_PAYLOAD_BYTES + 1);
        assert!(log
            .append("probe", None, Some(&json!({"blob": blob})))
            .is_err());
        assert!(log.append(&blob, None, None).is_err());
        assert!(log.append("probe", Some(&blob), None).is_err());
        assert!(!log_path.exists());
        let wf = workflow(&dir, true);
        assert!(wf.request_approval(&blob, "detail", "").is_err());
        assert!(!dir.join("approvals.json").exists());
        assert!(wf.log.replay(None, 0).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn oversized_approval_inbox_fails_closed() {
        let dir = temp_dir("wf-inbox-big");
        let path = dir.join("approvals.json");
        std::fs::write(&path, "x".repeat(MAX_PAYLOAD_BYTES * 4 + 1)).unwrap();
        let wf = workflow(&dir, true);
        assert!(wf.request_approval("action", "detail", "").is_err());
        assert!(wf.pending_approvals().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn grant_expires_and_cannot_be_replayed() {
        // Port of test_grant_expires_and_cannot_be_replayed (both modes).
        for durable in [false, true] {
            let dir = temp_dir("wf-expire");
            let clock = Arc::new(Mutex::new(1_000_000.0_f64));
            let clock_fn = {
                let clock = Arc::clone(&clock);
                Arc::new(move || *clock.lock().unwrap()) as Arc<dyn Fn() -> f64 + Send + Sync>
            };
            let wf = workflow(&dir, durable).with_clock(clock_fn);
            let id = wf
                .request_approval("device.code.write", "write a.txt", "digest-abc")
                .unwrap();
            assert_eq!(wf.approval_status(&id, None), "pending");
            assert_eq!(wf.approval_fingerprint(&id), "digest-abc");
            let result = wf.approve(&id, "yes").unwrap();
            assert_eq!(result["status"], json!("approved"));
            // Replay: a second decision never flips the first.
            let result = wf.approve(&id, "no").unwrap();
            assert_eq!(result["status"], json!("approved"));
            // After TTL the grant stops authorising.
            *clock.lock().unwrap() += APPROVAL_TTL_SECONDS + 1.0;
            assert_eq!(wf.approval_status(&id, None), "expired");
            assert_eq!(wf.approval_fingerprint(&id), "");
            assert!(wf.pending_approvals().is_empty());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn shared_inbox_decides_once_and_allocates_unique_ids() {
        let dir = temp_dir("wf-shared");
        let a = workflow(&dir, true);
        let b = workflow(&dir, true);
        let id_a = a
            .request_approval("device.code.write", "write a.txt", "")
            .unwrap();
        let id_b = b
            .request_approval("device.code.write", "write b.txt", "")
            .unwrap();
        assert_ne!(id_a, id_b);
        assert_eq!(b.pending_approvals().len(), 2);
        assert_eq!(
            b.approve(&id_a, "yes").unwrap()["status"],
            json!("approved")
        );
        assert_eq!(a.approve(&id_a, "no").unwrap()["status"], json!("approved"));
        assert_eq!(a.approval_status("apr-999", None), "unknown");
        assert_eq!(a.approval_status(&id_b, Some("device.shell")), "mismatch");
        assert!(a.approve(&id_b, "maybe").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn no_secret_echo_in_log_or_approval_inbox() {
        let dir = temp_dir("wf-secret");
        let wf = workflow(&dir, true);
        let id = wf
            .request_approval(
                "device.system.run",
                "curl -H 'Authorization: Bearer abcdef1234567890'",
                "",
            )
            .unwrap();
        let pending = wf.pending_approvals();
        assert_eq!(pending[0]["approval_id"], json!(id));
        assert!(!pending[0]["detail"]
            .as_str()
            .unwrap()
            .contains("abcdef1234567890"));
        let log_raw = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(!log_raw.contains("abcdef1234567890"));
        assert!(!log_raw.contains("curl"));
        let inbox_raw = std::fs::read_to_string(dir.join("approvals.json")).unwrap();
        assert!(!inbox_raw.contains("abcdef1234567890"));
        assert_eq!(file_mode(&dir.join("approvals.json")), Some(0o600));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn plan_grill_goal_and_memory_round_trip() {
        let dir = temp_dir("wf-plan");
        let wf = workflow(&dir, false);
        assert_eq!(wf.plan("ship it").await.unwrap(), "done");
        assert_eq!(wf.grill("the plan").await.unwrap(), "done");
        let goal = wf.goal("ship").await.unwrap();
        assert_eq!(goal["status"], json!("ok"));
        assert_eq!(goal["reply"], json!("done"));
        wf.remember("../escape", "first").unwrap();
        wf.remember("../escape", "second").unwrap();
        assert_eq!(wf.recall("../escape"), "first\nsecond");
        assert_eq!(wf.recall("unknown"), "");
        let status = wf.status();
        assert!(status["events"].as_u64().unwrap() >= 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn background_agent_completes() {
        let dir = temp_dir("wf-agent");
        let wf = workflow(&dir, false);
        let agent_id = wf.background("s1", "do it").unwrap();
        for _ in 0..100 {
            if wf.agent_status(&agent_id)["status"] == json!("completed") {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(wf.agent_status(&agent_id)["status"], json!("completed"));
        assert!(!wf.cancel_agent(&agent_id).await);
        assert_eq!(wf.agent_status("agent-99")["status"], json!("unknown"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktree_name_is_validated() {
        let dir = temp_dir("wf-worktree");
        let wf = workflow(&dir, false);
        assert!(wf.worktree("../escape").is_err());
        assert!(wf.worktree("").is_err());
        assert!(wf.worktree("ok-name").is_err()); // no workdir configured
        let _ = std::fs::remove_dir_all(&dir);
    }
}
