//! system.run (safe forms + approved shell + PTY + background) and shell.*

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::files::compress_output;
use super::*;

fn split_simple(cmd: &str) -> Option<Vec<String>> {
    if cmd.chars().any(|c| ";|&$`><\n\r".contains(c)) {
        return None;
    }
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    for c in cmd.chars() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(c),
        }
    }
    if quote.is_some() {
        return None;
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

impl DeviceTools {
    fn run_cwd(&self, p: &Map<String, Value>) -> TResult<PathBuf> {
        match opt_str(p, "cwd") {
            Some(r) => self.resolve(r),
            None => Ok(self.roots[0].clone()),
        }
    }

    /// Exact read-only forms that run argv-form without approval.
    pub(crate) fn safe_command(&self, cmd: &str, p: &Map<String, Value>) -> Option<Vec<String>> {
        let argv = split_simple(cmd.trim())?;
        let cwd = self.run_cwd(p).ok()?;
        let in_root = |raw: &str| -> Option<String> {
            let path = if std::path::Path::new(raw).is_absolute() {
                self.resolve(raw).ok()?
            } else {
                self.resolve(&cwd.join(raw).display().to_string()).ok()?
            };
            Some(path.display().to_string())
        };
        match argv[0].as_str() {
            "pwd" if argv.len() == 1 => Some(argv),
            "id" | "nproc" if argv.len() == 1 => Some(argv),
            "ss" if argv.len() == 2 && argv[1] == "-tln" => Some(argv),
            "ls" => {
                let mut out = vec!["ls".to_string()];
                for a in &argv[1..] {
                    if ["-la", "-l", "-a"].contains(&a.as_str()) {
                        out.push(a.clone());
                    } else {
                        out.push(in_root(a)?);
                    }
                }
                Some(out)
            }
            "cat" | "wc" | "head" | "tail" if argv.len() >= 2 => {
                let mut out = vec![argv[0].clone()];
                for a in &argv[1..] {
                    if a.starts_with('-') {
                        if argv[0] == "cat" {
                            return None;
                        }
                        out.push(a.clone());
                    } else {
                        out.push(in_root(a)?);
                    }
                }
                Some(out)
            }
            "git" => {
                let rest: Vec<&str> = argv[1..].iter().map(|s| s.as_str()).collect();
                let ok = matches!(
                    rest.as_slice(),
                    ["status"]
                        | ["status", "--short"]
                        | ["diff", "--stat"]
                        | ["branch", "--show-current"]
                        | ["log", "--oneline", ..]
                        | ["rev-parse", "--short", "HEAD"]
                );
                if !ok {
                    return None;
                }
                let mut out = vec![
                    "git".into(),
                    "-c".into(),
                    "core.fsmonitor=false".into(),
                    "-c".into(),
                    "core.pager=cat".into(),
                ];
                out.extend(argv[1..].iter().cloned());
                Some(out)
            }
            "rg" if argv.len() >= 2 => {
                let mut out = vec!["rg".to_string()];
                for (i, a) in argv[1..].iter().enumerate() {
                    if i == 0 || a.starts_with('-') {
                        out.push(a.clone());
                    } else {
                        out.push(in_root(a)?);
                    }
                }
                Some(out)
            }
            _ => None,
        }
    }

    pub(crate) async fn system_run(&self, p: &Map<String, Value>) -> TResult<Value> {
        let command = req_str(p, "command")?;
        if command.len() > 8192 {
            return err("command_too_large");
        }
        let cwd = self.run_cwd(p)?;
        let timeout_s = p
            .get("timeout_s")
            .and_then(|v| v.as_f64())
            .or_else(|| opt_u64(p, "timeout_ms").map(|ms| ms as f64 / 1000.0))
            .unwrap_or(120.0)
            .clamp(0.1, 600.0);
        if opt_bool(p, "background") {
            return self.spawn_background(command, cwd, opt_bool(p, "pty"));
        }
        if opt_bool(p, "pty") {
            return self.run_pty(command, cwd, timeout_s).await;
        }
        if let Some(argv) = self.safe_command(command, p) {
            let refs: Vec<&str> = argv.iter().map(|s| s.as_str()).collect();
            let mut v = self
                .run_argv(&refs, &cwd, Duration::from_secs_f64(timeout_s))
                .await?;
            v["killed"] = json!(false);
            return Ok(v);
        }
        let out = tokio::time::timeout(
            Duration::from_secs_f64(timeout_s),
            tokio::process::Command::new("sh")
                .arg("-c")
                .arg(command)
                .current_dir(&cwd)
                .stdin(Stdio::null())
                .output(),
        )
        .await;
        match out {
            Err(_) => Ok(
                json!({"exit_code": Value::Null, "ok": false, "killed": true,
                "stdout": "", "stderr": "", "truncated": false, "error": "timeout"}),
            ),
            Ok(Err(_)) => err("spawn_failed"),
            Ok(Ok(out)) => {
                let (stdout, meta) = compress_output(&out.stdout, "stdout");
                Ok(
                    json!({"exit_code": out.status.code(), "ok": out.status.success(),
                    "killed": false, "stdout": stdout,
                    "stderr": compress_output(&out.stderr, "stderr").0,
                    "truncated": out.stdout.len() > MAX_OUTPUT_BYTES || out.stderr.len() > MAX_OUTPUT_BYTES,
                    "output_meta": {"stdout": meta}}),
                )
            }
        }
    }

    fn spawn_background(&self, command: &str, cwd: PathBuf, pty: bool) -> TResult<Value> {
        let mut shells = self.shells.lock().unwrap();
        if shells.values().filter(|s| s.exit_code.is_none()).count() >= MAX_SHELLS {
            return err("too_many_shells");
        }
        let id = format!("bg{}", self.next_shell.fetch_add(1, Ordering::SeqCst));
        let output = Arc::new(Mutex::new(Vec::<u8>::new()));
        if pty {
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize {
                    rows: 40,
                    cols: 160,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|_| ToolError("spawn_failed"))?;
            let mut cmd = portable_pty::CommandBuilder::new("sh");
            cmd.arg("-c");
            cmd.arg(command);
            cmd.cwd(&cwd);
            let mut child = pair
                .slave
                .spawn_command(cmd)
                .map_err(|_| ToolError("spawn_failed"))?;
            let pid = child.process_id();
            let mut reader = pair
                .master
                .try_clone_reader()
                .map_err(|_| ToolError("spawn_failed"))?;
            let writer = pair
                .master
                .take_writer()
                .map_err(|_| ToolError("spawn_failed"))?;
            let out2 = output.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut o = out2.lock().unwrap();
                            let room = SHELL_OUTPUT_CAP.saturating_sub(o.len());
                            o.extend_from_slice(&buf[..n.min(room)]);
                        }
                    }
                }
            });
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            shells.insert(
                id.clone(),
                ShellState {
                    id: id.clone(),
                    command: command.into(),
                    cwd,
                    pid,
                    child: None,
                    stdin: None,
                    pty_writer: Some(writer),
                    output,
                    paused: false,
                    exit_code: None,
                },
            );
        } else {
            let mut child = tokio::process::Command::new("sh")
                .arg("-c")
                .arg(command)
                .current_dir(&cwd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|_| ToolError("spawn_failed"))?;
            let pid = child.id();
            let stdin = child.stdin.take();
            for stream in [
                child
                    .stdout
                    .take()
                    .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
                child
                    .stderr
                    .take()
                    .map(|s| Box::new(s) as Box<dyn tokio::io::AsyncRead + Send + Unpin>),
            ] {
                if let Some(mut s) = stream {
                    let out2 = output.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 8192];
                        loop {
                            match s.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    let mut o = out2.lock().unwrap();
                                    let room = SHELL_OUTPUT_CAP.saturating_sub(o.len());
                                    o.extend_from_slice(&buf[..n.min(room)]);
                                }
                            }
                        }
                    });
                }
            }
            shells.insert(
                id.clone(),
                ShellState {
                    id: id.clone(),
                    command: command.into(),
                    cwd,
                    pid,
                    child: Some(child),
                    stdin,
                    pty_writer: None,
                    output,
                    paused: false,
                    exit_code: None,
                },
            );
        }
        Ok(json!({"shell_id": id, "background": true, "pty": pty}))
    }

    async fn run_pty(&self, command: &str, cwd: PathBuf, timeout_s: f64) -> TResult<Value> {
        let command = command.to_string();
        let joined = tokio::task::spawn_blocking(move || {
            let pair = portable_pty::native_pty_system()
                .openpty(portable_pty::PtySize {
                    rows: 40,
                    cols: 160,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .map_err(|_| ToolError("spawn_failed"))?;
            let mut cmd = portable_pty::CommandBuilder::new("sh");
            cmd.arg("-c");
            cmd.arg(&command);
            cmd.cwd(&cwd);
            let mut child = pair
                .slave
                .spawn_command(cmd)
                .map_err(|_| ToolError("spawn_failed"))?;
            drop(pair.slave);
            let mut reader = pair
                .master
                .try_clone_reader()
                .map_err(|_| ToolError("spawn_failed"))?;
            let output = Arc::new(Mutex::new(Vec::<u8>::new()));
            let out2 = output.clone();
            let reader_thread = std::thread::spawn(move || {
                let mut buf = [0u8; 8192];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let mut o = out2.lock().unwrap();
                            let room = SHELL_OUTPUT_CAP.saturating_sub(o.len());
                            o.extend_from_slice(&buf[..n.min(room)]);
                        }
                    }
                }
            });
            let deadline = std::time::Instant::now() + Duration::from_secs_f64(timeout_s);
            let mut killed = false;
            let status = loop {
                match child.try_wait() {
                    Ok(Some(s)) => break Some(s),
                    Ok(None) if std::time::Instant::now() > deadline => {
                        killed = true;
                        let _ = child.kill();
                        break child.wait().ok();
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                    Err(_) => break None,
                }
            };
            drop(pair.master);
            let _ = reader_thread.join();
            let bytes = output.lock().unwrap().clone();
            Ok::<_, ToolError>((
                status.and_then(|s| s.exit_code().try_into().ok()),
                killed,
                bytes,
            ))
        })
        .await
        .map_err(|_| ToolError("spawn_failed"))??;
        let (code, killed, bytes) = joined;
        Ok(
            json!({"exit_code": code, "ok": code == Some(0), "killed": killed,
            "stdout": compress_output(&bytes, "pty").0, "stderr": "",
            "truncated": bytes.len() > MAX_OUTPUT_BYTES}),
        )
    }

    fn refresh_shells(&self) {
        let mut shells = self.shells.lock().unwrap();
        for s in shells.values_mut() {
            if s.exit_code.is_none() {
                if let Some(child) = s.child.as_mut() {
                    if let Ok(Some(status)) = child.try_wait() {
                        s.exit_code = Some(status.code().unwrap_or(-1));
                    }
                }
            }
        }
    }

    pub(crate) fn shell_list(&self) -> Value {
        self.refresh_shells();
        let shells = self.shells.lock().unwrap();
        let mut list: Vec<Value> = shells
            .values()
            .map(|s| {
                json!({
            "shell_id": s.id, "command": s.command, "cwd": s.cwd.display().to_string(),
            "running": s.exit_code.is_none(), "paused": s.paused, "exit_code": s.exit_code,
            "output_bytes": s.output.lock().unwrap().len()})
            })
            .collect();
        list.sort_by(|a, b| a["shell_id"].as_str().cmp(&b["shell_id"].as_str()));
        json!({"shells": list})
    }

    pub(crate) async fn shell_output(&self, p: &Map<String, Value>) -> TResult<Value> {
        let id = req_str(p, "shell_id")?.to_string();
        let since = opt_u64(p, "since").unwrap_or(0) as usize;
        let wait = p
            .get("wait_s")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0)
            .clamp(0.0, 30.0);
        let deadline = tokio::time::Instant::now() + Duration::from_secs_f64(wait);
        loop {
            self.refresh_shells();
            let (bytes, running, exit) = {
                let shells = self.shells.lock().unwrap();
                let s = shells.get(&id).ok_or(ToolError("unknown_shell"))?;
                let snapshot = (
                    s.output.lock().unwrap().clone(),
                    s.exit_code.is_none(),
                    s.exit_code,
                );
                snapshot
            };
            if bytes.len() > since || !running || tokio::time::Instant::now() >= deadline {
                let chunk = if since < bytes.len() {
                    &bytes[since..]
                } else {
                    &[][..]
                };
                return Ok(
                    json!({"shell_id": id, "output": compress_output(chunk, "shell").0,
                    "next_offset": bytes.len(), "running": running, "exit_code": exit,
                    "truncated": bytes.len() >= SHELL_OUTPUT_CAP}),
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub(crate) async fn shell_write(&self, p: &Map<String, Value>) -> TResult<Value> {
        let id = req_str(p, "shell_id")?.to_string();
        let text = req_str(p, "text")?.to_string();
        let eof = opt_bool(p, "eof");
        let mut stdin = {
            let mut shells = self.shells.lock().unwrap();
            let s = shells.get_mut(&id).ok_or(ToolError("unknown_shell"))?;
            if let Some(w) = s.pty_writer.as_mut() {
                w.write_all(text.as_bytes())
                    .map_err(|_| ToolError("shell_closed"))?;
                let _ = w.flush();
                return Ok(json!({"shell_id": id, "written": text.len()}));
            }
            s.stdin.take().ok_or(ToolError("shell_closed"))?
        };
        stdin
            .write_all(text.as_bytes())
            .await
            .map_err(|_| ToolError("shell_closed"))?;
        stdin.flush().await.ok();
        if !eof {
            let mut shells = self.shells.lock().unwrap();
            if let Some(s) = shells.get_mut(&id) {
                s.stdin = Some(stdin);
            }
        }
        Ok(json!({"shell_id": id, "written": text.len()}))
    }

    pub(crate) fn shell_kill(&self, p: &Map<String, Value>) -> TResult<Value> {
        let id = req_str(p, "shell_id")?;
        let mut shells = self.shells.lock().unwrap();
        let s = shells.get_mut(id).ok_or(ToolError("unknown_shell"))?;
        if let Some(pid) = s.pid {
            unsafe {
                libc_kill(pid as i32, 15);
            }
        }
        if let Some(child) = s.child.as_mut() {
            let _ = child.start_kill();
        }
        Ok(json!({"shell_id": id, "killed": true}))
    }

    pub(crate) fn shell_signal(&self, p: &Map<String, Value>, pause: bool) -> TResult<Value> {
        let id = req_str(p, "shell_id")?;
        let mut shells = self.shells.lock().unwrap();
        let s = shells.get_mut(id).ok_or(ToolError("unknown_shell"))?;
        let pid = s.pid.ok_or(ToolError("unknown_shell"))?;
        unsafe {
            libc_kill(pid as i32, if pause { 19 } else { 18 });
        }
        s.paused = pause;
        Ok(json!({"shell_id": id, "paused": pause}))
    }
}

pub(crate) unsafe fn libc_kill(pid: i32, signal: i32) -> i32 {
    extern "C" {
        fn kill(pid: i32, sig: i32) -> i32;
    }
    kill(pid, signal)
}
