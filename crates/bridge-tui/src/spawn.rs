//! Spawn the bridge binary as a child process (`spawnPythonBridge`).

use crate::protocol::BridgeError;
use crate::transport::{redact_stderr, Transport, TransportEvent, MAX_LINE_BYTES};
use async_trait::async_trait;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

/// How to launch the bridge child. Program + args are fully configurable
/// so the TUI can point at the Rust binary, the legacy Python module, or
/// a test harness without code changes.
#[derive(Debug, Clone)]
pub struct BridgeSpawnConfig {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    /// Append redacted child stderr here; `None` drains and discards it.
    pub stderr_log: Option<PathBuf>,
}

impl Default for BridgeSpawnConfig {
    fn default() -> Self {
        BridgeSpawnConfig {
            program: std::env::var("MUSE_CLI_BRIDGE_BIN")
                .unwrap_or_else(|_| "muse-cli-bridge".to_string()),
            // The Rust binary's hidden JSON-lines bridge subcommand
            // (`muse-cli-bridge bridge`, 53 methods over stdio).
            args: vec!["bridge".to_string()],
            env: Vec::new(),
            cwd: None,
            stderr_log: Some(default_log_path()),
        }
    }
}

impl BridgeSpawnConfig {
    /// Legacy parity: `python3 -m muse_cli_bridge [--demo]`.
    /// `MUSE_CLI_PYTHON` wins over plain `python3`.
    pub fn python_bridge(demo: bool) -> Self {
        let mut args = vec!["-m".to_string(), "muse_cli_bridge".to_string()];
        if demo {
            args.push("--demo".to_string());
        }
        BridgeSpawnConfig {
            program: std::env::var("MUSE_CLI_PYTHON").unwrap_or_else(|_| "python3".to_string()),
            args,
            env: vec![
                ("PYTHONUNBUFFERED".to_string(), "1".to_string()),
                ("PYTHONIOENCODING".to_string(), "utf-8".to_string()),
            ],
            cwd: None,
            stderr_log: Some(default_log_path()),
        }
    }
}

pub fn default_log_path() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join(".config").join("muse-cli").join("tui.log")
}

pub struct SpawnTransport {
    stdin: tokio::sync::Mutex<Option<tokio::process::ChildStdin>>,
    child: tokio::sync::Mutex<Option<tokio::process::Child>>,
    receiver: Mutex<Option<mpsc::UnboundedReceiver<TransportEvent>>>,
}

impl SpawnTransport {
    /// Spawn the child and start stdout/stderr readers. A failed spawn
    /// yields a transport that immediately reports `Closed(1)`, so the UI
    /// lands on the fatal splash instead of hanging (`deadTransport`).
    pub fn spawn(config: &BridgeSpawnConfig) -> Arc<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let mut command = tokio::process::Command::new(&config.program);
        command
            .args(&config.args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        for (key, value) in &config.env {
            command.env(key, value);
        }
        if let Some(cwd) = &config.cwd {
            command.current_dir(cwd);
        }
        match command.spawn() {
            Ok(mut child) => {
                let stdin = child.stdin.take();
                if let Some(stdout) = child.stdout.take() {
                    tokio::spawn(read_stdout(stdout, tx.clone()));
                }
                if let Some(stderr) = child.stderr.take() {
                    tokio::spawn(read_stderr(stderr, config.stderr_log.clone()));
                }
                Arc::new(SpawnTransport {
                    stdin: tokio::sync::Mutex::new(stdin),
                    child: tokio::sync::Mutex::new(Some(child)),
                    receiver: Mutex::new(Some(rx)),
                })
            }
            Err(error) => {
                if let Some(log) = &config.stderr_log {
                    append_log(
                        log,
                        &format!("bridge spawn failed: {}", redact_stderr(&error.to_string())),
                    );
                }
                let _ = tx.send(TransportEvent::Closed(Some(1)));
                Arc::new(SpawnTransport {
                    stdin: tokio::sync::Mutex::new(None),
                    child: tokio::sync::Mutex::new(None),
                    receiver: Mutex::new(Some(rx)),
                })
            }
        }
    }
}

async fn read_stdout(
    stdout: tokio::process::ChildStdout,
    tx: mpsc::UnboundedSender<TransportEvent>,
) {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if buf.len() > MAX_LINE_BYTES {
                    continue; // runaway line: drop it, keep reading
                }
                let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                if !line.is_empty() && tx.send(TransportEvent::Line(line)).is_err() {
                    return;
                }
            }
        }
    }
    let _ = tx.send(TransportEvent::Closed(None));
}

async fn read_stderr(stderr: tokio::process::ChildStderr, log: Option<PathBuf>) {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                // Drain always (a chatty child must not block on a full
                // pipe); log only the redacted form.
                if let Some(log) = &log {
                    let line = String::from_utf8_lossy(&buf).trim_end().to_string();
                    if !line.is_empty() {
                        append_log(log, &redact_stderr(&line));
                    }
                }
            }
        }
    }
}

fn append_log(path: &PathBuf, line: &str) {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(file, "{line}");
    }
}

#[async_trait]
impl Transport for SpawnTransport {
    async fn send_line(&self, line: String) -> Result<(), BridgeError> {
        let mut guard = self.stdin.lock().await;
        match guard.as_mut() {
            Some(stdin) => {
                let mut frame = line.into_bytes();
                frame.push(b'\n');
                stdin
                    .write_all(&frame)
                    .await
                    .map_err(|_| BridgeError::stopped())?;
                stdin.flush().await.map_err(|_| BridgeError::stopped())
            }
            None => Err(BridgeError::stopped()),
        }
    }

    fn take_receiver(&self) -> Option<mpsc::UnboundedReceiver<TransportEvent>> {
        self.receiver.lock().unwrap().take()
    }

    async fn close(&self) {
        {
            let mut guard = self.stdin.lock().await;
            *guard = None; // EOF lets the child exit on its own
        }
        let mut child_guard = self.child.lock().await;
        if let Some(child) = child_guard.as_mut() {
            if tokio::time::timeout(Duration::from_millis(1500), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
            }
        }
        *child_guard = None;
    }
}
