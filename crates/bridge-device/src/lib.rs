//! Device tool surface: the 39 `link.invoke` commands with the same
//! approval, path-safety, cap and audit rules as the Python daemon.
//! No argument or result value is ever logged.

mod files;
pub mod framing;
mod shells;
mod system;

pub use framing::{autostart_unit, dedupe_key, DeviceLock, Frame, FrameDecoder};

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bridge_core::{redact_text, ActivityStore, ApprovalMode};
use serde_json::{json, Map, Value};
use tokio::process::{Child, ChildStdin};

pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_WRITE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 256 * 1024;
pub const MAX_CODE_READ_LINES: usize = 10_000;
pub const MAX_CODE_READ_BYTES: usize = 240 * 1024;
pub const OUTPUT_HEAD_BYTES: usize = 100 * 1024;
pub const OUTPUT_TAIL_BYTES: usize = 100 * 1024;
pub const MAX_SHELLS: usize = 16;
pub const SHELL_OUTPUT_CAP: usize = 4 * 1024 * 1024;
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

pub const COMMAND_NAMES: [&str; 39] = [
    "activity.config",
    "activity.correct",
    "activity.list",
    "activity.pause",
    "activity.resume",
    "bridge.health",
    "code.copy",
    "code.delete",
    "code.edit",
    "code.list",
    "code.mkdir",
    "code.read",
    "code.rename",
    "code.search",
    "code.write",
    "device.batch",
    "device.batch_write",
    "file.info",
    "file.read_base64",
    "file.search",
    "file.sha256",
    "file.write_base64",
    "git.branch",
    "git.diff",
    "git.log",
    "git.status",
    "net.check",
    "pkg.info",
    "process.kill",
    "process.list",
    "screen.capture",
    "shell.kill",
    "shell.list",
    "shell.output",
    "shell.pause",
    "shell.resume",
    "shell.write",
    "system.info",
    "system.run",
];
pub fn command_names() -> &'static [&'static str] {
    &COMMAND_NAMES
}

pub(crate) const MUTATING: [&str; 17] = [
    "code.write",
    "code.edit",
    "code.delete",
    "code.rename",
    "code.mkdir",
    "code.copy",
    "file.write_base64",
    "system.run",
    "shell.write",
    "shell.pause",
    "shell.resume",
    "activity.resume",
    "activity.config",
    "activity.correct",
    "process.kill",
    "device.batch_write",
    "screen.capture",
];
pub(crate) const TRUSTED_FILE_TOOLS: [&str; 7] = [
    "code.write",
    "code.edit",
    "code.delete",
    "code.rename",
    "code.mkdir",
    "code.copy",
    "file.write_base64",
];
pub(crate) const BATCH_READ_ONLY: [&str; 16] = [
    "code.read",
    "code.list",
    "code.search",
    "file.info",
    "file.sha256",
    "file.search",
    "file.read_base64",
    "git.status",
    "git.diff",
    "git.log",
    "git.branch",
    "bridge.health",
    "system.info",
    "shell.list",
    "shell.output",
    "activity.list",
];

#[derive(Debug, Clone)]
pub struct ToolError(pub &'static str);
impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for ToolError {}
pub(crate) type TResult<T> = Result<T, ToolError>;
pub(crate) fn err<T>(code: &'static str) -> TResult<T> {
    Err(ToolError(code))
}

pub type Approver = Arc<dyn Fn(&str, &str) -> bool + Send + Sync>;

pub(crate) struct ShellState {
    pub id: String,
    pub command: String,
    pub cwd: PathBuf,
    pub pid: Option<u32>,
    pub child: Option<Child>,
    pub stdin: Option<ChildStdin>,
    pub pty_writer: Option<Box<dyn Write + Send>>,
    pub output: Arc<Mutex<Vec<u8>>>,
    pub paused: bool,
    pub exit_code: Option<i32>,
}

type ReadCache = HashMap<PathBuf, (i64, u64, Vec<u8>)>;

pub struct DeviceTools {
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) approval_mode: ApprovalMode,
    pub(crate) approver: Option<Approver>,
    pub(crate) activity: ActivityStore,
    pub(crate) shells: Mutex<HashMap<String, ShellState>>,
    pub(crate) next_shell: AtomicU64,
    pub(crate) started: Instant,
    pub(crate) paused: AtomicBool,
    pub(crate) cache: Mutex<ReadCache>,
    pub(crate) cache_hits: AtomicU64,
    pub(crate) cache_misses: AtomicU64,
}

impl DeviceTools {
    pub fn new(roots: Vec<PathBuf>, approval_mode: ApprovalMode) -> Self {
        Self::with_activity(roots, approval_mode, ActivityStore::default_store())
    }
    pub fn with_activity(
        roots: Vec<PathBuf>,
        approval_mode: ApprovalMode,
        activity: ActivityStore,
    ) -> Self {
        let roots: Vec<PathBuf> = roots
            .into_iter()
            .filter_map(|r| r.canonicalize().ok())
            .collect();
        let roots = if roots.is_empty() {
            vec![std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))]
        } else {
            roots
        };
        Self {
            roots,
            approval_mode,
            approver: None,
            activity,
            shells: Mutex::new(HashMap::new()),
            next_shell: AtomicU64::new(1),
            started: Instant::now(),
            paused: AtomicBool::new(false),
            cache: Mutex::new(HashMap::new()),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
        }
    }
    pub fn set_approver(&mut self, approver: Approver) {
        self.approver = Some(approver);
    }
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }
    pub fn approval_mode(&self) -> ApprovalMode {
        self.approval_mode
    }

    pub(crate) fn protected_paths() -> Vec<PathBuf> {
        let cfg = dirs::home_dir().unwrap_or_default().join(".config");
        [
            "muse-cli-bridge/approval.json",
            "muse-cli-bridge/workspaces.json",
            "muse-cli-bridge/device.json",
            "muse-cli-bridge/autonomy.json",
            "muse-cli-bridge/activity.jsonl",
            "muse-cli/cookies.txt",
            "muse/auth.json",
        ]
        .iter()
        .map(|p| cfg.join(p))
        .collect()
    }

    pub(crate) fn resolve(&self, raw: &str) -> TResult<PathBuf> {
        if raw.is_empty() || raw.len() > 4096 || raw.chars().any(|c| (c as u32) < 32) {
            return err("invalid_path");
        }
        let expanded = match raw.strip_prefix("~/") {
            Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
            None => PathBuf::from(raw),
        };
        let candidate = if expanded.is_absolute() {
            expanded
        } else {
            self.roots[0].join(expanded)
        };
        let mut existing = candidate;
        let mut suffix: Vec<std::ffi::OsString> = Vec::new();
        loop {
            if existing.exists() {
                break;
            }
            match existing.file_name() {
                Some(name) => {
                    suffix.push(name.to_os_string());
                    existing.pop();
                }
                None => return err("invalid_path"),
            }
        }
        let mut resolved = existing
            .canonicalize()
            .map_err(|_| ToolError("invalid_path"))?;
        for part in suffix.iter().rev() {
            if part == ".." {
                return err("path_outside_workspace");
            }
            resolved.push(part);
        }
        let mut norm = PathBuf::new();
        for comp in resolved.components() {
            match comp {
                Component::ParentDir => {
                    norm.pop();
                }
                Component::CurDir => {}
                c => norm.push(c.as_os_str()),
            }
        }
        if self.roots.iter().any(|r| norm == *r || norm.starts_with(r)) {
            Ok(norm)
        } else {
            err("path_outside_workspace")
        }
    }

    pub(crate) fn resolve_write(&self, raw: &str) -> TResult<PathBuf> {
        // Check the named path itself before canonicalization erases a
        // final-component symlink (writes must refuse it, not follow it).
        let named = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            self.roots[0].join(raw)
        };
        if let Ok(md) = fs::symlink_metadata(&named) {
            if md.file_type().is_symlink() {
                return err("unsafe_file");
            }
        }
        let path = self.resolve(raw)?;
        if Self::protected_paths().contains(&path) {
            return err("protected_config");
        }
        if let Ok(md) = fs::symlink_metadata(&path) {
            if md.file_type().is_symlink() || !md.is_file() || md.nlink() > 1 {
                return err("unsafe_file");
            }
        }
        Ok(path)
    }

    fn approval_verdict(&self, name: &str, params: &Map<String, Value>) -> Option<&'static str> {
        if !MUTATING.contains(&name) {
            return None;
        }
        if name == "activity.config"
            && !params.contains_key("proactive_read_only")
            && !params.contains_key("local_opt_in")
            && !params.contains_key("approval_instructions")
        {
            return None;
        }
        if name == "system.run" {
            if let Some(cmd) = params.get("command").and_then(|v| v.as_str()) {
                if self.safe_command(cmd, params).is_some() {
                    return None;
                }
            }
        }
        match self.approval_mode {
            ApprovalMode::Auto => None,
            ApprovalMode::Trusted if TRUSTED_FILE_TOOLS.contains(&name) => None,
            _ => match &self.approver {
                Some(ask) => {
                    let detail = redact_text(&format!(
                        "{name}: {}",
                        params.keys().cloned().collect::<Vec<_>>().join(",")
                    ));
                    if ask(name, &detail) {
                        None
                    } else {
                        Some("approval_denied")
                    }
                }
                None => Some("approval_required"),
            },
        }
    }

    pub async fn dispatch(&self, name: &str, params: Value) -> Value {
        let params = match params {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        if !COMMAND_NAMES.contains(&name) {
            return json!({"ok": false, "error": "unknown_command"});
        }
        if params.keys().any(|k| {
            [
                "approval_id",
                "approval_fingerprint",
                "_approval",
                "_approval_id",
            ]
            .contains(&k.as_str())
        }) {
            return json!({"ok": false, "error": "invalid_params"});
        }
        if self.paused.load(Ordering::SeqCst)
            && MUTATING.contains(&name)
            && name != "activity.resume"
        {
            self.activity.record("", "invoke", name, "paused", "");
            return json!({"ok": false, "error": "paused"});
        }
        if let Some(code) = self.approval_verdict(name, &params) {
            self.activity.record("", "invoke", name, code, "");
            return json!({"ok": false, "error": code});
        }
        match self.handle(name, &params).await {
            Ok(payload) => {
                self.activity.record("", "invoke", name, "ok", "");
                json!({"ok": true, "payload": payload})
            }
            Err(e) => {
                self.activity.record("", "invoke", name, e.0, "");
                json!({"ok": false, "error": e.0})
            }
        }
    }

    pub(crate) async fn handle(&self, name: &str, p: &Map<String, Value>) -> TResult<Value> {
        match name {
            "code.read" => self.code_read(p),
            "code.write" => self.code_write(p),
            "code.edit" => self.code_edit(p),
            "code.list" => self.code_list(p),
            "code.delete" => self.code_delete(p),
            "code.rename" => self.code_rename(p),
            "code.mkdir" => self.code_mkdir(p),
            "code.copy" => self.code_copy(p),
            "code.search" => self.code_search(p, false),
            "file.search" => self.code_search(p, true),
            "file.info" => self.file_info(p),
            "file.read_base64" => self.file_read_base64(p),
            "file.write_base64" => self.file_write_base64(p),
            "file.sha256" => self.file_sha256(p),
            "git.status" => self.git_cmd(p, &["status", "--short"]).await,
            "git.diff" => self.git_cmd(p, &["diff", "--stat"]).await,
            "git.log" => self.git_log(p).await,
            "git.branch" => self.git_branch(p).await,
            "bridge.health" => Ok(self.health()),
            "system.info" => Ok(self.system_info()),
            "system.run" => self.system_run(p).await,
            "shell.list" => Ok(self.shell_list()),
            "shell.output" => self.shell_output(p).await,
            "shell.write" => self.shell_write(p).await,
            "shell.kill" => self.shell_kill(p),
            "shell.pause" => self.shell_signal(p, true),
            "shell.resume" => self.shell_signal(p, false),
            "process.list" => Ok(self.process_list(p)),
            "process.kill" => self.process_kill(p),
            "net.check" => self.net_check(p).await,
            "pkg.info" => self.pkg_info(p).await,
            "screen.capture" => self.screen_capture(p).await,
            "activity.list" => Ok(self.activity_list(p)),
            "activity.pause" => {
                self.paused.store(true, Ordering::SeqCst);
                Ok(json!({"paused": true}))
            }
            "activity.resume" => {
                self.paused.store(false, Ordering::SeqCst);
                Ok(json!({"paused": false}))
            }
            "activity.config" => self.activity_config(p),
            "activity.correct" => self.activity_correct(p),
            "device.batch" => self.batch(p, false).await,
            "device.batch_write" => self.batch(p, true).await,
            _ => err("unknown_command"),
        }
    }

    pub(crate) fn health(&self) -> Value {
        json!({"ok": true, "version": VERSION, "approval_mode": self.approval_mode.as_str(),
            "commands": COMMAND_NAMES.len(), "roots": self.roots.len(),
            "shells_running": self.shells.lock().unwrap().values().filter(|s| s.exit_code.is_none()).count(),
            "uptime_s": self.started.elapsed().as_secs(), "pty": "supported",
            "cache": {"hits": self.cache_hits.load(Ordering::SeqCst),
                      "misses": self.cache_misses.load(Ordering::SeqCst),
                      "entries": self.cache.lock().unwrap().len()},
            "limits": {"max_file_bytes": MAX_FILE_BYTES, "max_output_bytes": MAX_OUTPUT_BYTES,
                       "code_read_lines": MAX_CODE_READ_LINES, "code_read_bytes": MAX_CODE_READ_BYTES,
                       "max_shells": MAX_SHELLS}})
    }
}

pub(crate) fn req_str<'a>(p: &'a Map<String, Value>, key: &str) -> TResult<&'a str> {
    p.get(key)
        .and_then(|v| v.as_str())
        .ok_or(ToolError("invalid_params"))
}
pub(crate) fn opt_str<'a>(p: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    p.get(key).and_then(|v| v.as_str())
}
pub(crate) fn opt_u64(p: &Map<String, Value>, key: &str) -> Option<u64> {
    p.get(key).and_then(|v| v.as_u64())
}
pub(crate) fn opt_bool(p: &Map<String, Value>, key: &str) -> bool {
    p.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}
pub(crate) fn rel_display(roots: &[PathBuf], path: &Path) -> String {
    for r in roots {
        if let Ok(rel) = path.strip_prefix(r) {
            if rel.as_os_str().is_empty() {
                return ".".into();
            }
            return rel.display().to_string();
        }
    }
    path.display().to_string()
}
