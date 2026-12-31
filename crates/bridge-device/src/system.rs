//! system.info, process.*, net.check, pkg.info, screen.capture,
//! activity.* and device.batch / device.batch_write.

use std::fs;
use std::time::Duration;

use bridge_core::activity::AutonomyChanges;
use serde_json::{json, Map, Value};

use super::shells::libc_kill;
use super::*;

impl DeviceTools {
    pub(crate) fn system_info(&self) -> Value {
        let os = fs::read_to_string("/etc/os-release").unwrap_or_default();
        let pretty = os
            .lines()
            .find_map(|l| l.strip_prefix("PRETTY_NAME="))
            .map(|s| s.trim_matches('"').to_string())
            .unwrap_or_else(|| "Linux".into());
        let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
            .map(|s| s.trim().to_string())
            .unwrap_or_default();
        let load = fs::read_to_string("/proc/loadavg").unwrap_or_default();
        let load: Vec<f64> = load
            .split_whitespace()
            .take(3)
            .filter_map(|s| s.parse().ok())
            .collect();
        let mem = fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let kb = |key: &str| {
            mem.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split_whitespace().nth(1))
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0)
                * 1024
        };
        let uptime = fs::read_to_string("/proc/uptime")
            .unwrap_or_default()
            .split_whitespace()
            .next()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        // Android: /etc/os-release is absent, /proc/{loadavg,uptime,sys} are
        // denied to untrusted apps. Fall back to getprop/uname/clock_gettime.
        #[cfg(target_os = "android")]
        let (pretty, kernel, uptime) = {
            let pretty = if pretty == "Linux" { android_os_name() } else { pretty };
            let kernel = if kernel.is_empty() { android_kernel() } else { kernel };
            let uptime = if uptime == 0.0 { android_uptime() } else { uptime };
            (pretty, kernel, uptime)
        };
        #[allow(unused_mut)]
        let mut info = json!({"os": pretty, "kernel": kernel, "arch": std::env::consts::ARCH,
            "cpus": std::thread::available_parallelism().map(|n| n.get()).unwrap_or(1),
            "load": load, "memory_total_bytes": kb("MemTotal:"),
            "memory_available_bytes": kb("MemAvailable:"), "uptime_s": uptime,
            "workspace": self.primary_root().display().to_string()});
        #[cfg(target_os = "android")]
        {
            info["android"] = json!({
                "release": android_prop("ro.build.version.release"),
                "sdk": android_prop("ro.build.version.sdk").parse::<u32>().unwrap_or(0),
                "model": android_prop("ro.product.model"),
                "manufacturer": android_prop("ro.product.manufacturer"),
                "device": android_prop("ro.product.device"),
                "prefix": android_prefix().display().to_string(),
            });
        }
        info
    }

    pub(crate) fn process_list(&self, p: &Map<String, Value>) -> Value {
        let filter = opt_str(p, "filter").map(|s| s.to_lowercase());
        let limit = (opt_u64(p, "limit").unwrap_or(100) as usize).clamp(1, 200);
        let mut procs = Vec::new();
        if let Ok(entries) = fs::read_dir("/proc") {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                let Ok(pid) = name.parse::<i32>() else {
                    continue;
                };
                let stat = fs::read_to_string(e.path().join("stat")).unwrap_or_default();
                let comm = stat
                    .split('(')
                    .nth(1)
                    .and_then(|s| s.split(')').next())
                    .unwrap_or("")
                    .to_string();
                if let Some(f) = &filter {
                    if !comm.to_lowercase().contains(f) {
                        continue;
                    }
                }
                let rest: Vec<&str> = stat
                    .rsplit(')')
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .collect();
                let ppid = rest.get(1).and_then(|s| s.parse::<i32>().ok()).unwrap_or(0);
                let rss_pages = rest
                    .get(21)
                    .and_then(|s| s.parse::<u64>().ok())
                    .unwrap_or(0);
                procs.push(json!({"pid": pid, "ppid": ppid, "comm": comm,
                    "mem_bytes": rss_pages * 4096}));
                if procs.len() >= limit {
                    break;
                }
            }
        }
        procs.sort_by_key(|v| v["pid"].as_i64().unwrap_or(0));
        json!({"processes": procs, "count": procs.len()})
    }

    pub(crate) fn process_kill(&self, p: &Map<String, Value>) -> TResult<Value> {
        let pid = p
            .get("pid")
            .and_then(|v| v.as_i64())
            .ok_or(ToolError("invalid_params"))?;
        if pid <= 1 || pid == std::process::id() as i64 {
            return err("refused");
        }
        let signal = match opt_str(p, "signal").unwrap_or("TERM") {
            "TERM" => 15,
            "KILL" => 9,
            "INT" => 2,
            "HUP" => 1,
            _ => return err("invalid_params"),
        };
        let rc = unsafe { libc_kill(pid as i32, signal) };
        if rc != 0 {
            return err("kill_failed");
        }
        Ok(json!({"pid": pid, "signal": opt_str(p, "signal").unwrap_or("TERM"), "killed": true}))
    }

    pub(crate) async fn net_check(&self, p: &Map<String, Value>) -> TResult<Value> {
        let host = req_str(p, "host")?;
        let port = p
            .get("port")
            .and_then(|v| v.as_u64())
            .ok_or(ToolError("invalid_params"))?;
        if port == 0 || port > 65535 {
            return err("invalid_params");
        }
        let timeout = p
            .get("timeout_s")
            .and_then(|v| v.as_f64())
            .unwrap_or(3.0)
            .clamp(0.1, 5.0);
        let started = std::time::Instant::now();
        let addr = format!("{host}:{port}");
        let result = tokio::time::timeout(
            Duration::from_secs_f64(timeout),
            tokio::net::TcpStream::connect(&addr),
        )
        .await;
        match result {
            Ok(Ok(_)) => Ok(json!({"host": host, "port": port, "reachable": true,
                "latency_ms": started.elapsed().as_millis() as u64})),
            _ => Ok(json!({"host": host, "port": port, "reachable": false,
                "latency_ms": started.elapsed().as_millis() as u64})),
        }
    }

    pub(crate) async fn pkg_info(&self, p: &Map<String, Value>) -> TResult<Value> {
        let name = req_str(p, "name")?;
        if name.is_empty()
            || name
                .chars()
                .any(|c| !(c.is_alphanumeric() || "-_.+".contains(c)))
        {
            return err("invalid_params");
        }
        let binary = which(name);
        for (tool, args) in [
            (
                "dpkg-query",
                vec!["-W", "-f=${Package} ${Version} ${Status}", name],
            ),
            ("pacman", vec!["-Q", name]),
            ("rpm", vec!["-q", name]),
        ] {
            if which(tool).is_some() {
                let mut argv = vec![tool];
                argv.extend(args);
                let v = self
                    .run_argv(&argv, &self.primary_root(), Duration::from_secs(15))
                    .await?;
                return Ok(json!({"name": name, "installed": v["ok"],
                    "detail": v["stdout"].as_str().unwrap_or("").trim(),
                    "binary": binary}));
            }
        }
        Ok(json!({"name": name, "installed": binary.is_some(), "detail": "", "binary": binary}))
    }

    pub(crate) async fn screen_capture(&self, p: &Map<String, Value>) -> TResult<Value> {
        let raw = opt_str(p, "path").unwrap_or("screenshot.png");
        let path = self.resolve_write(raw)?;
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let target = path.display().to_string();
        for argv in [
            vec!["spectacle", "-b", "-n", "-o", &target],
            vec!["grim", &target],
            vec!["scrot", &target],
        ] {
            if which(argv[0]).is_some() {
                let v = self
                    .run_argv(&argv, &self.primary_root(), Duration::from_secs(30))
                    .await?;
                if v["ok"].as_bool().unwrap_or(false) {
                    let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    return Ok(
                        json!({"path": rel_display(&self.roots_snapshot(), &path), "bytes": bytes}),
                    );
                }
            }
        }
        // Android: `screencap -p <file>` (works when the app holds the
        // capture permission/root; fails honestly otherwise).
        #[cfg(target_os = "android")]
        if which("screencap").is_some() {
            let argv = ["screencap", "-p", &target];
            let v = self
                .run_argv(&argv, &self.primary_root(), Duration::from_secs(30))
                .await?;
            if v["ok"].as_bool().unwrap_or(false) {
                let bytes = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if bytes > 0 {
                    return Ok(json!({"path": rel_display(&self.roots_snapshot(), &path),
                        "bytes": bytes, "backend": "screencap"}));
                }
            }
        }
        err("capture_unavailable")
    }

    pub(crate) fn activity_list(&self, p: &Map<String, Value>) -> Value {
        let limit = opt_u64(p, "limit").unwrap_or(100) as usize;
        json!({"events": self.activity.timeline(opt_str(p, "task_id"), limit),
               "config": self.activity.config().to_json(),
               "paused": self.paused.load(std::sync::atomic::Ordering::SeqCst)})
    }

    pub(crate) fn activity_config(&self, p: &Map<String, Value>) -> TResult<Value> {
        let changes = AutonomyChanges {
            paused: None,
            proactive_read_only: p.get("proactive_read_only").and_then(|v| v.as_bool()),
            local_opt_in: p.get("local_opt_in").and_then(|v| v.as_bool()),
            approval_instructions: opt_str(p, "approval_instructions").map(|s| s.to_string()),
        };
        if changes.proactive_read_only.is_none()
            && changes.local_opt_in.is_none()
            && changes.approval_instructions.is_none()
        {
            return Ok(json!({"config": self.activity.config().to_json()}));
        }
        let cfg = self
            .activity
            .update_config(changes)
            .map_err(|_| ToolError("state_write_failed"))?;
        Ok(json!({"config": cfg.to_json()}))
    }

    pub(crate) fn activity_correct(&self, p: &Map<String, Value>) -> TResult<Value> {
        let task = req_str(p, "task_id")?;
        let text = req_str(p, "text")?;
        self.activity
            .correct(task, text)
            .map_err(|_| ToolError("state_write_failed"))
    }

    pub(crate) async fn batch(&self, p: &Map<String, Value>, write: bool) -> TResult<Value> {
        let calls = p
            .get("calls")
            .and_then(|v| v.as_array())
            .ok_or(ToolError("invalid_params"))?;
        if calls.len() > 20 {
            return err("too_many_calls");
        }
        let mut results = Vec::new();
        for call in calls {
            let name = call.get("command").and_then(|v| v.as_str()).unwrap_or("");
            let params = call.get("params").cloned().unwrap_or_else(|| json!({}));
            let allowed = if write {
                TRUSTED_FILE_TOOLS.contains(&name)
            } else {
                BATCH_READ_ONLY.contains(&name)
            };
            if !allowed {
                results.push(json!({"command": name, "ok": false, "error": "refused_in_batch"}));
                continue;
            }
            let params_map = match params {
                Value::Object(m) => m,
                _ => Map::new(),
            };
            if let Err(e) = super::contract::validate_params(name, &params_map) {
                results.push(json!({"command": name, "ok": false, "error": e.0}));
                continue;
            }
            if params_map.get("dry_run").and_then(|v| v.as_bool()) == Some(true) {
                match self.dry_run_preview(name, &params_map) {
                    Ok(payload) => {
                        results.push(json!({"command": name, "ok": true, "payload": payload}))
                    }
                    Err(e) => results.push(json!({"command": name, "ok": false, "error": e.0})),
                }
                continue;
            }
            match Box::pin(self.handle(name, &params_map)).await {
                Ok(payload) => {
                    results.push(json!({"command": name, "ok": true, "payload": payload}))
                }
                Err(e) => results.push(json!({"command": name, "ok": false, "error": e.0})),
            }
        }
        Ok(json!({"results": results, "count": results.len()}))
    }
}

pub(crate) fn which(name: &str) -> Option<String> {
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand.display().to_string());
            }
        }
    }
    // Termux's PATH holds only $PREFIX/bin; system tools (getprop, sv,
    // logcat, screencap, dumpsys, toybox df/uname) live here.
    #[cfg(target_os = "android")]
    for dir in ["/system/bin", "/system/xbin", "/vendor/bin"] {
        let cand = std::path::Path::new(dir).join(name);
        if cand.is_file() {
            return Some(cand.display().to_string());
        }
    }
    None
}

/// Termux prefix: `$PREFIX` when it is an absolute directory, else the
/// canonical Termux path. Android-only; Linux never calls it.
#[cfg(target_os = "android")]
pub(crate) fn android_prefix() -> std::path::PathBuf {
    if let Some(prefix) = std::env::var_os("PREFIX") {
        let path = std::path::PathBuf::from(prefix);
        if path.is_absolute() && path.is_dir() {
            return path;
        }
    }
    std::path::PathBuf::from("/data/data/com.termux/files/usr")
}

#[cfg(target_os = "android")]
fn android_prop(name: &str) -> String {
    let Some(getprop) = which("getprop") else {
        return String::new();
    };
    std::process::Command::new(getprop)
        .arg(name)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

#[cfg(target_os = "android")]
fn android_os_name() -> String {
    let release = android_prop("ro.build.version.release");
    let model = android_prop("ro.product.model");
    match (release.is_empty(), model.is_empty()) {
        (false, false) => format!("Android {release} ({model})"),
        (false, true) => format!("Android {release}"),
        (true, false) => format!("Android ({model})"),
        (true, true) => "Android".to_string(),
    }
}

#[cfg(target_os = "android")]
fn android_kernel() -> String {
    let Some(uname) = which("uname") else {
        return String::new();
    };
    std::process::Command::new(uname)
        .arg("-r")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

/// Uptime since boot including suspend, via CLOCK_BOOTTIME (bionic has
/// no readable /proc/uptime for apps).
#[cfg(target_os = "android")]
fn android_uptime() -> f64 {
    #[repr(C)]
    struct Timespec {
        tv_sec: i64,
        tv_nsec: i64,
    }
    extern "C" {
        fn clock_gettime(clk_id: i32, tp: *mut Timespec) -> i32;
    }
    const CLOCK_BOOTTIME: i32 = 7;
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: plain libc call with a valid, owned timespec pointer.
    let rc = unsafe { clock_gettime(CLOCK_BOOTTIME, &mut ts) };
    if rc == 0 {
        ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9
    } else {
        0.0
    }
}
