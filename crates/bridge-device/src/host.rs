//! Host wiring for the device daemon/CLI: isolated config/state paths,
//! workspace-root validation, the approval-inbox channel, autostart
//! unit files and the legacy local registration. Mirrors cli.py's
//! device factories plus device/autostart.py and devices.py.
//!
//! Isolation (live tests with a separate node id): `--config-dir` /
//! `MUSE_BRIDGE_DEVICE_CONFIG_DIR` relocates every state file;
//! `--state`, `--lock`, `--dedupe`, `--approvals`, `--node-id` and the
//! matching `MUSE_BRIDGE_DEVICE_*` env vars override single pieces.
//! Defaults are exactly the Python paths under ~/.config/muse-cli-bridge.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use bridge_core::config::config_dir;
use bridge_core::models::{ChatRequest, ChunkStream};
use bridge_core::{load_approval_mode_from, ActivityStore, Engine, EventLog, Health, Workflow};
use serde_json::{json, Value};

use crate::auth::{valid_node_id, DeviceAuth};
#[cfg(not(target_os = "android"))]
use crate::framing::{autostart_unit, healthcheck_service_unit, healthcheck_timer_unit};
use crate::framing::{DedupeJournal, DeviceLock};
use crate::link::{DeviceLink, LinkConfig, RefreshFn, WsTransport};
use crate::{Approver, DeviceTools};

#[derive(Debug, Clone)]
pub struct DevicePaths {
    pub config_dir: PathBuf,
    pub state: PathBuf,
    pub lock: PathBuf,
    pub dedupe: PathBuf,
    pub approvals: PathBuf,
    pub approval_mode: PathBuf,
    pub workspaces: PathBuf,
    pub events: PathBuf,
    pub cookie: PathBuf,
}
fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var(name)
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| bridge_core::config::expanduser(v.trim()))
}
impl DevicePaths {
    pub fn resolve(config_dir_flag: Option<&Path>, state_flag: Option<&Path>) -> Self {
        let dir = config_dir_flag
            .map(|p| p.to_path_buf())
            .or_else(|| env_path("MUSE_BRIDGE_DEVICE_CONFIG_DIR"))
            .unwrap_or_else(config_dir);
        let home = bridge_core::config::home_dir();
        Self {
            state: state_flag
                .map(|p| p.to_path_buf())
                .or_else(|| env_path("MUSE_BRIDGE_DEVICE_STATE"))
                .unwrap_or_else(|| dir.join("device.json")),
            lock: env_path("MUSE_BRIDGE_DEVICE_LOCK")
                .unwrap_or_else(|| dir.join("device-daemon.lock")),
            dedupe: env_path("MUSE_BRIDGE_DEVICE_DEDUPE")
                .unwrap_or_else(|| dir.join("device-dedupe.json")),
            approvals: env_path("MUSE_BRIDGE_DEVICE_APPROVALS")
                .unwrap_or_else(|| dir.join("approvals.json")),
            approval_mode: dir.join("approval.json"),
            workspaces: dir.join("workspaces.json"),
            events: dir.join("events.jsonl"),
            cookie: env_path("MUSE_BRIDGE_COOKIE_PATH")
                .unwrap_or_else(|| home.join(".config/muse-cli/cookies.txt")),
            config_dir: dir,
        }
    }
    pub fn auth(&self) -> DeviceAuth {
        DeviceAuth::new(self.state.clone(), self.cookie.clone())
    }
    fn protected(&self) -> Vec<PathBuf> {
        vec![
            self.state.clone(),
            self.lock.clone(),
            self.dedupe.clone(),
            self.approvals.clone(),
            self.approval_mode.clone(),
            self.workspaces.clone(),
            self.events.clone(),
            self.config_dir.join("autonomy.json"),
            self.config_dir.join("activity.jsonl"),
        ]
    }
}

/// Validate roots like device/tools.py _validate_roots: resolve, must be
/// an existing directory, never the filesystem root, deduplicated.
pub fn validate_roots(candidates: &[PathBuf]) -> Result<Vec<PathBuf>, &'static str> {
    let mut roots: Vec<PathBuf> = Vec::new();
    for candidate in candidates {
        let resolved = candidate.canonicalize().map_err(|_| "invalid_workspace")?;
        if !resolved.is_dir() {
            return Err("invalid_workspace");
        }
        if resolved.parent().is_none() {
            return Err("workspace_root_forbidden");
        }
        if !roots.contains(&resolved) {
            roots.push(resolved);
        }
    }
    if roots.is_empty() {
        return Err("invalid_workspace");
    }
    Ok(roots)
}
fn read_workspace_config(path: &Path) -> Result<Option<Vec<PathBuf>>, &'static str> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("invalid_workspace_config"),
    };
    if !meta.file_type().is_file() || meta.permissions().mode() & 0o077 != 0 {
        return Err("insecure_workspace_config");
    }
    if meta.len() > 64 * 1024 {
        return Err("invalid_workspace_config");
    }
    let raw = fs::read_to_string(path).map_err(|_| "invalid_workspace_config")?;
    let data: Value = serde_json::from_str(&raw).map_err(|_| "invalid_workspace_config")?;
    let values = match &data {
        Value::Object(map) => map.get("workspaces").or_else(|| map.get("allowed_roots")),
        Value::Array(_) => Some(&data),
        _ => None,
    };
    let Some(items) = values.and_then(|v| v.as_array()) else {
        return Err("invalid_workspace_config");
    };
    if items.is_empty() {
        return Err("invalid_workspace_config");
    }
    let mut roots = Vec::new();
    for item in items {
        let Some(text) = item.as_str() else {
            return Err("invalid_workspace_config");
        };
        if text.trim().is_empty()
            || text.len() > 4096
            || text.chars().any(|c| (c as u32) < 32 || (c as u32) == 127)
        {
            return Err("invalid_workspace_config");
        }
        roots.push(bridge_core::config::expanduser(text));
    }
    Ok(Some(roots))
}
/// Explicit flags win; otherwise the 0600 workspaces.json allowlist,
/// defaulting to cwd (Python load_workspace_roots).
pub fn load_workspace_roots(
    paths: &DevicePaths,
    explicit: &[PathBuf],
) -> Result<Vec<PathBuf>, &'static str> {
    if !explicit.is_empty() {
        return validate_roots(explicit);
    }
    match read_workspace_config(&paths.workspaces)? {
        Some(candidates) => validate_roots(&candidates),
        None => validate_roots(&[std::env::current_dir().map_err(|_| "invalid_workspace")?]),
    }
}

/// Placeholder engine: approvals need a Workflow, not a chat engine
/// (Python _ApprovalOnlyEngine).
pub struct OfflineEngine;
#[async_trait]
impl Engine for OfflineEngine {
    fn name(&self) -> &str {
        "offline"
    }
    async fn health(&self) -> Health {
        Health::ok()
    }
    fn chat(&self, _req: ChatRequest) -> ChunkStream {
        Box::pin(futures::stream::empty())
    }
}
pub type ApprovalWorkflow = Workflow<OfflineEngine>;
pub fn approval_workflow(paths: &DevicePaths) -> ApprovalWorkflow {
    Workflow::new(Arc::new(OfflineEngine), EventLog::new(paths.events.clone()))
        .with_approval_path(Some(paths.approvals.clone()))
}

/// Approval channel over the durable inbox: create a fingerprint-bound
/// request, then poll for the decision a separate `device approve`
/// process (or the TUI) records. Trusted auto-grants decide locally
/// through the same request/verify path. Fail-closed on timeout,
/// denial, expiry or fingerprint mismatch.
pub fn inbox_approver(paths: &DevicePaths, wait: Duration) -> Approver {
    let workflow = Arc::new(approval_workflow(paths));
    Arc::new(
        move |command: String, detail: String, fingerprint: String, auto_grant: bool| {
            let workflow = workflow.clone();
            Box::pin(async move {
                let action = format!("device.{command}");
                let Ok(approval_id) = workflow.request_approval(&action, &detail, &fingerprint)
                else {
                    return false;
                };
                eprintln!("pending approval {approval_id}: {detail}");
                eprintln!(
                    "review with `device approvals`, decide with \
                       `device approve {approval_id}`"
                );
                if auto_grant && workflow.approve(&approval_id, "yes").is_err() {
                    return false;
                }
                let deadline = Instant::now() + wait;
                loop {
                    match workflow
                        .approval_status(&approval_id, Some(&action))
                        .as_str()
                    {
                        "approved" => {
                            return workflow.approval_fingerprint(&approval_id) == fingerprint;
                        }
                        "denied" | "mismatch" | "unknown" | "expired" => return false,
                        _ => {}
                    }
                    if Instant::now() >= deadline {
                        return false;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            })
        },
    )
}

pub struct DaemonOptions {
    pub workspaces: Vec<PathBuf>,
    pub once: bool,
    pub node_id: Option<String>,
    pub display_name: Option<String>,
    pub no_refresh: bool,
    pub gateway_url: Option<String>,
}

/// Build tools + link and serve until the link drops (once) or forever.
/// Best-effort token refresh before connecting and once per outage,
/// unless `no_refresh` (isolated live test sharing a copied state: a
/// refresh would rotate the single-use token the real daemon owns).
/// The flock daemon lock is held for the whole run; a live owner makes
/// this instance fail soft with `daemon_already_running`.
pub async fn run_daemon(paths: &DevicePaths, options: DaemonOptions) -> Result<(), &'static str> {
    let auth = paths.auth();
    if !options.no_refresh {
        let _ = auth.refresh().await;
    }
    let vm = auth.vm_credentials().map_err(|_| "not_enrolled")?;
    let node_id = match &options.node_id {
        Some(node) if valid_node_id(node) => node.clone(),
        Some(_) => return Err("invalid_node_id"),
        None => std::env::var("MUSE_BRIDGE_DEVICE_NODE_ID")
            .ok()
            .filter(|v| valid_node_id(v))
            .map(|v| v.to_string())
            .map(Ok)
            .unwrap_or_else(|| auth.node_id().map_err(|_| "not_enrolled"))?,
    };
    let explicit = !options.workspaces.is_empty();
    let roots = load_workspace_roots(paths, &options.workspaces)?;
    let mode = load_approval_mode_from(&paths.approval_mode);
    let activity = ActivityStore::new(&paths.config_dir);
    let mut tools = DeviceTools::with_activity(roots, mode, activity);
    let wait_s: f64 = std::env::var("MUSE_BRIDGE_DEVICE_APPROVAL_WAIT_S")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(120.0);
    tools.set_approver(inbox_approver(
        paths,
        Duration::from_secs_f64(wait_s.clamp(0.0, 3600.0)),
    ));
    tools.set_extra_protected(paths.protected());
    if !explicit {
        // Config-backed daemon: follow workspaces.json / approval.json
        // edits live; transient invalid config keeps last known values.
        let reload_paths = paths.clone();
        tools.set_reload(Arc::new(move || {
            let roots = load_workspace_roots(&reload_paths, &[]).ok()?;
            let mode = load_approval_mode_from(&reload_paths.approval_mode);
            Some((roots, mode))
        }));
    }
    let mut lock = DeviceLock::new(paths.lock.clone(), &node_id);
    if !lock.acquire() {
        return Err("daemon_already_running");
    }
    let refresh: Option<RefreshFn> = if options.no_refresh {
        None
    } else {
        let refresh_paths = paths.clone();
        Some(Arc::new(move || {
            let paths = refresh_paths.clone();
            Box::pin(async move {
                let auth = paths.auth();
                auth.refresh().await.ok()?;
                auth.vm_credentials().ok()
            })
        }))
    };
    let mut config = LinkConfig {
        once: options.once,
        ..LinkConfig::default()
    };
    if let Some(name) = &options.display_name {
        if !name.is_empty() && name.len() <= 128 {
            config.display_name = name.clone();
        }
    }
    if let Some(url) = &options.gateway_url {
        config.gateway_url = url.clone();
    } else if let Ok(url) = std::env::var("MUSE_BRIDGE_DEVICE_GATEWAY_URL") {
        if url.starts_with("wss://") || url.starts_with("ws://127.0.0.1") {
            config.gateway_url = url;
        }
    }
    let tools = Arc::new(tools);
    let link = DeviceLink::new(
        vm,
        node_id,
        tools.clone(),
        config,
        Arc::new(WsTransport::new()),
        Some(DedupeJournal::new(paths.dedupe.clone())),
        refresh,
    )
    .map_err(|e| e.0)?;
    let result = tokio::select! {
        result = link.run() => result.map_err(|e| e.0),
        _ = tokio::signal::ctrl_c() => Ok(()),
    };
    link.close().await;
    tools.close_shells();
    lock.release();
    result
}

// -- autostart (device/autostart.py): files only, never systemctl ---------
//
// Linux: systemd --user unit + healthcheck timer (unchanged).
// Android: runit service under $PREFIX/var/service/muse-cli-bridge (the
// native Termux supervisor, log via svlogd) with a Termux:Boot fallback
// at ~/.termux/boot/muse-cli-bridge-device.sh when runit is absent.

#[cfg(not(target_os = "android"))]
pub const SERVICE_NAME: &str = "muse-cli-bridge.service";
#[cfg(not(target_os = "android"))]
pub fn autostart_config_home() -> PathBuf {
    if let Ok(override_dir) = std::env::var("XDG_CONFIG_HOME") {
        let path = PathBuf::from(&override_dir);
        if path.is_absolute() {
            return path;
        }
    }
    bridge_core::config::home_dir().join(".config")
}
#[cfg(not(target_os = "android"))]
pub fn healthcheck_service_path() -> PathBuf {
    autostart_config_home().join("systemd/user/muse-cli-bridge-healthcheck.service")
}
#[cfg(not(target_os = "android"))]
pub fn healthcheck_timer_path() -> PathBuf {
    autostart_config_home().join("systemd/user/muse-cli-bridge-healthcheck.timer")
}
#[cfg(not(target_os = "android"))]
pub fn autostart_unit_path() -> PathBuf {
    autostart_config_home()
        .join("systemd/user")
        .join(SERVICE_NAME)
}
#[cfg(not(target_os = "android"))]
fn autostart_wanted_path() -> PathBuf {
    autostart_config_home()
        .join("systemd/user/default.target.wants")
        .join(SERVICE_NAME)
}
#[cfg(not(target_os = "android"))]
pub fn autostart_install(
    paths: &DevicePaths,
    executable: &Path,
    roots: &[PathBuf],
) -> Result<Value, &'static str> {
    if executable.as_os_str().is_empty() {
        return Err("executable_not_found");
    }
    let chosen: Vec<PathBuf> = if roots.is_empty() {
        load_workspace_roots(paths, &[]).unwrap_or_else(|_| {
            vec![std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))]
        })
    } else {
        roots.to_vec()
    };
    let target = autostart_unit_path();
    let parent = target.parent().ok_or("unit_write_failed")?;
    fs::create_dir_all(parent).map_err(|_| "unit_write_failed")?;
    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    let unit = autostart_unit(executable, &chosen);
    let write = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&target)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(unit.as_bytes())?;
        file.sync_all()
    })();
    write.map_err(|_| "unit_write_failed")?;
    for (path, text) in [
        (healthcheck_service_path(), healthcheck_service_unit()),
        (healthcheck_timer_path(), healthcheck_timer_unit()),
    ] {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&path)
            .map_err(|_| "unit_write_failed")?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .map_err(|_| "unit_write_failed")?;
        file.write_all(text.as_bytes())
            .map_err(|_| "unit_write_failed")?;
    }
    Ok(
        json!({"installed": true, "healthcheck_timer": healthcheck_timer_path().display().to_string(),
              "enabled": autostart_wanted_path().exists(),
              "unit": target.display().to_string()}),
    )
}
#[cfg(not(target_os = "android"))]
pub fn autostart_status() -> Value {
    json!({"installed": autostart_unit_path().is_file(), "healthcheck_timer_installed": healthcheck_timer_path().is_file(),
           "enabled": autostart_wanted_path().is_file()
               || autostart_wanted_path().is_symlink()})
}
#[cfg(not(target_os = "android"))]
pub fn autostart_remove() -> Result<Value, &'static str> {
    for path in [
        autostart_unit_path(),
        autostart_wanted_path(),
        healthcheck_service_path(),
        healthcheck_timer_path(),
    ] {
        if path.exists() || path.is_symlink() {
            fs::remove_file(&path).map_err(|_| "unit_remove_failed")?;
        }
    }
    Ok(json!({"removed": true}))
}

// -- Android autostart (runit service, Termux:Boot fallback) -------------

/// `$HOME/.termux/boot/muse-cli-bridge-device.sh` (Termux:Boot runs it at
/// boot when the add-on is installed; our own shebang/prefix env applies).
#[cfg(target_os = "android")]
pub fn boot_script_path() -> PathBuf {
    bridge_core::config::home_dir()
        .join(".termux/boot/muse-cli-bridge-device.sh")
}

/// runit is usable when runit's service tree exists and `sv` is on PATH
/// (Termux's `termux-services` package provides both).
#[cfg(target_os = "android")]
pub(crate) fn runit_available() -> bool {
    crate::system::android_prefix().join("var/service").is_dir()
        && crate::system::which("sv").is_some()
}

#[cfg(target_os = "android")]
fn write_script(path: &Path, text: &str) -> Result<(), &'static str> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o700)
        .open(path)
        .map_err(|_| "unit_write_failed")?;
    file.set_permissions(fs::Permissions::from_mode(0o700))
        .map_err(|_| "unit_write_failed")?;
    file.write_all(text.as_bytes())
        .map_err(|_| "unit_write_failed")?;
    file.sync_all().map_err(|_| "unit_write_failed")
}

/// Daemon launcher shared by the runit `run` script and the Termux:Boot
/// fallback. Absolute shebang (Termux sh), explicit HOME/PREFIX/PATH/TMPDIR
/// so the daemon finds both `$PREFIX/bin` tools and `/system/bin` tools.
#[cfg(target_os = "android")]
fn android_daemon_script(executable: &Path, roots: &[PathBuf], for_boot: bool) -> String {
    let prefix = crate::system::android_prefix();
    let home = bridge_core::config::home_dir();
    let q = crate::framing::shlex_quote;
    let mut script = format!("#!{}/bin/sh\n", prefix.display());
    if !for_boot {
        // runit captures stdout/stderr; svlogd reads them from runsv.
        script.push_str("exec 2>&1\n");
    }
    script.push_str(&format!("export HOME={}\n", q(&home.display().to_string())));
    script.push_str(&format!(
        "export PREFIX={}\n",
        q(&prefix.display().to_string())
    ));
    script.push_str("export PATH=\"$PREFIX/bin:/system/bin:/system/xbin\"\n");
    script.push_str("export TMPDIR=\"$PREFIX/tmp\"\n");
    if for_boot {
        script.push_str("command -v termux-wake-lock >/dev/null 2>&1 && termux-wake-lock\n");
    }
    let mut argv = vec![
        q(&executable.display().to_string()),
        "device".to_string(),
        "daemon".to_string(),
    ];
    for root in roots {
        argv.push("--workspace".to_string());
        argv.push(q(&root.display().to_string()));
    }
    script.push_str(&format!("exec {}\n", argv.join(" ")));
    script
}

#[cfg(target_os = "android")]
pub fn autostart_install(
    paths: &DevicePaths,
    executable: &Path,
    roots: &[PathBuf],
) -> Result<Value, &'static str> {
    if executable.as_os_str().is_empty() {
        return Err("executable_not_found");
    }
    let chosen: Vec<PathBuf> = if roots.is_empty() {
        load_workspace_roots(paths, &[]).unwrap_or_else(|_| {
            vec![std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))]
        })
    } else {
        roots.to_vec()
    };
    let prefix = crate::system::android_prefix();
    let boot = boot_script_path();
    if runit_available() {
        let service_root = prefix.join("var/service");
        let dir = service_root.join(crate::host_cmds::ANDROID_SERVICE_NAME);
        let log_supervise = dir.join("log");
        let log_dir = prefix
            .join("var/log/sv")
            .join(crate::host_cmds::ANDROID_SERVICE_NAME);
        for d in [&dir, &log_supervise, &log_dir] {
            fs::create_dir_all(d).map_err(|_| "unit_write_failed")?;
            let _ = fs::set_permissions(d, fs::Permissions::from_mode(0o700));
        }
        write_script(
            &dir.join("run"),
            &android_daemon_script(executable, &chosen, false),
        )?;
        let svlogd = crate::system::which("svlogd")
            .unwrap_or_else(|| prefix.join("bin/svlogd").display().to_string());
        let log_script = format!(
            "#!{}/bin/sh\nexec {} -tt {}\n",
            prefix.display(),
            crate::framing::shlex_quote(&svlogd),
            crate::framing::shlex_quote(&log_dir.display().to_string())
        );
        write_script(&log_supervise.join("run"), &log_script)?;
        // A stale Termux:Boot script would spawn a second daemon.
        let _ = fs::remove_file(&boot);
        // runsvdir starts the service when the directory has no `down`.
        let _ = fs::remove_file(dir.join("down"));
        return Ok(json!({
            "installed": true,
            "enabled": !dir.join("down").exists(),
            "manager": "runit",
            "unit": dir.display().to_string(),
            "healthcheck_timer_installed": false
        }));
    }
    let parent = boot.parent().ok_or("unit_write_failed")?;
    fs::create_dir_all(parent).map_err(|_| "unit_write_failed")?;
    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    write_script(&boot, &android_daemon_script(executable, &chosen, true))?;
    Ok(json!({
        "installed": true,
        "enabled": true,
        "manager": "termux-boot",
        "unit": boot.display().to_string(),
        "healthcheck_timer_installed": false
    }))
}

#[cfg(target_os = "android")]
pub fn autostart_status() -> Value {
    let prefix = crate::system::android_prefix();
    let dir = prefix
        .join("var/service")
        .join(crate::host_cmds::ANDROID_SERVICE_NAME);
    let boot = boot_script_path();
    if dir.join("run").is_file() {
        return json!({
            "installed": true,
            "enabled": !dir.join("down").exists(),
            "manager": "runit",
            "unit": dir.display().to_string(),
            "healthcheck_timer_installed": false
        });
    }
    if boot.is_file() {
        return json!({
            "installed": true,
            "enabled": true,
            "manager": "termux-boot",
            "unit": boot.display().to_string(),
            "healthcheck_timer_installed": false
        });
    }
    let runit = runit_available();
    json!({
        "installed": false,
        "enabled": false,
        "manager": if runit { "runit" } else { "termux-boot" },
        "unit": if runit {
            dir.display().to_string()
        } else {
            boot.display().to_string()
        },
        "healthcheck_timer_installed": false
    })
}

#[cfg(target_os = "android")]
pub fn autostart_remove() -> Result<Value, &'static str> {
    let prefix = crate::system::android_prefix();
    let dir = prefix
        .join("var/service")
        .join(crate::host_cmds::ANDROID_SERVICE_NAME);
    if dir.exists() {
        if let Some(sv) = crate::system::which("sv") {
            let _ = std::process::Command::new(sv)
                .args(["-w", "5", "force-stop"])
                .arg(&dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
        fs::remove_dir_all(&dir).map_err(|_| "unit_remove_failed")?;
    }
    let boot = boot_script_path();
    if boot.exists() || boot.is_symlink() {
        fs::remove_file(&boot).map_err(|_| "unit_remove_failed")?;
    }
    Ok(json!({"removed": true}))
}

// -- legacy local registration (devices.py DeviceManager) ------------------

fn local_status(paths: &DevicePaths) -> Value {
    let unregistered = json!({"registered": false, "device_id": Value::Null,
        "capabilities": ["local_files"], "approval_mode": "on-request",
        "registered_at": Value::Null});
    let Ok(raw) = fs::read_to_string(&paths.state) else {
        return unregistered;
    };
    let Ok(data) = serde_json::from_str::<Value>(&raw) else {
        return unregistered;
    };
    if data.get("registered") != Some(&Value::Bool(true)) {
        return unregistered;
    }
    let device_id = data
        .get("device_id")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    let valid = device_id.strip_prefix("dev-").is_some_and(|rest| {
        (4..=64).contains(&rest.len())
            && rest
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    });
    if !valid {
        return unregistered;
    }
    let registered_at = data
        .get("registered_at")
        .filter(|v| v.is_number())
        .cloned()
        .unwrap_or(Value::Null);
    json!({"registered": true, "device_id": device_id,
           "capabilities": ["local_files"], "approval_mode": "on-request",
           "registered_at": registered_at})
}
/// device status: legacy local state + enrolment flags + approval mode.
pub fn device_status(paths: &DevicePaths) -> Value {
    let mut status = local_status(paths);
    status["approval_mode"] = json!(load_approval_mode_from(&paths.approval_mode).as_str());
    status["enrollment"] = paths.auth().status();
    status["daemon_running"] = json!(DeviceLock::running(&paths.lock));
    status
}
/// Legacy local-only registration; confirm=false is a strict no-op.
pub fn device_register(paths: &DevicePaths, confirm: bool) -> Value {
    let current = local_status(paths);
    if !confirm {
        return json!({"status": "confirmation_required",
            "registered": current["registered"], "device_id": Value::Null,
            "capabilities": ["local_files"], "approval_mode": "on-request"});
    }
    if current["registered"] == Value::Bool(true) {
        let mut out = current;
        out["status"] = json!("already_registered");
        return out;
    }
    let device_id = format!("dev-{}", uuid::Uuid::new_v4().simple())
        .chars()
        .take(16)
        .collect::<String>();
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    let record = json!({"registered": true, "device_id": device_id,
        "capabilities": ["local_files"], "approval_mode": "on-request",
        "registered_at": now});
    // Merge, preserving the agent enrolment section in the same file.
    let mut merged = fs::read_to_string(&paths.state)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}));
    if let (Some(dst), Some(src)) = (merged.as_object_mut(), record.as_object()) {
        for (key, value) in src {
            dst.insert(key.clone(), value.clone());
        }
    }
    let write = (|| -> std::io::Result<()> {
        if let Some(parent) = paths.state.parent() {
            fs::create_dir_all(parent)?;
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
        if let Ok(meta) = fs::symlink_metadata(&paths.state) {
            if !meta.file_type().is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "state",
                ));
            }
        }
        let tmp = paths
            .state
            .with_extension(format!("tmp-{}", std::process::id()));
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.write_all(format!("{merged}\n").as_bytes())?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, &paths.state)?;
        fs::set_permissions(&paths.state, fs::Permissions::from_mode(0o600))
    })();
    if write.is_err() {
        let mut out = local_status(paths);
        out["status"] = json!("registration_failed");
        return out;
    }
    let mut out = record;
    out["status"] = json!("registered");
    out
}
