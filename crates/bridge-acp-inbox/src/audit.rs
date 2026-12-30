//! Append-only audit sink. Events carry ids/kinds only — never payloads,
//! lease tokens, prompts, or any secret. There is deliberately no
//! truncate/delete API: the audit record stays intact.

use serde::Serialize;
use std::fs::OpenOptions;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize)]
pub struct AuditEvent {
    pub ts_unix: u64,
    pub kind: &'static str,
    /// Non-sensitive identifiers only (session/message/agent ids).
    pub subject: String,
    pub detail: String,
}

impl AuditEvent {
    pub fn new(kind: &'static str, subject: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            ts_unix: crate::inbox::now_unix(),
            kind,
            subject: subject.into(),
            detail: detail.into(),
        }
    }
}

pub trait AuditSink: Send + Sync {
    fn record(&self, event: AuditEvent);
}

/// No-op sink (default when the host bridge already audits elsewhere).
pub struct NullAudit;
impl AuditSink for NullAudit {
    fn record(&self, _event: AuditEvent) {}
}

/// In-memory sink, mainly for tests.
#[derive(Default)]
pub struct MemoryAudit {
    pub events: Mutex<Vec<AuditEvent>>,
}
impl AuditSink for MemoryAudit {
    fn record(&self, event: AuditEvent) {
        if let Ok(mut g) = self.events.lock() {
            g.push(event);
        }
    }
}

/// Append-only JSONL file sink. Opens with append+create, never truncates.
pub struct FileAudit {
    path: PathBuf,
    lock: Mutex<()>,
}

impl FileAudit {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }
}

impl AuditSink for FileAudit {
    fn record(&self, event: AuditEvent) {
        let _guard = self.lock.lock();
        if let Some(parent) = self.path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(mut f) = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
        {
            if let Ok(line) = serde_json::to_string(&event) {
                let _ = writeln!(f, "{line}");
                let _ = f.sync_data();
            }
        }
    }
}
