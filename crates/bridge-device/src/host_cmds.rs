//! Host commands beyond the original 39 (bridge-anything maximization):
//! clipboard.get/set, notify.send, service.status/restart, journal.tail,
//! disk.info, battery.info, window.list, docker.list. Every handler is
//! argv-form (no shell), input-validated, capped, and returns a fixed
//! error code when the host tool is unavailable instead of guessing.
//! Sensitive reads (clipboard, journal) are approval-gated via MUTATING.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::AsyncWriteExt;

use super::system::which;
use super::*;

pub(crate) const MAX_CLIPBOARD_BYTES: usize = 64 * 1024;
#[cfg(not(target_os = "android"))]
const SELF_UNIT: &str = "muse-cli-bridge.service";

/// Validate a systemd *user* unit name. Bare names get `.service`.
/// No slashes, no leading dash (argv injection), no `..`.
pub(crate) fn valid_unit(raw: &str) -> TResult<String> {
    let name = raw.trim();
    if name.is_empty()
        || name.len() > 128
        || name.starts_with('-')
        || name.contains("..")
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.@:".contains(c))
    {
        return err("invalid_params");
    }
    const SUFFIXES: [&str; 7] = [
        ".service", ".timer", ".socket", ".target", ".path", ".mount", ".slice",
    ];
    if SUFFIXES.iter().any(|s| name.ends_with(s)) {
        Ok(name.to_string())
    } else if name.contains('.') {
        err("invalid_params")
    } else {
        Ok(format!("{name}.service"))
    }
}

struct Capture {
    ok: bool,
    stdout: Vec<u8>,
}

/// argv-form spawn with optional stdin, timeout and capped stdout.
/// Bare program names resolve through `which`, so Android system tools
/// (/system/bin) are reachable even when PATH is Termux-only.
async fn capture(argv: &[&str], stdin: Option<&[u8]>, timeout: Duration) -> TResult<Capture> {
    let program = if argv[0].contains('/') {
        argv[0].to_string()
    } else {
        which(argv[0]).unwrap_or_else(|| argv[0].to_string())
    };
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(&argv[1..])
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|_| ToolError("spawn_failed"))?;
    if let (Some(bytes), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let _ = pipe.write_all(bytes).await;
        let _ = pipe.shutdown().await;
    }
    let out = tokio::time::timeout(timeout, child.wait_with_output())
        .await
        .map_err(|_| ToolError("timeout"))?
        .map_err(|_| ToolError("spawn_failed"))?;
    Ok(Capture {
        ok: out.status.success(),
        stdout: out.stdout,
    })
}

fn clipboard_backend() -> Option<(&'static str, &'static str)> {
    // Android/Termux: the Termux:API bridge is the real system clipboard.
    #[cfg(target_os = "android")]
    if which("termux-clipboard-get").is_some() && which("termux-clipboard-set").is_some() {
        return Some(("termux-clipboard-get", "termux-clipboard-set"));
    }
    // (get argv0, set argv0): Wayland first when the session is Wayland.
    if std::env::var_os("WAYLAND_DISPLAY").is_some()
        && which("wl-paste").is_some()
        && which("wl-copy").is_some()
    {
        Some(("wl-paste", "wl-copy"))
    } else if which("xclip").is_some() {
        Some(("xclip", "xclip"))
    } else if which("wl-paste").is_some() && which("wl-copy").is_some() {
        Some(("wl-paste", "wl-copy"))
    } else {
        None
    }
}

impl DeviceTools {
    pub(crate) async fn clipboard_get(&self) -> TResult<Value> {
        let (get, _) = clipboard_backend().ok_or(ToolError("clipboard_unavailable"))?;
        let argv: Vec<&str> = match get {
            "termux-clipboard-get" => vec!["termux-clipboard-get"],
            "wl-paste" => vec!["wl-paste", "--no-newline"],
            _ => vec!["xclip", "-selection", "clipboard", "-o"],
        };
        let out = capture(&argv, None, Duration::from_secs(5)).await?;
        // Termux:API failures (app missing, no permission) are not an
        // empty clipboard.
        if get == "termux-clipboard-get" && !out.ok {
            return err("clipboard_unavailable");
        }
        // An empty clipboard exits non-zero on wl-paste: that is data, not
        // an error. Only a spawn failure is an error (handled above).
        let truncated = out.stdout.len() > MAX_CLIPBOARD_BYTES;
        let slice = &out.stdout[..out.stdout.len().min(MAX_CLIPBOARD_BYTES)];
        Ok(json!({"text": String::from_utf8_lossy(slice),
                  "bytes": out.stdout.len(), "truncated": truncated,
                  "backend": get}))
    }

    pub(crate) async fn clipboard_set(&self, p: &Map<String, Value>) -> TResult<Value> {
        let text = req_str(p, "text")?;
        if text.len() > MAX_CLIPBOARD_BYTES {
            return err("file_too_large");
        }
        let (_, set) = clipboard_backend().ok_or(ToolError("clipboard_unavailable"))?;
        let argv: Vec<&str> = match set {
            "termux-clipboard-set" => vec!["termux-clipboard-set"],
            "wl-copy" => vec!["wl-copy"],
            _ => vec!["xclip", "-selection", "clipboard", "-i"],
        };
        let out = capture(&argv, Some(text.as_bytes()), Duration::from_secs(5)).await?;
        if !out.ok {
            return err("clipboard_unavailable");
        }
        Ok(json!({"bytes": text.len(), "backend": set}))
    }

    pub(crate) async fn notify_send(&self, p: &Map<String, Value>) -> TResult<Value> {
        let title = req_str(p, "title")?;
        let body = opt_str(p, "body").unwrap_or("");
        let urgency = opt_str(p, "urgency").unwrap_or("normal");
        if title.is_empty()
            || title.chars().count() > 120
            || body.chars().count() > 500
            || !["low", "normal", "critical"].contains(&urgency)
        {
            return err("invalid_params");
        }
        if which("notify-send").is_none() {
            // Android/Termux: `termux-notification` (Termux:API), stable id
            // so repeated notifications replace the previous one.
            #[cfg(target_os = "android")]
            if which("termux-notification").is_some() {
                let priority = match urgency {
                    "low" => "low",
                    "critical" => "high",
                    _ => "default",
                };
                let mut argv: Vec<&str> = vec![
                    "termux-notification",
                    "--id",
                    "muse-cli-bridge",
                    "--title",
                    title,
                    "--priority",
                    priority,
                ];
                if !body.is_empty() {
                    argv.push("--content");
                    argv.push(body);
                }
                let out = capture(&argv, None, Duration::from_secs(5)).await?;
                if !out.ok {
                    return err("notify_unavailable");
                }
                return Ok(json!({"sent": true, "urgency": urgency,
                    "backend": "termux-notification"}));
            }
            return err("notify_unavailable");
        }
        let argv = [
            "notify-send",
            "-u",
            urgency,
            "-a",
            "muse-cli-bridge",
            "--",
            title,
            body,
        ];
        let out = capture(&argv, None, Duration::from_secs(5)).await?;
        if !out.ok {
            return err("notify_unavailable");
        }
        Ok(json!({"sent": true, "urgency": urgency}))
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) async fn service_status(&self, p: &Map<String, Value>) -> TResult<Value> {
        let unit = valid_unit(req_str(p, "unit")?)?;
        if which("systemctl").is_none() {
            return err("systemctl_unavailable");
        }
        let argv = [
            "systemctl",
            "--user",
            "show",
            &unit,
            "-p",
            "Id,LoadState,ActiveState,SubState,UnitFileState,MainPID,ExecMainStatus",
            "--no-pager",
        ];
        let out = capture(&argv, None, Duration::from_secs(10)).await?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut fields = Map::new();
        for line in text.lines() {
            if let Some((k, v)) = line.split_once('=') {
                fields.insert(k.to_string(), json!(v));
            }
        }
        if fields.is_empty() {
            return err("systemctl_unavailable");
        }
        Ok(json!({"unit": unit, "scope": "user", "fields": fields}))
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) async fn service_restart(&self, p: &Map<String, Value>) -> TResult<Value> {
        let unit = valid_unit(req_str(p, "unit")?)?;
        if unit == SELF_UNIT {
            // Restarting our own daemon mid-invoke would drop the result;
            // the healthcheck timer / operator owns that restart.
            return err("self_restart_refused");
        }
        if which("systemctl").is_none() {
            return err("systemctl_unavailable");
        }
        let argv = ["systemctl", "--user", "restart", &unit];
        let out = capture(&argv, None, Duration::from_secs(30)).await?;
        if !out.ok {
            return err("restart_failed");
        }
        let status = self.service_status(p).await?;
        Ok(json!({"unit": unit, "restarted": true, "status": status["fields"]}))
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) async fn journal_tail(&self, p: &Map<String, Value>) -> TResult<Value> {
        if which("journalctl").is_none() {
            return err("journal_unavailable");
        }
        let lines = (opt_u64(p, "lines").unwrap_or(50))
            .clamp(1, 200)
            .to_string();
        let mut argv: Vec<String> = vec![
            "journalctl".into(),
            "--user".into(),
            "--no-pager".into(),
            "-o".into(),
            "short-iso".into(),
            "-n".into(),
            lines,
        ];
        if let Some(unit) = opt_str(p, "unit") {
            argv.push("-u".into());
            argv.push(valid_unit(unit)?);
        }
        if let Some(priority) = opt_str(p, "priority") {
            const LEVELS: [&str; 8] = [
                "emerg", "alert", "crit", "err", "warning", "notice", "info", "debug",
            ];
            if !LEVELS.contains(&priority) {
                return err("invalid_params");
            }
            argv.push("-p".into());
            argv.push(priority.to_string());
        }
        let refs: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
        let out = capture(&refs, None, Duration::from_secs(10)).await?;
        if !out.ok {
            return err("journal_unavailable");
        }
        let text = String::from_utf8_lossy(&out.stdout);
        const CAP: usize = 60_000;
        let truncated = text.len() > CAP;
        let tail = if truncated {
            let start = text.len() - CAP;
            let start = (start..text.len())
                .find(|i| text.is_char_boundary(*i))
                .unwrap_or(text.len());
            &text[start..]
        } else {
            &text
        };
        Ok(json!({"text": tail, "truncated": truncated,
                  "unit": opt_str(p, "unit").map(|u| valid_unit(u).unwrap_or_default())}))
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) async fn disk_info(&self, p: &Map<String, Value>) -> TResult<Value> {
        if which("df").is_none() {
            return err("df_unavailable");
        }
        let all = opt_bool(p, "all");
        let mut argv: Vec<String> = vec![
            "df".into(),
            "-B1".into(),
            "--output=source,fstype,size,used,avail,pcent,target".into(),
        ];
        if all {
            for skip in ["tmpfs", "devtmpfs", "squashfs", "overlay"] {
                argv.push("-x".into());
                argv.push(skip.into());
            }
        } else {
            let path = match opt_str(p, "path") {
                Some(raw) => self.resolve(raw)?,
                None => self.primary_root(),
            };
            argv.push(path.display().to_string());
        }
        let refs: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
        let out = capture(&refs, None, Duration::from_secs(10)).await?;
        if !out.ok {
            return err("df_unavailable");
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut filesystems = Vec::new();
        for line in text.lines().skip(1).take(50) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 7 {
                continue;
            }
            let num = |i: usize| parts[i].parse::<u64>().unwrap_or(0);
            filesystems.push(json!({
                "source": parts[0], "fstype": parts[1],
                "size_bytes": num(2), "used_bytes": num(3),
                "avail_bytes": num(4),
                "used_percent": parts[5].trim_end_matches('%').parse::<u64>().unwrap_or(0),
                "target": parts[6..].join(" "),
            }));
        }
        Ok(json!({"filesystems": filesystems, "count": filesystems.len()}))
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) async fn battery_info(&self) -> TResult<Value> {
        Ok(battery_from_dir(Path::new("/sys/class/power_supply")))
    }

    #[cfg(not(target_os = "android"))]
    pub(crate) async fn window_list(&self) -> TResult<Value> {
        if which("wmctrl").is_none() {
            return err("window_list_unavailable");
        }
        let out = capture(&["wmctrl", "-l"], None, Duration::from_secs(5)).await?;
        if !out.ok {
            return err("window_list_unavailable");
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut windows = Vec::new();
        for line in text.lines().take(100) {
            let mut parts = line.splitn(4, char::is_whitespace);
            let id = parts.next().unwrap_or("");
            let desktop = parts
                .next()
                .and_then(|s| s.trim().parse::<i64>().ok())
                .unwrap_or(-1);
            let _host = parts.next();
            let title = parts.next().unwrap_or("").trim();
            if !id.is_empty() {
                windows.push(json!({"id": id, "desktop": desktop, "title": title}));
            }
        }
        // wmctrl sees X11/XWayland windows; native Wayland windows are not
        // enumerable without compositor scripting (see UNKNOWNS.md).
        Ok(json!({"windows": windows, "count": windows.len(), "source": "wmctrl"}))
    }

    pub(crate) async fn docker_list(&self, p: &Map<String, Value>) -> TResult<Value> {
        if which("docker").is_none() {
            return err("docker_unavailable");
        }
        let limit = (opt_u64(p, "limit").unwrap_or(50)).clamp(1, 100) as usize;
        let mut argv = vec!["docker", "ps", "--format", "{{json .}}"];
        if opt_bool(p, "all") {
            argv.push("-a");
        }
        let out = capture(&argv, None, Duration::from_secs(15)).await?;
        if !out.ok {
            return err("docker_unavailable");
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut containers = Vec::new();
        for line in text.lines().take(limit) {
            if let Ok(v) = serde_json::from_str::<Value>(line) {
                containers.push(json!({
                    "id": v["ID"], "names": v["Names"], "image": v["Image"],
                    "status": v["Status"], "state": v["State"], "ports": v["Ports"],
                }));
            }
        }
        Ok(json!({"containers": containers, "count": containers.len()}))
    }
}

// -- Android / Termux backends -------------------------------------------
//
// Termux has no systemd, journald, wmctrl or GNU df. These impls keep the
// same command names and JSON keys while binding to the tools the device
// actually has (runit, svlogd, logcat, toybox df, Termux:API).

/// Self unit name under runit (matches `host::autostart_install`).
#[cfg(target_os = "android")]
pub(crate) const ANDROID_SERVICE_NAME: &str = "muse-cli-bridge";

/// Validate a runit service name. A trailing `.service` is accepted and
/// stripped so systemd-shaped callers keep working. No slashes, no `..`,
/// no leading `-`/`.`.
#[cfg(target_os = "android")]
pub(crate) fn valid_runit_unit(raw: &str) -> TResult<String> {
    let mut name = raw.trim();
    if let Some(stripped) = name.strip_suffix(".service") {
        name = stripped;
    }
    if name.is_empty()
        || name.len() > 128
        || name.starts_with('-')
        || name.starts_with('.')
        || name.contains("..")
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_.@:".contains(c))
    {
        return err("invalid_params");
    }
    Ok(name.to_string())
}

#[cfg(target_os = "android")]
fn tail_lines(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().collect();
    let start = all.len().saturating_sub(lines);
    let mut out = all[start..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

#[cfg(target_os = "android")]
fn unescape_mount(s: &str) -> String {
    let chars: Vec<char> = s.chars().collect();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '\\'
            && i + 3 < chars.len()
            && chars[i + 1..=i + 3]
                .iter()
                .all(|c| ('0'..='7').contains(c))
        {
            let v = chars[i + 1..=i + 3]
                .iter()
                .fold(0u32, |acc, c| acc * 8 + (*c as u32 - '0' as u32));
            if let Some(ch) = char::from_u32(v) {
                out.push(ch);
                i += 4;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

/// /proc/mounts indexed by mount point and by source device; toybox `df`
/// reports the device (e.g. /dev/block/dm-57) where the target differs.
#[cfg(target_os = "android")]
fn mount_fstypes() -> (
    std::collections::HashMap<String, String>,
    std::collections::HashMap<String, String>,
) {
    let mut by_target = std::collections::HashMap::new();
    let mut by_source = std::collections::HashMap::new();
    let raw = fs::read_to_string("/proc/mounts").unwrap_or_default();
    for line in raw.lines() {
        let mut parts = line.split_whitespace();
        let (Some(source), Some(target), Some(fstype)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let source = unescape_mount(source);
        let target = unescape_mount(target);
        by_target.entry(target).or_insert_with(|| fstype.to_string());
        by_source.entry(source).or_insert_with(|| fstype.to_string());
    }
    (by_target, by_source)
}

#[cfg(target_os = "android")]
impl DeviceTools {
    pub(crate) async fn service_status(&self, p: &Map<String, Value>) -> TResult<Value> {
        let unit = valid_runit_unit(req_str(p, "unit")?)?;
        let dir = super::system::android_prefix()
            .join("var/service")
            .join(&unit);
        let mut fields = Map::new();
        fields.insert("Id".into(), json!(unit));
        fields.insert("ExecMainStatus".into(), json!(0));
        if !dir.is_dir() {
            fields.insert("LoadState".into(), json!("not-found"));
            fields.insert("ActiveState".into(), json!("inactive"));
            fields.insert("SubState".into(), json!("dead"));
            fields.insert("UnitFileState".into(), json!("not-found"));
            fields.insert("MainPID".into(), json!(0));
            return Ok(json!({"unit": unit, "scope": "user", "manager": "runit",
                "fields": fields}));
        }
        fields.insert("LoadState".into(), json!("loaded"));
        fields.insert(
            "UnitFileState".into(),
            json!(if dir.join("down").exists() {
                "disabled"
            } else {
                "enabled"
            }),
        );
        let sv = which("sv").ok_or(ToolError("runit_unavailable"))?;
        let dir_str = dir.display().to_string();
        let out = capture(&[&sv, "status", &dir_str], None, Duration::from_secs(10)).await?;
        let text = String::from_utf8_lossy(&out.stdout);
        let mut active = "inactive";
        let mut sub = "dead";
        let mut pid: u64 = 0;
        for line in text.lines() {
            let line = line.trim();
            // `run: <dir>: (pid N) 12s; run: log: (pid M) 12s`
            if line.starts_with("run:") {
                active = "active";
                sub = "running";
                if pid == 0 {
                    if let Some(after) = line.split("(pid ").nth(1) {
                        pid = after
                            .split(')')
                            .next()
                            .and_then(|s| s.trim().parse::<u64>().ok())
                            .unwrap_or(0);
                    }
                }
            } else if line.starts_with("finish:") {
                active = "inactive";
                sub = "exited";
            } else if line.starts_with("down:") {
                active = "inactive";
                sub = "dead";
            }
        }
        fields.insert("ActiveState".into(), json!(active));
        fields.insert("SubState".into(), json!(sub));
        fields.insert("MainPID".into(), json!(pid));
        Ok(json!({"unit": unit, "scope": "user", "manager": "runit", "fields": fields}))
    }

    pub(crate) async fn service_restart(&self, p: &Map<String, Value>) -> TResult<Value> {
        let unit = valid_runit_unit(req_str(p, "unit")?)?;
        if unit == ANDROID_SERVICE_NAME {
            // Restarting our own daemon mid-invoke would drop the result.
            return err("self_restart_refused");
        }
        let dir = super::system::android_prefix()
            .join("var/service")
            .join(&unit);
        if !dir.is_dir() || dir.join("down").exists() {
            return err("restart_failed");
        }
        let sv = which("sv").ok_or(ToolError("runit_unavailable"))?;
        let dir_str = dir.display().to_string();
        let out = capture(
            &[&sv, "-w", "10", "restart", &dir_str],
            None,
            Duration::from_secs(25),
        )
        .await?;
        if !out.ok {
            return err("restart_failed");
        }
        let status = self.service_status(p).await?;
        Ok(json!({"unit": unit, "restarted": true, "manager": "runit",
            "status": status["fields"]}))
    }

    pub(crate) async fn journal_tail(&self, p: &Map<String, Value>) -> TResult<Value> {
        let unit = match opt_str(p, "unit") {
            Some(raw) => Some(valid_runit_unit(raw)?),
            None => None,
        };
        if let Some(priority) = opt_str(p, "priority") {
            const LEVELS: [&str; 8] = [
                "emerg", "alert", "crit", "err", "warning", "notice", "info", "debug",
            ];
            if !LEVELS.contains(&priority) {
                return err("invalid_params");
            }
        }
        let lines = opt_u64(p, "lines").unwrap_or(50).clamp(1, 200) as usize;
        let mut text = String::new();
        let mut source = "logcat";
        if let Some(unit) = &unit {
            let log = super::system::android_prefix()
                .join("var/log/sv")
                .join(unit)
                .join("current");
            if let Ok(raw) = fs::read(&log) {
                let raw = String::from_utf8_lossy(&raw);
                text = tail_lines(&raw, lines);
                source = "svlogd";
            }
        }
        if source == "logcat" {
            if which("logcat").is_none() {
                return err("journal_unavailable");
            }
            let count = lines.to_string();
            let out = capture(&["logcat", "-d", "-t", &count], None, Duration::from_secs(10))
                .await?;
            if !out.ok && out.stdout.is_empty() {
                return err("journal_unavailable");
            }
            let raw = String::from_utf8_lossy(&out.stdout);
            text = tail_lines(&raw, lines);
        }
        const CAP: usize = 60_000;
        let truncated = text.len() > CAP;
        let tail = if truncated {
            let start = text.len() - CAP;
            let start = (start..text.len())
                .find(|i| text.is_char_boundary(*i))
                .unwrap_or(text.len());
            text[start..].to_string()
        } else {
            text
        };
        Ok(json!({"text": tail, "truncated": truncated,
                  "unit": unit, "source": source}))
    }

    pub(crate) async fn disk_info(&self, p: &Map<String, Value>) -> TResult<Value> {
        if which("df").is_none() {
            return err("df_unavailable");
        }
        let all = opt_bool(p, "all");
        let mut argv: Vec<String> = vec!["df".into(), "-P".into(), "-k".into()];
        if !all {
            let path = match opt_str(p, "path") {
                Some(raw) => self.resolve(raw)?,
                None => self.primary_root(),
            };
            argv.push(path.display().to_string());
        }
        let refs: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
        let out = capture(&refs, None, Duration::from_secs(10)).await?;
        if !out.ok {
            return err("df_unavailable");
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let (by_target, by_source) = mount_fstypes();
        let mut filesystems = Vec::new();
        for line in text.lines().skip(1).take(100) {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 6 {
                continue;
            }
            let target = parts[5..].join(" ");
            let fstype = by_target
                .get(&target)
                .or_else(|| by_source.get(parts[0]))
                .cloned()
                .unwrap_or_default();
            if all
                && (["tmpfs", "devtmpfs", "squashfs", "overlay"].contains(&fstype.as_str())
                    || target.starts_with("/apex")
                    || target.starts_with("/bootstrap-apex"))
            {
                continue;
            }
            let num = |i: usize| parts[i].parse::<u64>().unwrap_or(0);
            let kb = num(1) * 1024;
            filesystems.push(json!({
                "source": parts[0], "fstype": fstype,
                "size_bytes": kb, "used_bytes": num(2) * 1024,
                "avail_bytes": num(3) * 1024,
                "used_percent": parts[4].trim_end_matches('%').parse::<u64>().unwrap_or(0),
                "target": target,
            }));
        }
        Ok(json!({"filesystems": filesystems, "count": filesystems.len()}))
    }

    pub(crate) async fn battery_info(&self) -> TResult<Value> {
        if which("termux-battery-status").is_some() {
            if let Ok(out) =
                capture(&["termux-battery-status"], None, Duration::from_secs(8)).await
            {
                if out.ok {
                    if let Ok(v) = serde_json::from_slice::<Value>(&out.stdout) {
                        if v.is_object() && v.get("error").is_none() {
                            let voltage_mv = v.get("voltage").and_then(|x| x.as_f64());
                            let current_ua = v.get("current").and_then(|x| x.as_f64());
                            let row = json!({
                                "name": "android",
                                "capacity_percent": v.get("percentage").cloned().unwrap_or(Value::Null),
                                "status": v.get("status").cloned().unwrap_or(Value::Null),
                                "charge_now": Value::Null,
                                "charge_full": Value::Null,
                                "energy_now": Value::Null,
                                "energy_full": Value::Null,
                                "temperature_c": v.get("temperature").cloned().unwrap_or(Value::Null),
                                "voltage_mv": voltage_mv,
                                "voltage_v": voltage_mv.map(|mv| mv / 1000.0),
                                "current_ma": current_ua.map(|ua| ua / 1000.0),
                                "plugged": v.get("plugged").cloned().unwrap_or(Value::Null),
                                "health": v.get("health").cloned().unwrap_or(Value::Null),
                                "technology": v.get("technology").cloned().unwrap_or(Value::Null),
                            });
                            let present = v
                                .get("present")
                                .and_then(|x| x.as_bool())
                                .unwrap_or_else(|| v.get("percentage").is_some());
                            return Ok(json!({
                                "present": present,
                                "batteries": [row],
                                "source": "termux-battery-status",
                            }));
                        }
                    }
                }
            }
        }
        // Sysfs is usually denied to untrusted apps; present:false is the
        // honest answer when neither source works.
        let mut v = battery_from_dir(Path::new("/sys/class/power_supply"));
        v["source"] = json!("sysfs");
        Ok(v)
    }

    pub(crate) async fn window_list(&self) -> TResult<Value> {
        if which("dumpsys").is_none() {
            return err("window_list_unavailable");
        }
        let out = capture(&["dumpsys", "window"], None, Duration::from_secs(8)).await?;
        if !out.ok || out.stdout.is_empty() {
            return err("window_list_unavailable");
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let mut windows: Vec<Value> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for line in text.lines() {
            for (key, source) in [("mCurrentFocus=", "focus"), ("mFocusedApp=", "app")] {
                if let Some(rest) = line.split(key).nth(1) {
                    let title = rest
                        .trim()
                        .trim_end_matches(|c| c == ';' || c == '}')
                        .trim()
                        .to_string();
                    if !title.is_empty()
                        && title != "null"
                        && title != "Window{null}"
                        && !seen.contains(&title)
                    {
                        seen.push(title.clone());
                        windows.push(json!({"id": "", "desktop": -1,
                            "title": title, "source": source}));
                    }
                }
            }
        }
        if windows.is_empty() {
            return err("window_list_unavailable");
        }
        Ok(json!({"windows": windows, "count": windows.len(),
            "source": "dumpsys-window"}))
    }
}

/// Battery state from a power_supply sysfs dir (injectable for tests).
/// Desktops have no Battery entry: `present: false` is the honest answer.
pub(crate) fn battery_from_dir(dir: &Path) -> Value {
    let mut batteries = Vec::new();
    if let Ok(entries) = fs::read_dir(dir) {
        let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        paths.sort();
        for path in paths {
            let read = |name: &str| {
                fs::read_to_string(path.join(name))
                    .map(|s| s.trim().to_string())
                    .unwrap_or_default()
            };
            if read("type") != "Battery" {
                continue;
            }
            let num = |name: &str| read(name).parse::<u64>().ok();
            batteries.push(json!({
                "name": path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                "capacity_percent": num("capacity"),
                "status": read("status"),
                "charge_now": num("charge_now"),
                "charge_full": num("charge_full"),
                "energy_now": num("energy_now"),
                "energy_full": num("energy_full"),
            }));
        }
    }
    json!({"present": !batteries.is_empty(), "batteries": batteries})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unit_validation() {
        assert_eq!(valid_unit("foo").unwrap(), "foo.service");
        assert_eq!(valid_unit("foo.timer").unwrap(), "foo.timer");
        assert_eq!(valid_unit("a@b.service").unwrap(), "a@b.service");
        for bad in ["", "-rf", "../x", "a/b", "a.service;rm", "a.unknown", "a b"] {
            assert!(valid_unit(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn battery_parses_sysfs_and_reports_absent() {
        let dir = std::env::temp_dir().join(format!("battery-test-{}", std::process::id()));
        let bat = dir.join("BAT0");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&bat).unwrap();
        fs::write(bat.join("type"), "Battery\n").unwrap();
        fs::write(bat.join("capacity"), "87\n").unwrap();
        fs::write(bat.join("status"), "Discharging\n").unwrap();
        let v = battery_from_dir(&dir);
        assert_eq!(v["present"], true);
        assert_eq!(v["batteries"][0]["capacity_percent"], 87);
        assert_eq!(battery_from_dir(&dir.join("nope"))["present"], false);
        let _ = fs::remove_dir_all(&dir);
    }
}
