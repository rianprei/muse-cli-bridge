//! Local recurring automations persisted as a 0600 JSONL file
//! (parity: `automations.py` + `cli.py automation list/add/run`).
//!
//! The persisted record is the Python shape
//! `{id, name, command, due_at, interval, enabled}`: the raw command
//! lives only in this 0600 store (parent dir 0700) and in the job
//! handed to the runner. Summaries, `add`/`list`/`run_due` results,
//! audit events, hook payloads and errors never carry the command —
//! only its sha256 digest (12 hex chars) and byte length, plus fixed
//! error strings. Legacy digest-only records written by the earlier
//! Rust store still list (digest/length preserved) but cannot execute:
//! they report `status: "error"` when due.
//!
//! Execution is real by default: due commands run via `/bin/sh -c`
//! with stdin/stdout/stderr discarded and a bounded timeout (the
//! whole process group is killed on expiry). A caller may inject a
//! runner instead — Python's seam; Python's *default* runner was a
//! no-op, but the Rust CLI `automation run` must actually run.
//!
//! Concurrency: `add` and the claim phase of `run_due` hold an
//! in-process mutex plus an exclusive `flock` on a sidecar
//! `<store>.lock` file (0600; a sidecar because `run_due` rewrites
//! the store by rename, which would orphan a lock on the store
//! itself). `run_due` claims due records first — rescheduling
//! (`due_at = now + interval`) or disabling one-shots — and persists
//! that under the lock *before* executing, so concurrent or nested
//! `run` invocations cannot execute the same firing twice
//! (at-most-once per firing; Python executed first and rescheduled
//! after, i.e. at-least-once across a crash). The final state after a
//! completed run matches Python either way, including on failure:
//! a failed firing still reschedules/disables. If the claim cannot
//! be persisted, nothing executes.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::sanitize::sanitize;
use crate::tools::Hooks;
use crate::workflow::{ensure_parent_0700, set_mode_0600, EventLog};

const MAX_COMMAND_BYTES: usize = 8192;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Default bound on one shell execution.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutomationError {
    InvalidName,
    InvalidCommand,
    CommandTooLarge,
    InvalidInterval,
    /// The command ran (or was attempted) and failed / timed out /
    /// could not be spawned. Fixed text: never child output.
    ExecutionFailed,
    Io,
}

impl std::fmt::Display for AutomationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = match self {
            AutomationError::InvalidName => "invalid automation name",
            AutomationError::InvalidCommand => "invalid automation command",
            AutomationError::CommandTooLarge => "automation command too large",
            AutomationError::InvalidInterval => "invalid automation interval",
            AutomationError::ExecutionFailed => "automation execution failed",
            AutomationError::Io => "automation store io error",
        };
        write!(f, "{msg}")
    }
}
impl std::error::Error for AutomationError {}

/// Secret-free automation view: digest + length, never the raw command.
/// This is the `add`/`list`/`run_due` result shape (Python `_summary`).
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

/// One due firing handed to the runner. This is the only place the raw
/// command leaves the store; `Debug` redacts it so a stray log line
/// cannot leak it.
pub struct AutomationJob {
    pub id: String,
    pub name: String,
    pub command: String,
}

impl std::fmt::Debug for AutomationJob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AutomationJob")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("command_chars", &self.command.len())
            .finish()
    }
}

/// Injected execution seam (Python `runner(record)`). Errors are the
/// fixed [`AutomationError`] set — never free-form text that could
/// carry credentials into results or audit events.
pub type AutomationRunner =
    Arc<dyn Fn(&AutomationJob) -> Result<(), AutomationError> + Send + Sync>;

#[derive(Clone)]
enum RunnerKind {
    Shell,
    Custom(AutomationRunner),
}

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

/// Persisted record: exactly the Python shape, plus the legacy
/// digest-only fields (read-compat; dropped once a command exists).
#[derive(Debug, Clone, Serialize, Deserialize)]
struct AutomationRecord {
    id: String,
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    #[serde(default, deserialize_with = "de_finite")]
    due_at: Option<f64>,
    #[serde(default, deserialize_with = "de_finite")]
    interval: Option<f64>,
    #[serde(default = "default_true")]
    enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    command_sha256: Option<String>,
}

fn default_true() -> bool {
    true
}

/// Python `_finite_number`: non-numbers, bools, nan/inf become `None`
/// instead of dropping the whole record.
fn de_finite<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value.as_f64().filter(|v| v.is_finite()))
}

impl AutomationRecord {
    fn summary(&self) -> AutomationSummary {
        let (command_chars, command_sha256) = match &self.command {
            Some(command) => (command.len(), digest12(command)),
            None => (
                self.command_chars.unwrap_or(0),
                self.command_sha256.clone().unwrap_or_else(|| digest12("")),
            ),
        };
        AutomationSummary {
            id: self.id.clone(),
            name: self.name.clone(),
            due_at: self.due_at,
            interval: self.interval,
            enabled: self.enabled,
            command_chars,
            command_sha256,
        }
    }

    fn is_due(&self, now: f64) -> bool {
        self.enabled && matches!(finite(self.due_at), Some(due) if due <= now)
    }

    /// Python reschedule: `interval > 0` advances from *now*,
    /// anything else (missing/zero/negative) disables the record.
    fn reschedule(&mut self, now: f64) {
        match finite(self.interval) {
            Some(every) if every > 0.0 => self.due_at = Some(now + every),
            _ => self.enabled = false,
        }
    }
}

#[cfg(unix)]
mod sys {
    use std::os::unix::io::AsRawFd;

    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
        fn kill(pid: i32, signal: i32) -> i32;
    }

    const LOCK_EX: i32 = 2;
    const SIGKILL: i32 = 9;

    pub fn lock_exclusive(file: &std::fs::File) -> std::io::Result<()> {
        // SAFETY: fd is owned by `file` for the duration of the call;
        // flock(2) with a valid fd and operation has no other effects.
        let rc = unsafe { flock(file.as_raw_fd(), LOCK_EX) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }

    pub fn kill_process_group(pid: u32) {
        // SAFETY: negative pid targets the child's process group
        // (created via `process_group(0)`); SIGKILL is a valid signal.
        unsafe {
            kill(-(pid as i32), SIGKILL);
        }
    }
}

/// Held for the duration of a read-modify-write; dropping the file
/// closes the fd and releases the flock.
struct StoreLock {
    #[allow(dead_code)]
    file: std::fs::File,
}

fn kill_child(child: &mut Child) {
    #[cfg(unix)]
    sys::kill_process_group(child.id());
    let _ = child.kill();
    let _ = child.wait();
}

/// Shell used for automation commands: `/bin/sh` on Unix, the Android
/// system shell on Termux (there is no `/bin/sh` there).
fn shell_path() -> &'static str {
    if cfg!(target_os = "android") {
        "/system/bin/sh"
    } else {
        "/bin/sh"
    }
}

/// Real execution: shell -c <command>, all stdio discarded so
/// child output (which may echo secrets) reaches neither results nor
/// logs. Success is exit status 0 within `timeout`.
fn run_shell(command: &str, timeout: Duration) -> Result<(), AutomationError> {
    let mut cmd = Command::new(shell_path());
    cmd.arg("-c")
        .arg(command)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = cmd.spawn().map_err(|_| AutomationError::ExecutionFailed)?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Ok(())
                } else {
                    Err(AutomationError::ExecutionFailed)
                };
            }
            Ok(None) => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    kill_child(&mut child);
                    return Err(AutomationError::ExecutionFailed);
                }
                std::thread::sleep(POLL_INTERVAL.min(remaining));
            }
            Err(_) => {
                kill_child(&mut child);
                return Err(AutomationError::ExecutionFailed);
            }
        }
    }
}

pub struct AutomationStore {
    path: PathBuf,
    event_log: Option<Arc<EventLog>>,
    hooks: Option<Hooks>,
    runner: RunnerKind,
    timeout: Duration,
    lock: Mutex<()>,
}

impl AutomationStore {
    /// Store at `path` with real shell execution ([`DEFAULT_TIMEOUT`]).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            event_log: None,
            hooks: None,
            runner: RunnerKind::Shell,
            timeout: DEFAULT_TIMEOUT,
            lock: Mutex::new(()),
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
    /// Inject a runner instead of the default shell execution.
    pub fn with_runner(mut self, runner: AutomationRunner) -> Self {
        self.runner = RunnerKind::Custom(runner);
        self
    }
    /// Bound on one default shell execution (injected runners are
    /// synchronous and cannot be interrupted, so it does not apply).
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock_path(&self) -> PathBuf {
        let mut raw = self.path.as_os_str().to_owned();
        raw.push(".lock");
        PathBuf::from(raw)
    }

    /// Cross-process exclusive lock on the sidecar file (0600).
    /// Callers also hold `self.lock` (same acquisition order).
    fn acquire_lock(&self) -> Result<StoreLock, AutomationError> {
        ensure_parent_0700(&self.path).map_err(|_| AutomationError::Io)?;
        let lock_path = self.lock_path();
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&lock_path).map_err(|_| AutomationError::Io)?;
        set_mode_0600(&lock_path);
        #[cfg(unix)]
        sys::lock_exclusive(&file).map_err(|_| AutomationError::Io)?;
        Ok(StoreLock { file })
    }

    fn read_records(&self) -> Vec<AutomationRecord> {
        let content = match std::fs::read_to_string(&self.path) {
            Ok(c) => c,
            Err(_) => return Vec::new(),
        };
        content
            .lines()
            .filter_map(|line| serde_json::from_str::<AutomationRecord>(line).ok())
            .collect()
    }

    fn open_private(path: &Path, append: bool) -> Result<std::fs::File, AutomationError> {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true);
        if append {
            options.append(true);
        } else {
            options.truncate(true);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(path).map_err(|_| AutomationError::Io)?;
        set_mode_0600(path);
        Ok(file)
    }

    /// Append one record; caller holds the lock. Single write of the
    /// whole line so a concurrent `list` never sees a partial record.
    fn append_record(&self, record: &AutomationRecord) -> Result<(), AutomationError> {
        let mut line = serde_json::to_string(record).map_err(|_| AutomationError::Io)?;
        line.push('\n');
        let mut file = Self::open_private(&self.path, true)?;
        file.write_all(line.as_bytes())
            .map_err(|_| AutomationError::Io)?;
        file.sync_all().map_err(|_| AutomationError::Io)?;
        Ok(())
    }

    /// Atomically rewrite the JSONL file, preserving 0600 permissions.
    /// Caller holds the lock.
    fn write_all(&self, records: &[AutomationRecord]) -> Result<(), AutomationError> {
        let file_name = self
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "automations.jsonl".to_string());
        let tmp = self.path.with_file_name(format!("{file_name}.tmp"));
        {
            let mut file = Self::open_private(&tmp, false)?;
            for record in records {
                let mut line = serde_json::to_string(record).map_err(|_| AutomationError::Io)?;
                line.push('\n');
                file.write_all(line.as_bytes())
                    .map_err(|_| AutomationError::Io)?;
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

    /// Execute on a blocking thread: shell waits and injected runners
    /// are synchronous and must not stall the async runtime.
    async fn execute(&self, job: AutomationJob) -> Result<(), AutomationError> {
        let runner = self.runner.clone();
        let timeout = self.timeout;
        tokio::task::spawn_blocking(move || match &runner {
            RunnerKind::Shell => run_shell(&job.command, timeout),
            RunnerKind::Custom(runner) => runner(&job),
        })
        .await
        .unwrap_or(Err(AutomationError::ExecutionFailed))
    }

    /// Store one automation (raw command in the 0600 store only) and
    /// return its secret-free summary. Validation and defaults match
    /// Python `add`: non-finite `due_at` means now, non-finite
    /// `interval` means one-shot, negative interval is rejected.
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
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let _store_lock = self.acquire_lock()?;
        let existing = self.read_records();
        let max_id = existing
            .iter()
            .filter_map(|r| r.id.strip_prefix("auto-")?.parse::<u64>().ok())
            .max()
            .unwrap_or(0);
        let next = max_id.max(existing.len() as u64) + 1;
        let record = AutomationRecord {
            id: format!("auto-{next}"),
            name: name.to_string(),
            command: Some(command.to_string()),
            due_at: Some(finite(due_at).unwrap_or_else(now_secs)),
            interval: every,
            enabled,
            command_chars: None,
            command_sha256: None,
        };
        self.append_record(&record)?;
        Ok(record.summary())
    }

    /// Secret-free summaries of every stored automation. Lock-free:
    /// rewrites are atomic renames and appends are single writes, so a
    /// concurrent reader sees a complete old or new store.
    pub fn list(&self) -> Vec<AutomationSummary> {
        self.read_records().iter().map(|r| r.summary()).collect()
    }

    pub fn list_json(&self) -> Value {
        Value::Array(self.list().iter().map(AutomationSummary::to_json).collect())
    }

    /// Claim, execute and audit due automations. Returns the executed
    /// summaries (post-reschedule, as in Python) with a `status`
    /// field (`ok`/`error`); the command and any child output never
    /// appear. Not-due and disabled records are untouched.
    pub async fn run_due(&self, now: Option<f64>) -> Vec<Value> {
        let current = finite(now).unwrap_or_else(now_secs);

        // Claim phase (locked, no await): reschedule/disable every due
        // record and persist before any execution, so a concurrent or
        // nested run cannot fire the same automation twice. If the
        // claim cannot be persisted, execute nothing.
        let claimed: Vec<AutomationRecord> = {
            let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            let _store_lock = match self.acquire_lock() {
                Ok(lock) => lock,
                Err(_) => return Vec::new(),
            };
            let mut records = self.read_records();
            let mut claimed = Vec::new();
            for record in records.iter_mut() {
                if record.is_due(current) {
                    record.reschedule(current);
                    claimed.push(record.clone());
                }
            }
            if claimed.is_empty() {
                return Vec::new();
            }
            if self.write_all(&records).is_err() {
                return Vec::new();
            }
            claimed
        };

        let mut executed: Vec<Value> = Vec::new();
        for record in &claimed {
            let summary = json!({"automation_id": record.id, "name": record.name});
            self.audit("automation.started", summary.clone());
            // Legacy digest-only records have no command to execute.
            let status = match &record.command {
                Some(command) => {
                    let job = AutomationJob {
                        id: record.id.clone(),
                        name: record.name.clone(),
                        command: command.clone(),
                    };
                    if self.execute(job).await.is_ok() {
                        "ok"
                    } else {
                        "error"
                    }
                }
                None => "error",
            };
            let mut completed = summary;
            completed["status"] = json!(status);
            self.audit("automation.completed", completed.clone());
            if let Some(hooks) = &self.hooks {
                hooks.emit("automation.completed", completed).await;
            }
            let mut out = record.summary().to_json();
            out["status"] = json!(status);
            executed.push(out);
        }
        executed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::HookPhase;

    fn tmp_store(name: &str) -> (PathBuf, AutomationStore) {
        let dir = std::env::temp_dir().join(format!(
            "bridge-server-test-{}-auto-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let store = AutomationStore::new(dir.join("automations.jsonl"));
        (dir, store)
    }

    fn marker_lines(marker: &Path) -> usize {
        std::fs::read_to_string(marker)
            .map(|c| c.lines().count())
            .unwrap_or(0)
    }

    fn append_cmd(marker: &Path) -> String {
        format!("printf 'x\\n' >> {}", marker.display())
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn add_list_store_command_0600_but_summaries_secret_free() {
        let (dir, store) = tmp_store("digest");
        let summary = store
            .add(
                "nightly",
                "echo hello --api-key=SECRET_A",
                Some(100.0),
                Some(60.0),
                true,
            )
            .unwrap();
        assert_eq!(summary.id, "auto-1");
        assert_eq!(summary.command_chars, "echo hello --api-key=SECRET_A".len());
        assert_eq!(summary.command_sha256.len(), 12);
        assert_eq!(
            summary.command_sha256,
            digest12("echo hello --api-key=SECRET_A")
        );
        // Raw command persists only in the 0600 store (Python shape),
        // never in summaries/listings.
        let raw = std::fs::read_to_string(dir.join("automations.jsonl")).unwrap();
        let stored: Value = serde_json::from_str(raw.trim()).unwrap();
        assert_eq!(stored["command"], "echo hello --api-key=SECRET_A");
        assert!(!summary.to_json().to_string().contains("SECRET_A"));
        assert!(!store.list_json().to_string().contains("SECRET_A"));
        assert_eq!(store.list(), vec![summary]);
        // A fresh store sees the same summaries (JSONL persistence).
        let fresh = AutomationStore::new(dir.join("automations.jsonl"));
        assert_eq!(fresh.list(), store.list());
        #[cfg(unix)]
        {
            assert_eq!(mode(&dir.join("automations.jsonl")), 0o600);
            assert_eq!(mode(&dir), 0o700);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn add_rejects_bad_input() {
        let (dir, store) = tmp_store("bad");
        for name in ["", "Nightly", "-x", "a b", "1abc", "../escape"] {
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
        assert!(store.list().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_due_executes_for_real_and_reschedules() {
        let (dir, store) = tmp_store("due");
        let log = Arc::new(EventLog::new(dir.join("events.jsonl")));
        let store = store.with_event_log(log.clone());
        let marker = dir.join("marker.txt");
        store
            .add(
                "recurring",
                &append_cmd(&marker),
                Some(100.0),
                Some(60.0),
                true,
            )
            .unwrap();
        store
            .add("oneshot", &append_cmd(&marker), Some(100.0), None, true)
            .unwrap();
        store
            .add("future", &append_cmd(&marker), Some(9999.0), None, true)
            .unwrap();
        store
            .add("disabled", &append_cmd(&marker), Some(100.0), None, false)
            .unwrap();

        let executed = store.run_due(Some(100.0)).await;
        assert_eq!(executed.len(), 2);
        assert!(executed.iter().all(|e| e["status"] == "ok"));
        // Both due commands really ran; future/disabled did not.
        assert_eq!(marker_lines(&marker), 2);
        // Results carry no command text.
        assert!(!serde_json::to_string(&executed).unwrap().contains("printf"));
        let listed = store.list();
        assert_eq!(listed[0].due_at, Some(160.0)); // now + interval
        assert!(listed[0].enabled);
        assert!(!listed[1].enabled); // one-shot disabled
        assert!(listed[2].enabled);
        assert_eq!(listed[2].due_at, Some(9999.0));
        assert!(!listed[3].enabled);
        // Executed summaries are post-reschedule, as in Python.
        assert_eq!(executed[0]["due_at"], 160.0);
        assert_eq!(executed[1]["enabled"], false);

        // Immediate re-run at the same instant fires nothing again.
        assert!(store.run_due(Some(100.0)).await.is_empty());
        assert_eq!(marker_lines(&marker), 2);
        // Recurring fires again once its new due time arrives.
        assert_eq!(store.run_due(Some(160.0)).await.len(), 1);
        assert_eq!(marker_lines(&marker), 3);

        let events = log.replay(None, 0);
        assert_eq!(events.len(), 6);
        assert_eq!(events[0]["kind"], "automation.started");
        assert_eq!(events[1]["kind"], "automation.completed");
        let raw = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(!raw.contains("printf"));
        #[cfg(unix)]
        assert_eq!(mode(&dir.join("automations.jsonl")), 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn python_shaped_record_lists_and_executes() {
        let (dir, store) = tmp_store("python");
        std::fs::create_dir_all(&dir).unwrap();
        let marker = dir.join("marker.txt");
        // Exactly what automations.py `_append` writes.
        let line = json!({
            "id": "auto-7", "name": "periodic",
            "command": append_cmd(&marker),
            "due_at": 10.0, "interval": 5.0, "enabled": true,
        });
        std::fs::write(dir.join("automations.jsonl"), format!("{line}\n")).unwrap();
        let listed = store.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].command_sha256, digest12(&append_cmd(&marker)));
        let executed = store.run_due(Some(12.0)).await;
        assert_eq!(executed.len(), 1);
        assert_eq!(executed[0]["status"], "ok");
        assert_eq!(executed[0]["due_at"], 17.0);
        assert_eq!(marker_lines(&marker), 1);
        // Next id continues past the Python-written record.
        let added = store.add("next", "true", None, None, true).unwrap();
        assert_eq!(added.id, "auto-8");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn failure_still_reschedules_and_leaks_nothing() {
        let (dir, store) = tmp_store("failure");
        let log = Arc::new(EventLog::new(dir.join("events.jsonl")));
        let store = store.with_event_log(log);
        store
            .add(
                "deploy",
                "echo SECRET_RUN >&2; echo SECRET_RUN; exit 3",
                Some(100.0),
                Some(60.0),
                true,
            )
            .unwrap();
        let executed = store.run_due(Some(100.0)).await;
        assert_eq!(executed.len(), 1);
        assert_eq!(executed[0]["status"], "error");
        assert!(!serde_json::to_string(&executed)
            .unwrap()
            .contains("SECRET_RUN"));
        let listed = store.list();
        assert_eq!(listed[0].due_at, Some(160.0));
        assert!(listed[0].enabled);
        let raw = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        assert!(!raw.contains("SECRET_RUN"));
        assert!(raw.contains("\"status\":\"error\"") || raw.contains("error"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn timeout_kills_command_and_reports_error() {
        let (dir, store) = tmp_store("timeout");
        let store = store.with_timeout(Duration::from_millis(100));
        store
            .add("slow", "sleep 5", Some(100.0), None, true)
            .unwrap();
        let started = Instant::now();
        let executed = store.run_due(Some(100.0)).await;
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(executed[0]["status"], "error");
        assert!(!store.list()[0].enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn legacy_digest_record_lists_but_cannot_execute() {
        let (dir, store) = tmp_store("legacy");
        std::fs::create_dir_all(&dir).unwrap();
        let line = json!({
            "id": "auto-1", "name": "old", "due_at": 100.0,
            "interval": null, "enabled": true,
            "command_chars": 9, "command_sha256": "0123456789ab",
        });
        std::fs::write(dir.join("automations.jsonl"), format!("{line}\n")).unwrap();
        let listed = store.list();
        assert_eq!(listed[0].command_chars, 9);
        assert_eq!(listed[0].command_sha256, "0123456789ab");
        let executed = store.run_due(Some(100.0)).await;
        assert_eq!(executed[0]["status"], "error");
        assert!(!store.list()[0].enabled);
        assert_eq!(store.list()[0].command_sha256, "0123456789ab");
        #[cfg(unix)]
        assert_eq!(mode(&dir.join("automations.jsonl")), 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn injected_runner_receives_command_and_error_is_fixed() {
        let (dir, store) = tmp_store("runner");
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen2 = seen.clone();
        let store = store.with_runner(Arc::new(move |job: &AutomationJob| {
            seen2.lock().unwrap().push(job.command.clone());
            Err(AutomationError::ExecutionFailed)
        }));
        store
            .add("task", "run --token=SECRET_X", Some(1.0), Some(0.0), true)
            .unwrap();
        store
            .add("later", "never", Some(9999.0), None, true)
            .unwrap();
        let executed = store.run_due(Some(2.0)).await;
        assert_eq!(executed.len(), 1);
        assert_eq!(executed[0]["status"], "error");
        assert_eq!(*seen.lock().unwrap(), vec!["run --token=SECRET_X"]);
        assert!(!serde_json::to_string(&executed)
            .unwrap()
            .contains("SECRET_X"));
        // interval 0 is a one-shot: disabled after the attempt.
        assert!(!store.list()[0].enabled);
        assert_eq!(
            AutomationError::ExecutionFailed.to_string(),
            "automation execution failed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn run_due_fires_completed_hook_secret_free() {
        let (dir, store) = tmp_store("hooks");
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen2 = seen.clone();
        let mut hooks = Hooks::from_yaml_str("on_event: [audit]\n");
        hooks.register_sync(HookPhase::OnEvent, "audit", move |ctx| {
            seen2.lock().unwrap().push(format!(
                "{}:{}",
                ctx.kind.clone().unwrap_or_default(),
                ctx.payload
            ));
            Ok(())
        });
        let store = store.with_hooks(hooks);
        store
            .add("task", "true # SECRET_H", Some(1.0), None, true)
            .unwrap();
        assert_eq!(store.run_due(Some(2.0)).await.len(), 1);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert!(seen[0].starts_with("automation.completed:"));
        assert!(!seen[0].contains("SECRET_H"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_adds_get_unique_ids_across_instances() {
        let (dir, _store) = tmp_store("addlock");
        let path = dir.join("automations.jsonl");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let path = path.clone();
                std::thread::spawn(move || {
                    // Separate instance per thread: the flock, not just
                    // the in-process mutex, must serialise id allocation.
                    AutomationStore::new(path)
                        .add(&format!("job{i}"), "true", None, None, true)
                        .unwrap()
                        .id
                })
            })
            .collect();
        let mut ids: Vec<String> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 8);
        assert_eq!(AutomationStore::new(&path).list().len(), 8);
        #[cfg(unix)]
        assert_eq!(mode(&dir.join("automations.jsonl.lock")), 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_run_due_fires_each_automation_once() {
        let (dir, store) = tmp_store("runlock");
        let marker = dir.join("marker.txt");
        store
            .add(
                "recurring",
                &append_cmd(&marker),
                Some(100.0),
                Some(60.0),
                true,
            )
            .unwrap();
        // Two instances (as two CLI processes would be), same store.
        let a = Arc::new(store);
        let b = Arc::new(AutomationStore::new(dir.join("automations.jsonl")));
        let (ra, rb) = tokio::join!(
            tokio::spawn(async move { a.run_due(Some(100.0)).await }),
            tokio::spawn(async move { b.run_due(Some(100.0)).await }),
        );
        let total = ra.unwrap().len() + rb.unwrap().len();
        assert_eq!(total, 1);
        assert_eq!(marker_lines(&marker), 1);
        let listed = AutomationStore::new(dir.join("automations.jsonl")).list();
        assert_eq!(listed[0].due_at, Some(160.0));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
