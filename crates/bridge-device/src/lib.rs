//! Device tool surface: the 49 `link.invoke` commands with the same
//! approval, path-safety, cap and audit rules as the Python daemon.
//! No argument or result value is ever logged.

pub mod auth;
pub(crate) mod contract;
mod files;
pub mod framing;
pub mod host;
pub(crate) mod host_cmds;
pub mod link;
mod shells;
mod system;

pub use auth::{normalize_otp, valid_node_id, AuthError, DeviceAuth, VmCredentials};
pub use framing::{
    autostart_unit, dedupe_key, healthcheck_service_unit, healthcheck_timer_unit, safe_error_code,
    DedupeJournal, DeviceLock, Frame, FrameDecoder, ServiceFrame,
};
pub use link::{DeviceLink, LinkConfig, LinkError, LinkTransport, WsTransport};

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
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

pub const COMMAND_NAMES: [&str; 49] = [
    "activity.config",
    "activity.correct",
    "activity.list",
    "activity.pause",
    "activity.resume",
    "battery.info",
    "bridge.health",
    "clipboard.get",
    "clipboard.set",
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
    "disk.info",
    "docker.list",
    "file.info",
    "file.read_base64",
    "file.search",
    "file.sha256",
    "file.write_base64",
    "git.branch",
    "git.diff",
    "git.log",
    "git.status",
    "journal.tail",
    "net.check",
    "notify.send",
    "pkg.info",
    "process.kill",
    "process.list",
    "screen.capture",
    "service.restart",
    "service.status",
    "shell.kill",
    "shell.list",
    "shell.output",
    "shell.pause",
    "shell.resume",
    "shell.write",
    "system.info",
    "system.run",
    "window.list",
];
pub fn command_names() -> &'static [&'static str] {
    &COMMAND_NAMES
}
pub fn is_mutating(name: &str) -> bool {
    MUTATING.contains(&name)
}
/// commands_v2 advertised in link.register: the descriptor is the
/// contract (same 49 names as COMMAND_NAMES, drift-guarded by tests).
pub fn commands_v2() -> Value {
    serde_json::from_str(include_str!("commands_v2.json")).unwrap_or_else(|_| json!({}))
}

/// Approval-gated commands: mutations plus sensitive reads
/// (clipboard.get, journal.tail).
pub const MUTATING: [&str; 22] = [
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
    "clipboard.get",
    "clipboard.set",
    "notify.send",
    "service.restart",
    "journal.tail",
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
pub(crate) const BATCH_READ_ONLY: [&str; 21] = [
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
    "service.status",
    "disk.info",
    "battery.info",
    "window.list",
    "docker.list",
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

/// Async approval channel: (command, redacted detail, request fingerprint,
/// auto_grant) -> granted. `auto_grant` is the trusted-mode file-tool path:
/// the channel records the request and decides it locally, fingerprint-bound.
pub type Approver = Arc<
    dyn Fn(
            String,
            String,
            String,
            bool,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>>
        + Send
        + Sync,
>;
/// Config reload hook (config-backed daemon): fresh (roots, mode) or None
/// to keep the current values when config is transiently invalid.
pub type ReloadHook = Arc<dyn Fn() -> Option<(Vec<PathBuf>, ApprovalMode)> + Send + Sync>;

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
    pub(crate) roots: RwLock<Vec<PathBuf>>,
    pub(crate) approval_mode: AtomicU8,
    pub(crate) approver: Option<Approver>,
    pub(crate) reload: Option<ReloadHook>,
    pub(crate) extra_protected: Vec<PathBuf>,
    pub(crate) activity: ActivityStore,
    pub(crate) shells: Mutex<HashMap<String, ShellState>>,
    pub(crate) next_shell: AtomicU64,
    pub(crate) started: Instant,
    pub(crate) paused: AtomicBool,
    pub(crate) cache: Mutex<ReadCache>,
    pub(crate) cache_hits: AtomicU64,
    pub(crate) cache_misses: AtomicU64,
    pub(crate) idempotency: Mutex<HashMap<String, (String, Value, Instant)>>,
}

fn mode_byte(mode: ApprovalMode) -> u8 {
    match mode {
        ApprovalMode::OnRequest => 0,
        ApprovalMode::Trusted => 1,
        ApprovalMode::Auto => 2,
    }
}
fn byte_mode(byte: u8) -> ApprovalMode {
    match byte {
        1 => ApprovalMode::Trusted,
        2 => ApprovalMode::Auto,
        _ => ApprovalMode::OnRequest,
    }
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
            roots: RwLock::new(roots),
            approval_mode: AtomicU8::new(mode_byte(approval_mode)),
            approver: None,
            reload: None,
            extra_protected: Vec::new(),
            activity,
            shells: Mutex::new(HashMap::new()),
            next_shell: AtomicU64::new(1),
            started: Instant::now(),
            paused: AtomicBool::new(false),
            cache: Mutex::new(HashMap::new()),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            idempotency: Mutex::new(HashMap::new()),
        }
    }
    pub fn set_approver(&mut self, approver: Approver) {
        self.approver = Some(approver);
    }
    pub fn set_reload(&mut self, reload: ReloadHook) {
        self.reload = Some(reload);
    }
    pub fn set_extra_protected(&mut self, paths: Vec<PathBuf>) {
        self.extra_protected = paths;
    }
    pub fn roots_snapshot(&self) -> Vec<PathBuf> {
        self.roots.read().unwrap().clone()
    }
    pub fn primary_root(&self) -> PathBuf {
        self.roots.read().unwrap()[0].clone()
    }
    pub fn approval_mode(&self) -> ApprovalMode {
        byte_mode(self.approval_mode.load(Ordering::SeqCst))
    }
    /// Pick up config-backed roots/mode edits before a call (Python
    /// reload_roots); invalid config keeps the last known values.
    pub(crate) fn reload_config(&self) {
        if let Some(hook) = &self.reload {
            if let Some((roots, mode)) = hook() {
                let roots: Vec<PathBuf> = roots
                    .into_iter()
                    .filter_map(|r| r.canonicalize().ok())
                    .filter(|r| r.is_dir() && r.parent().is_some())
                    .collect();
                if !roots.is_empty() {
                    *self.roots.write().unwrap() = roots;
                }
                self.approval_mode.store(mode_byte(mode), Ordering::SeqCst);
            }
        }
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
            self.primary_root().join(expanded)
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
        if self
            .roots_snapshot()
            .iter()
            .any(|r| norm == *r || norm.starts_with(r))
        {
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
            self.primary_root().join(raw)
        };
        if let Ok(md) = fs::symlink_metadata(&named) {
            if md.file_type().is_symlink() {
                return err("unsafe_file");
            }
        }
        let path = self.resolve(raw)?;
        let extra_hit = self.extra_protected.iter().any(|protected| {
            let canon = protected
                .parent()
                .and_then(|parent| parent.canonicalize().ok())
                .map(|parent| parent.join(protected.file_name().unwrap_or_default()));
            canon.as_ref() == Some(&path) || protected == &path
        });
        if Self::protected_paths().contains(&path) || extra_hit {
            return err("protected_config");
        }
        if let Ok(md) = fs::symlink_metadata(&path) {
            if md.file_type().is_symlink() || !md.is_file() || md.nlink() > 1 {
                return err("unsafe_file");
            }
        }
        Ok(path)
    }

    /// Human-inspectable approval detail, secrets redacted (Python
    /// _approval_detail). system.run shows the resolved cwd.
    fn approval_detail(&self, name: &str, params: &Map<String, Value>) -> String {
        let text = |key: &str, cap: usize| -> String {
            params
                .get(key)
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .chars()
                .take(cap)
                .collect()
        };
        let detail = match name {
            "system.run" => {
                let cwd = params
                    .get("cwd")
                    .and_then(|v| v.as_str())
                    .map(|raw| {
                        self.resolve(raw)
                            .map(|p| p.display().to_string())
                            .unwrap_or_else(|_| "<invalid>".to_string())
                    })
                    .unwrap_or_else(|| self.primary_root().display().to_string());
                format!("shell command in {cwd}: {}", text("command", 2000))
            }
            "code.write" => format!(
                "write {} ({} bytes)",
                text("path", 500),
                params
                    .get("content")
                    .and_then(|v| v.as_str())
                    .map(|v| v.len())
                    .unwrap_or(0)
            ),
            "code.edit" => format!(
                "edit {} (old {} chars -> new {} chars)",
                text("path", 500),
                params
                    .get("old_string")
                    .and_then(|v| v.as_str())
                    .map(|v| v.chars().count())
                    .unwrap_or(0),
                params
                    .get("new_string")
                    .and_then(|v| v.as_str())
                    .map(|v| v.chars().count())
                    .unwrap_or(0)
            ),
            "code.delete" => format!("delete {}", text("path", 500)),
            "code.mkdir" => format!("mkdir {}", text("path", 500)),
            "code.rename" => format!("rename {} -> {}", text("src", 250), text("dst", 250)),
            "code.copy" => format!("copy {} -> {}", text("src", 250), text("dst", 250)),
            _ => {
                let mut keys: Vec<&String> = params.keys().collect();
                keys.sort();
                format!(
                    "{name}: {}",
                    keys.iter()
                        .map(|k| k.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                )
                .chars()
                .take(1000)
                .collect::<String>()
            }
        };
        redact_text(&detail)
    }

    async fn approval_verdict(
        &self,
        name: &str,
        params: &Map<String, Value>,
    ) -> Option<&'static str> {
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
        // Local-only config is never a remote invoke target, in any mode.
        for key in ["path", "src", "dst", "cwd"] {
            if let Some(raw) = params.get(key).and_then(|v| v.as_str()) {
                if let Ok(resolved) = self.resolve(raw) {
                    if Self::protected_paths().contains(&resolved)
                        || self.extra_protected.contains(&resolved)
                    {
                        return Some("protected_config");
                    }
                }
            }
        }
        let auto_grant = match self.approval_mode() {
            ApprovalMode::Auto => return None,
            ApprovalMode::Trusted if TRUSTED_FILE_TOOLS.contains(&name) => true,
            _ => false,
        };
        match &self.approver {
            Some(ask) => {
                use sha2::{Digest, Sha256};
                let canonical = serde_json::to_string(&json!([name, params])).unwrap_or_default();
                let fingerprint = format!("{:x}", Sha256::digest(canonical.as_bytes()));
                let detail = self.approval_detail(name, params);
                if ask(name.to_string(), detail, fingerprint, auto_grant).await {
                    None
                } else if auto_grant {
                    Some("approval_required")
                } else {
                    Some("approval_denied")
                }
            }
            None if auto_grant => None,
            None => Some("approval_required"),
        }
    }

    pub async fn dispatch(&self, name: &str, params: Value) -> Value {
        self.dispatch_with_id("", name, params).await
    }
    pub async fn dispatch_with_id(&self, invoke_id: &str, name: &str, params: Value) -> Value {
        let started = Instant::now();
        let finish = |tools: &Self, status: &str, result: Value| -> Value {
            let duration_ms = started.elapsed().as_millis() as u64;
            tools
                .activity
                .record_timed(invoke_id, "invoke", name, status, "", Some(duration_ms));
            // Structured log: request id, command name, status, duration.
            // Never argument or result values (DATA-PROTECTION.md).
            let request_id: String = invoke_id
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || "-_".contains(*c))
                .take(64)
                .collect();
            eprintln!(
                "bridge invoke request_id={} command={} status={} duration_ms={}",
                if request_id.is_empty() {
                    "-"
                } else {
                    &request_id
                },
                name,
                status,
                duration_ms
            );
            result
        };
        self.reload_config();
        let mut params = match params {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        if !COMMAND_NAMES.contains(&name) {
            return finish(
                self,
                "unknown_command",
                json!({"ok": false, "error": "unknown_command"}),
            );
        }
        // A remote invoke may not name an approval id/fingerprint: strip
        // them (Python dispatch), the only trusted id is created locally.
        for key in [
            "approval_id",
            "approval_fingerprint",
            "_approval",
            "_approval_id",
        ] {
            params.remove(key);
        }
        // Contract first: strict descriptor validation before any gate
        // that could execute, approve or mutate.
        if let Err(e) = contract::validate_params(name, &params) {
            return finish(self, e.0, json!({"ok": false, "error": e.0}));
        }
        let dry_run = params
            .get("dry_run")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let idempotency_key = params
            .get("idempotency_key")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());
        let proactive = params
            .remove("proactive")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let cfg = self.activity.config();
        let control = matches!(
            name,
            "activity.list"
                | "activity.pause"
                | "activity.resume"
                | "activity.config"
                | "activity.correct"
                | "shell.list"
                | "shell.output"
                | "shell.pause"
                | "bridge.health"
                | "system.info"
                | "device.batch"
        );
        if !cfg.local_opt_in && !control {
            return finish(
                self,
                "local_opt_in_required",
                json!({"ok": false, "error": "local_opt_in_required"}),
            );
        }
        if cfg.paused && !control && !dry_run {
            return finish(self, "paused", json!({"ok": false, "error": "paused"}));
        }
        if proactive
            && cfg.proactive_read_only
            && MUTATING.contains(&name)
            && !dry_run
            && !(name == "system.run"
                && params
                    .get("command")
                    .and_then(|v| v.as_str())
                    .is_some_and(|cmd| self.safe_command(cmd, &params).is_some()))
        {
            return finish(
                self,
                "proactive_read_only",
                json!({"ok": false, "error": "proactive_read_only"}),
            );
        }
        if self.paused.load(Ordering::SeqCst)
            && MUTATING.contains(&name)
            && name != "activity.resume"
            && !dry_run
        {
            return finish(self, "paused", json!({"ok": false, "error": "paused"}));
        }
        // Dry-run: validate + preview, no approval, no mutation.
        if dry_run {
            return match self.dry_run_preview(name, &params) {
                Ok(payload) => finish(self, "dry_run", json!({"ok": true, "payload": payload})),
                Err(e) => finish(self, e.0, json!({"ok": false, "error": e.0})),
            };
        }
        // Idempotency: same key + same params replays the stored result
        // without re-executing or re-asking approval; same key with
        // different params is a conflict. In-memory, 1h TTL, capped;
        // gateway retries are also covered by the persisted dedupe journal.
        let fingerprint = idempotency_key.as_ref().map(|_| {
            use sha2::{Digest, Sha256};
            let mut canonical = params.clone();
            canonical.remove("idempotency_key");
            let text = serde_json::to_string(&json!([name, canonical])).unwrap_or_default();
            format!("{:x}", Sha256::digest(text.as_bytes()))
        });
        if let (Some(key), Some(fp)) = (&idempotency_key, &fingerprint) {
            let mut store = self.idempotency.lock().unwrap();
            store.retain(|_, (_, _, at)| at.elapsed().as_secs() < 3600);
            if let Some((stored_fp, payload, _)) = store.get(key) {
                if stored_fp == fp {
                    let mut payload = payload.clone();
                    if let Some(obj) = payload.as_object_mut() {
                        obj.insert("idempotent_replay".into(), json!(true));
                    }
                    return finish(
                        self,
                        "idempotent_replay",
                        json!({"ok": true, "payload": payload}),
                    );
                }
                return finish(
                    self,
                    "idempotency_conflict",
                    json!({"ok": false, "error": "idempotency_conflict"}),
                );
            }
        }
        if let Some(code) = self.approval_verdict(name, &params).await {
            return finish(self, code, json!({"ok": false, "error": code}));
        }
        match self.handle(name, &params).await {
            Ok(payload) => {
                if let (Some(key), Some(fp)) = (idempotency_key, fingerprint) {
                    let mut store = self.idempotency.lock().unwrap();
                    if store.len() >= 256 {
                        store.clear();
                    }
                    store.insert(key, (fp, payload.clone(), Instant::now()));
                }
                finish(self, "ok", json!({"ok": true, "payload": payload}))
            }
            Err(e) => finish(self, e.0, json!({"ok": false, "error": e.0})),
        }
    }

    /// Kill background shells on daemon shutdown (Python tools.close()).
    pub fn close_shells(&self) {
        let mut shells = self.shells.lock().unwrap();
        for shell in shells.values_mut() {
            if let Some(child) = shell.child.as_mut() {
                let _ = child.start_kill();
            }
        }
        shells.clear();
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
            "clipboard.get" => self.clipboard_get().await,
            "clipboard.set" => self.clipboard_set(p).await,
            "notify.send" => self.notify_send(p).await,
            "service.status" => self.service_status(p).await,
            "service.restart" => self.service_restart(p).await,
            "journal.tail" => self.journal_tail(p).await,
            "disk.info" => self.disk_info(p).await,
            "battery.info" => self.battery_info().await,
            "window.list" => self.window_list().await,
            "docker.list" => self.docker_list(p).await,
            _ => err("unknown_command"),
        }
    }

    pub(crate) fn health(&self) -> Value {
        json!({"ok": true, "version": VERSION, "approval_mode": self.approval_mode().as_str(),
            "commands": COMMAND_NAMES.len(), "roots": self.roots_snapshot().len(),
            "shells_running": self.shells.lock().unwrap().values().filter(|s| s.exit_code.is_none()).count(),
            "uptime_s": self.started.elapsed().as_secs(), "pty": "supported",
            "contract": {"descriptor_commands": commands_v2().as_object().map(|m| m.len()).unwrap_or(0), "strict_validation": true, "dry_run": true, "idempotency": true},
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
