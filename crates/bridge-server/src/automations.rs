//! Local recurring automations persisted as a 0600 JSONL file
//! (parity: `automations.py`, with one deliberate hardening).
//!
//! Only the command digest (sha256, 12 hex chars) and byte length are ever
//! persisted or returned — the raw command never touches disk in this
//! crate. TODO(parity): Python stored the raw command (0600) and handed it
//! to the runner; if real command execution is wired here, the runner must
//! resolve the command from a store owned by bridge-core/device, keyed by
//! automation id, instead of re-introducing raw commands into this file.
//! Every execution is audited to an [`EventLog`] with a secret-free payload.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::sanitize::sanitize;
use crate::tools::Hooks;
use crate::workflow::{ensure_parent_0700, set_mode_0600, EventLog};

const MAX_COMMAND_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationError {
    InvalidName,
    InvalidCommand,
    CommandTooLarge,
    InvalidInterval,
    Io,
}

impl std::fmt::Display for AutomationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            AutomationError::InvalidName => "invalid automation name",
            AutomationError::InvalidCommand => "invalid automation command",
            AutomationError::CommandTooLarge => "automation command too large",
            AutomationError::InvalidInterval => "invalid automation interval",
            AutomationError::Io => "automation store io error",
        };
        write!(f, "{msg}")
    }
}
impl std::error::Error for AutomationError {}

/// Secret-free automation view: digest + length, never the raw command.
/// This is also exactly the persisted record shape.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AutomationSummary {
    pub id: String,
    pub name: String,
    pub due_at: Option<f64>,
    pub interval: Option<f64>,
    pub enabled: bool,
    /// Byte length of the command (Python `command_chars` = len(raw bytes)).
    pub command_chars: usize,
    pub command_sha256: String,
}

impl AutomationSummary {
    pub fn to_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or_else(|_| json!({}))
    }
}

pub type AutomationRunner = Arc<dyn Fn(&AutomationSummary) -> Result<(), String> + Send + Sync>;

fn now_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn finite(value: Option<f64>) -> Option<f64> {
    value.filter(|v| v.is_finite())
}

fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_lowercase())
        && chars
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '_' | '.' | '-'))
}

fn digest12(command: &str) -> String {
    let hash = Sha256::digest(command.as_bytes());
    hash.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

pub struct AutomationStore {
    path: PathBuf,
    event_log: Option<Arc<EventLog>>,
    hooks: Option<Hooks>,
    runner: AutomationRunner,
}

impl AutomationStore {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            event_log: None,
            hooks: None,
            runner: Arc::new(|_| Ok(())),
        }
    }

    pub fn with_event_log(mut self, log: Arc<EventLog>) -> Self {
        self.event_log = Some(log);
        self
    }
    pub fn with_hooks(mut self, hooks: Hooks) -> Self {
        self.hooks = Some(hooks);
        self
    }
    pub fn with_runner(mut self, runner: AutomationRunner) -> Self {
        self.runner = runner;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> Vec<AutomationSummary> {
        let content = match std::fs::read_to_string(&self.path) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        content
            .lines()
            .filter_map(|line| serde_json::from_str::<AutomationSummary>(line).ok())
            .collect()
    }

    fn append_record(&self, record: &AutomationSummary) -> Result<(), AutomationError> {
        ensure_parent_0700(&self.path).map_err(|_| AutomationError::Io)?;
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path).map_err(|_| AutomationError::Io)?;
        set_mode_0600(&self.path);
        let line = serde_json::to_string(record).map_err(|_| AutomationError::Io)?;
        file.write_all(line.as_bytes())
            .map_err(|_| AutomationError::Io)?;
        file.write_all(b"\n").map_err(|_| AutomationError::Io)?;
        Ok(())
    }

    /// Atomically rewrite the JSONL file, preserving 0600 permissions.
    fn write_all(&self, records: &[AutomationSummary]) -> Result<(), AutomationError> {
        ensure_parent_0700(&self.path).map_err(|_| AutomationError::Io)?;
        let tmp = self.path.with_extension("jsonl.tmp");
        let tmp = if tmp == self.path {
            self.path.with_file_name(format!(
                "{}.tmp",
                self.path.file_name().unwrap_or_default().to_string_lossy()
            ))
        } else {
            tmp
        };
        {
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp).map_err(|_| AutomationError::Io)?;
            set_mode_0600(&tmp);
            for record in records {
                let line = serde_json::to_string(record).map_err(|_| AutomationError::Io)?;
                file.write_all(line.as_bytes())
                    .map_err(|_| AutomationError::Io)?;
                file.write_all(b"\n").map_err(|_| AutomationError::Io)?;
            }
            file.sync_all().map_err(|_| AutomationError::Io)?;
        }
        std::fs::rename(&tmp, &self.path).map_err(|_| AutomationError::Io)?;
        set_mode_0600(&self.path);
        Ok(())
    }

    fn audit(&self, kind: &str, payload: Value) {
        let log = match &self.event_log {
            Some(log) => log.clone(),
            None => Arc::new(EventLog::new(
                self.path
                    .parent()
                    .map(|p| p.join("events.jsonl"))
                    .unwrap_or_else(|| PathBuf::from("events.jsonl")),
            )),
        };
        let _ = log.append(kind, None, sanitize(&payload));
    }

    /// Store one automation (digest+length only) and return its summary.
    pub fn add(
        &self,
        name: &str,
        command: &str,
        due_at: Option<f64>,
        interval: Option<f64>,
        enabled: bool,
    ) -> Result<AutomationSummary, AutomationError> {
        if !valid_name(name) {
            return Err(AutomationError::InvalidName);
        }
        if command.is_empty() {
            return Err(AutomationError::InvalidCommand);
        }
        if command.len() > MAX_COMMAND_BYTES {
            return Err(AutomationError::CommandTooLarge);
        }
        let every = finite(interval);
        if matches!(every, Some(v) if v < 0.0) {
            return Err(AutomationError::InvalidInterval);
        }
        let existing = self.read();
        let next = existing
            .iter()
            .filter_map(|r| {
                r.id.strip_prefix("auto-")
                    .and_then(|n| n.parse::<u64>().ok())
            })
            .max()
            .unwrap_or(existing.len() as u64)
            + 1;
        let record = AutomationSummary {
            id: format!("auto-{next}"),
            name: name.to_string(),
            due_at: Some(finite(due_at).unwrap_or_else(now_secs)),
            interval: every,
            enabled,
            command_chars: command.len(),
            command_sha256: digest12(command),
        };
        self.append_record(&record)?;
        Ok(record)
    }

    /// Secret-free summaries of every stored automation.
    pub fn list(&self) -> Vec<AutomationSummary> {
        self.read()
    }

    pub fn list_json(&self) -> Value {
        Value::Array(self.list().iter().map(AutomationSummary::to_json).collect())
    }

    /// Run and re-schedule due automations, auditing each execution.
    /// Returns executed summaries with a `status` field (`ok`/`error`).
    pub async fn run_due(&self, now: Option<f64>) -> Vec<Value> {
        let current = finite(now).unwrap_or_else(now_secs);
        let mut records = self.read();
        let mut executed: Vec<Value> = Vec::new();
        for record in records.iter_mut() {
            if !record.enabled {
                continue;
            }
            match finite(record.due_at) {
                Some(due) if due <= current => {}
                _ => continue,
            }
            let summary = json!({"automation_id": record.id, "name": record.name});
            self.audit("automation.started", summary.clone());
            // Never record runner error text: it may carry credentials.
            let status = if (self.runner)(record).is_ok() {
                "ok"
            } else {
                "error"
            };
            let mut completed = summary.clone();
            completed["status"] = json!(status);
            self.audit("automation.completed", completed.clone());
            if let Some(hooks) = &self.hooks {
                hooks.emit("automation.completed", completed).await;
            }
            match finite(record.interval) {
                Some(every) if every > 0.0 => record.due_at = Some(current + every),
                _ => record.enabled = false,
            }
            let mut out = record.to_json();
            out["status"] = json!(status);
            executed.push(out);
        }
        if !executed.is_empty() {
            let _ = self.write_all(&records);
        }
        executed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp_store(name: &str) -> (PathBuf, AutomationStore) {
        let dir = std::env::temp_dir().join(format!(
            "bridge-server-test-{}-auto-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = AutomationStore::new(dir.join("automations.jsonl"));
        (dir, store)
    }

    #[test]
    fn add_list_persist_only_digest_and_len() {
        let (dir, store) = tmp_store("digest");
        let summary = store
            .add(
                "nightly",
                "echo secret-command",
                Some(100.0),
                Some(60.0),
                true,
            )
            .unwrap();
        assert_eq!(summary.id, "auto-1");
        assert_eq!(summary.command_chars, "echo secret-command".len());
        assert_eq!(summary.command_sha256.len(), 12);
        assert_eq!(summary.command_sha256, digest12("echo secret-command"));
        let raw = std::fs::read_to_string(dir.join("automations.jsonl")).unwrap();
        assert!(
            !raw.contains("secret-command"),
            "raw command must never persist"
        );
        assert!(!summary.to_json().to_string().contains("secret"));
        assert_eq!(store.list().len(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("automations.jsonl"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_rejects_bad_input() {
        let (dir, store) = tmp_store("bad");
        for name in ["", "Nightly", "-x", "a b", "1abc"] {
            assert!(
                matches!(
                    store.add(name, "echo", None, None, true),
                    Err(AutomationError::InvalidName)
                ),
                "{name}"
            );
        }
        assert!(matches!(
            store.add("ok", "", None, None, true),
            Err(AutomationError::InvalidCommand)
        ));
        assert!(matches!(
            store.add("ok", &"x".repeat(MAX_COMMAND_BYTES + 1), None, None, true),
            Err(AutomationError::CommandTooLarge)
        ));
        assert!(matches!(
            store.add("ok", "echo", None, Some(-1.0), true),
            Err(AutomationError::InvalidInterval)
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_due_advances_interval_disables_oneshot_and_audits() {
        let (dir, store) = tmp_store("due");
        let log = Arc::new(EventLog::new(dir.join("events.jsonl")));
        let store = store.with_event_log(log.clone());
        store
            .add("recurring", "echo a", Some(100.0), Some(60.0), true)
            .unwrap();
        store
            .add("oneshot", "echo b", Some(100.0), None, true)
            .unwrap();
        store
            .add("future", "echo c", Some(9999.0), None, true)
            .unwrap();
        let executed = store.run_due(Some(100.0)).await;
        assert_eq!(executed.len(), 2);
        assert!(executed.iter().all(|e| e["status"] == "ok"));
        let listed = store.list();
        assert_eq!(listed[0].due_at, Some(160.0));
        assert!(listed[0].enabled);
        assert!(!listed[1].enabled);
        assert!(listed[2].enabled);
        let events = log.replay(None, 0);
        assert_eq!(events.len(), 4);
        assert_eq!(events[0]["kind"], "automation.started");
        assert_eq!(events[1]["kind"], "automation.completed");
        let raw = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(!raw.contains("echo"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
