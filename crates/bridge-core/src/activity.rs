//! Dots-style activity timeline + autonomy config for the device bridge.
//!
//! Port of `src/muse_cli_bridge/device/activity.py`. Persisted,
//! content-light state (no tool arguments, no secrets):
//! - `activity.jsonl`: append-only timeline events per task/invoke id, `0600`.
//! - `autonomy.json`: paused / proactive_read_only / local_opt_in /
//!   approval_instructions, operator-controlled, fail-closed defaults
//!   (paused=false, proactive_read_only=true, local_opt_in=true because
//!   installing/running the bridge is the opt-in; it can be revoked).
//!
//! Corrections are timeline events attached to a task id.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

use crate::config::{activity_dir, ensure_private_dir, expanduser};
use crate::errors::BridgeError;

pub const MAX_EVENTS_READ: usize = 500;
pub const MAX_CORRECTION_CHARS: usize = 2000;
pub const MAX_INSTRUCTIONS_CHARS: usize = 4000;

fn truncate_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

fn now_seconds() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Autonomy config with Python's fail-closed defaults.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutonomyConfig {
    pub paused: bool,
    pub proactive_read_only: bool,
    pub local_opt_in: bool,
    pub approval_instructions: String,
}

impl Default for AutonomyConfig {
    fn default() -> Self {
        AutonomyConfig {
            paused: false,
            proactive_read_only: true,
            local_opt_in: true,
            approval_instructions: String::new(),
        }
    }
}

impl AutonomyConfig {
    pub fn to_json(&self) -> Value {
        json!({
            "paused": self.paused,
            "proactive_read_only": self.proactive_read_only,
            "local_opt_in": self.local_opt_in,
            "approval_instructions": self.approval_instructions,
        })
    }
}

/// Partial autonomy update; `None` leaves the field untouched.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AutonomyChanges {
    pub paused: Option<bool>,
    pub proactive_read_only: Option<bool>,
    pub local_opt_in: Option<bool>,
    pub approval_instructions: Option<String>,
}

/// One timeline event. Only ids, kind, command *name*, status and an
/// operator correction text — never argument values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActivityEvent {
    pub ts: f64,
    pub task_id: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

pub struct ActivityStore {
    dir: PathBuf,
    lock: Mutex<()>,
}

impl ActivityStore {
    pub fn new(directory: impl AsRef<Path>) -> Self {
        ActivityStore {
            dir: expanduser(&directory.as_ref().to_string_lossy()),
            lock: Mutex::new(()),
        }
    }

    /// Default store (`MUSE_BRIDGE_ACTIVITY_DIR` or the config dir).
    pub fn default_store() -> Self {
        ActivityStore {
            dir: activity_dir(),
            lock: Mutex::new(()),
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn timeline_path(&self) -> PathBuf {
        self.dir.join("activity.jsonl")
    }

    pub fn autonomy_path(&self) -> PathBuf {
        self.dir.join("autonomy.json")
    }

    // -- timeline ---------------------------------------------------------

    /// Append one event. Best-effort like Python: the timeline must never
    /// break a tool call, so IO failures are swallowed.
    pub fn record(&self, task_id: &str, kind: &str, command: &str, status: &str, text: &str) {
        self.record_timed(task_id, kind, command, status, text, None)
    }

    /// Append one event with invoke duration (audit: id, command name,
    /// status, duration only -- never argument or result values).
    pub fn record_timed(
        &self,
        task_id: &str,
        kind: &str,
        command: &str,
        status: &str,
        text: &str,
        duration_ms: Option<u64>,
    ) {
        let mut event = Map::new();
        event.insert(
            "ts".into(),
            json!((now_seconds() * 1000.0).round() / 1000.0),
        );
        event.insert("task_id".into(), json!(truncate_chars(task_id, 256)));
        event.insert("kind".into(), json!(truncate_chars(kind, 64)));
        if !command.is_empty() {
            event.insert("command".into(), json!(truncate_chars(command, 128)));
        }
        if !status.is_empty() {
            event.insert("status".into(), json!(truncate_chars(status, 64)));
        }
        if let Some(duration_ms) = duration_ms {
            event.insert("duration_ms".into(), json!(duration_ms));
        }
        if !text.is_empty() {
            event.insert(
                "text".into(),
                json!(truncate_chars(text, MAX_CORRECTION_CHARS)),
            );
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let _ = self.append_line(&Value::Object(event));
    }

    fn append_line(&self, event: &Value) -> std::io::Result<()> {
        ensure_private_dir(&self.dir)?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(self.timeline_path())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        }
        writeln!(file, "{}", serde_json::to_string(event).unwrap_or_default())
    }

    /// Last `limit` events (clamped to 1..=500), optionally per task.
    pub fn timeline(&self, task_id: Option<&str>, limit: usize) -> Vec<Value> {
        let limit = limit.clamp(1, MAX_EVENTS_READ);
        let raw = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            match fs::read_to_string(self.timeline_path()) {
                Ok(raw) => raw,
                Err(_) => return Vec::new(),
            }
        };
        let lines: Vec<&str> = raw.lines().collect();
        let start = lines.len().saturating_sub(MAX_EVENTS_READ * 4);
        let mut events: Vec<Value> = Vec::new();
        for line in &lines[start..] {
            let Ok(event) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if !event.is_object() {
                continue;
            }
            if let Some(task_id) = task_id {
                if event.get("task_id").and_then(|v| v.as_str()) != Some(task_id) {
                    continue;
                }
            }
            events.push(event);
        }
        let keep_from = events.len().saturating_sub(limit);
        events.split_off(keep_from)
    }

    /// Attach a correction to a task id on its timeline.
    pub fn correct(&self, task_id: &str, text: &str) -> Result<Value, BridgeError> {
        let text = truncate_chars(text.trim(), MAX_CORRECTION_CHARS);
        if task_id.is_empty() || text.is_empty() {
            return Err(BridgeError::new("invalid_correction").with_code("invalid_correction"));
        }
        self.record(task_id, "correction", "", "", &text);
        Ok(json!({ "task_id": task_id, "correction": text }))
    }

    // -- autonomy config ----------------------------------------------------

    pub fn config(&self) -> AutonomyConfig {
        let mut cfg = AutonomyConfig::default();
        let raw = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            fs::read_to_string(self.autonomy_path()).ok()
        };
        let Some(raw) = raw else { return cfg };
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) else {
            return cfg;
        };
        for (key, slot) in [
            ("paused", &mut cfg.paused),
            ("proactive_read_only", &mut cfg.proactive_read_only),
            ("local_opt_in", &mut cfg.local_opt_in),
        ] {
            if let Some(value) = map.get(key).and_then(|v| v.as_bool()) {
                *slot = value;
            }
        }
        if let Some(text) = map.get("approval_instructions").and_then(|v| v.as_str()) {
            cfg.approval_instructions = truncate_chars(text, MAX_INSTRUCTIONS_CHARS);
        }
        cfg
    }

    /// Apply a partial update and persist atomically at `0600`.
    pub fn update_config(&self, changes: AutonomyChanges) -> Result<AutonomyConfig, BridgeError> {
        let mut cfg = self.config();
        if let Some(value) = changes.paused {
            cfg.paused = value;
        }
        if let Some(value) = changes.proactive_read_only {
            cfg.proactive_read_only = value;
        }
        if let Some(value) = changes.local_opt_in {
            cfg.local_opt_in = value;
        }
        if let Some(text) = changes.approval_instructions {
            cfg.approval_instructions = truncate_chars(&text, MAX_INSTRUCTIONS_CHARS);
        }
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        ensure_private_dir(&self.dir)
            .and_then(|_| {
                let tmp = self.autonomy_path().with_extension("tmp");
                let mut options = fs::OpenOptions::new();
                options.write(true).create(true).truncate(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    options.mode(0o600);
                }
                let mut file = options.open(&tmp)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
                }
                file.write_all(cfg.to_json().to_string().as_bytes())?;
                drop(file);
                fs::rename(&tmp, self.autonomy_path())
            })
            .map_err(|_| BridgeError::new("state_write_failed").with_code("state_write_failed"))?;
        Ok(cfg)
    }
}

impl Default for ActivityStore {
    fn default() -> Self {
        ActivityStore::default_store()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{file_mode, test_support::temp_dir};

    #[test]
    fn timeline_and_correction_persist_at_0600() {
        // Port of test_dots_activity.py::test_timeline_and_correction_persist
        // (store level; dispatch gating belongs to bridge-device).
        let dir = temp_dir("activity");
        let store = ActivityStore::new(dir.join("state"));
        store.record("task-1", "started", "code.list", "", "");
        store.record("task-1", "completed", "code.list", "ok", "");
        store.correct("task-1", "use X not Y").unwrap();
        let kinds: Vec<_> = store
            .timeline(Some("task-1"), 100)
            .iter()
            .map(|e| e["kind"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(kinds, ["started", "completed", "correction"]);
        // Persisted across instances, private perms.
        assert!(!ActivityStore::new(dir.join("state"))
            .timeline(Some("task-1"), 100)
            .is_empty());
        assert_eq!(file_mode(&store.timeline_path()), Some(0o600));
        // No argument values: only the recorded fields exist.
        let first = &store.timeline(Some("task-1"), 100)[0];
        assert!(first.get("args").is_none() && first.get("arguments").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn autonomy_defaults_and_update_round_trip() {
        let dir = temp_dir("activity-config");
        let store = ActivityStore::new(dir.join("state"));
        let cfg = store.config();
        assert!(!cfg.paused && cfg.proactive_read_only && cfg.local_opt_in);
        let cfg = store
            .update_config(AutonomyChanges {
                local_opt_in: Some(false),
                approval_instructions: Some("ask before sending".into()),
                ..Default::default()
            })
            .unwrap();
        assert!(!cfg.local_opt_in);
        assert_eq!(cfg.approval_instructions, "ask before sending");
        assert_eq!(file_mode(&store.autonomy_path()), Some(0o600));
        assert_eq!(ActivityStore::new(dir.join("state")).config(), cfg);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pause_flag_persists_and_correction_validates() {
        let dir = temp_dir("activity-pause");
        let store = ActivityStore::new(dir.join("state"));
        store
            .update_config(AutonomyChanges {
                paused: Some(true),
                ..Default::default()
            })
            .unwrap();
        assert!(store.config().paused);
        store
            .update_config(AutonomyChanges {
                paused: Some(false),
                ..Default::default()
            })
            .unwrap();
        assert!(!store.config().paused);
        assert_eq!(
            store.correct("", "x").unwrap_err().safe_code(),
            "invalid_correction"
        );
        assert!(store.correct("task-1", "  ").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn timeline_limit_is_clamped() {
        let dir = temp_dir("activity-limit");
        let store = ActivityStore::new(dir.join("state"));
        for i in 0..5 {
            store.record("t", &format!("k{i}"), "", "", "");
        }
        assert_eq!(store.timeline(None, 2).len(), 2);
        assert_eq!(store.timeline(None, 0).len(), 1);
        assert_eq!(store.timeline(Some("other"), 100).len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
