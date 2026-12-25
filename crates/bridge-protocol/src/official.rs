//! Official engine: spawn `muse exec --json`, stream MSP chunks.

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Mutex;

use async_trait::async_trait;
use bridge_core::models::ChunkStream;
use bridge_core::{
    discover_credentials, BridgeError, ChatRequest, Chunk, ChunkKind, Engine, Health, HealthStatus,
};
use futures::StreamExt;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};

use crate::msp::parse_event;

pub struct OfficialEngine {
    muse_bin: String,
    provider: String,
    auth_path: PathBuf,
    child: Mutex<Option<Child>>,
}

impl OfficialEngine {
    pub fn new() -> Self {
        let auth_path = discover_credentials()
            .into_iter()
            .find(|c| c.name() == "official")
            .map(|c| c.path)
            .unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_default()
                    .join(".config/muse/auth.json")
            });
        Self {
            muse_bin: "muse".into(),
            provider: "meta".into(),
            auth_path,
            child: Mutex::new(None),
        }
    }
    pub fn with_bin(muse_bin: &str, auth_path: PathBuf) -> Self {
        Self {
            muse_bin: muse_bin.into(),
            provider: "meta".into(),
            auth_path,
            child: Mutex::new(None),
        }
    }
    fn argv(&self, req: &ChatRequest) -> Vec<String> {
        let mut argv = vec![
            self.muse_bin.clone(),
            "exec".into(),
            "--json".into(),
            "--provider".into(),
            self.provider.clone(),
        ];
        if let Some(model) = &req.model {
            argv.push("--model".into());
            argv.push(model.clone());
        }
        if let Some(ws) = &req.workspace {
            argv.push("--workspace".into());
            argv.push(ws.clone());
        }
        argv.push(prompt_from(req));
        argv
    }
}
impl Default for OfficialEngine {
    fn default() -> Self {
        Self::new()
    }
}

pub fn prompt_from(req: &ChatRequest) -> String {
    for message in req.messages.iter().rev() {
        if message.get("role").and_then(|v| v.as_str()) != Some("user") {
            continue;
        }
        match message.get("content") {
            Some(serde_json::Value::String(s)) => return s.clone(),
            Some(serde_json::Value::Array(parts)) => {
                let texts: Vec<String> = parts
                    .iter()
                    .filter_map(|p| {
                        p.as_str().map(|s| s.to_string()).or_else(|| {
                            p.get("text")
                                .and_then(|t| t.as_str())
                                .map(|s| s.to_string())
                        })
                    })
                    .collect();
                return texts.join("\n");
            }
            _ => {}
        }
    }
    String::new()
}

fn which(name: &str) -> bool {
    if name.contains('/') {
        return PathBuf::from(name).exists();
    }
    std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).any(|d| d.join(name).is_file()))
        .unwrap_or(false)
}

#[async_trait]
impl Engine for OfficialEngine {
    fn name(&self) -> &str {
        "official"
    }
    fn capabilities(&self) -> BTreeSet<String> {
        ["code", "chat"].iter().map(|s| s.to_string()).collect()
    }
    async fn health(&self) -> Health {
        if !which(&self.muse_bin) {
            return Health::with_detail(HealthStatus::Unavailable, "muse CLI binary not found");
        }
        if !self.auth_path.exists() {
            return Health::with_detail(HealthStatus::MissingAuth, "run: muse login");
        }
        let mode_ok = discover_credentials()
            .into_iter()
            .find(|c| c.name() == "official")
            .map(|c| c.mode_ok)
            .unwrap_or(false);
        if !mode_ok {
            return Health::with_detail(
                HealthStatus::Degraded,
                "auth.json has loose permissions; chmod 0600 and retry",
            );
        }
        Health::ok()
    }
    fn chat(&self, req: ChatRequest) -> ChunkStream {
        let argv = self.argv(&req);
        let stream = async_stream(argv);
        Box::pin(stream)
    }
    async fn close(&self) {
        let child = self.child.lock().unwrap().take();
        if let Some(mut child) = child {
            let _ = child.start_kill();
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
        }
    }
}

fn async_stream(
    argv: Vec<String>,
) -> impl futures::Stream<Item = Result<Chunk, BridgeError>> + Send {
    futures::stream::unfold(
        (
            argv,
            None::<BufReader<tokio::process::ChildStdout>>,
            None::<Child>,
            false,
        ),
        |(argv, reader, child, done)| async move {
            if done {
                return None;
            }
            let (mut reader, mut child) = match (reader, child) {
                (Some(r), Some(c)) => (r, c),
                _ => {
                    let spawned = Command::new(&argv[0])
                        .args(&argv[1..])
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .stdin(Stdio::null())
                        .spawn();
                    match spawned {
                        Ok(mut c) => {
                            let stdout = c.stdout.take().unwrap();
                            (BufReader::new(stdout), c)
                        }
                        Err(_) => {
                            let chunk =
                                Chunk::new(ChunkKind::Error).with_data(json!({"exit_code": -1}));
                            return Some((Ok(chunk), (argv, None, None, true)));
                        }
                    }
                }
            };
            loop {
                let mut line = String::new();
                match reader.read_line(&mut line).await {
                    Ok(0) | Err(_) => {
                        let code = child.wait().await.ok().and_then(|s| s.code()).unwrap_or(-1);
                        if code != 0 {
                            let chunk =
                                Chunk::new(ChunkKind::Error).with_data(json!({"exit_code": code}));
                            return Some((Ok(chunk), (argv, None, None, true)));
                        }
                        return None;
                    }
                    Ok(_) => {
                        if let Some(chunk) = parse_event(line.trim()) {
                            return Some((Ok(chunk), (argv, Some(reader), Some(child), false)));
                        }
                    }
                }
            }
        },
    )
}

pub fn collect_chunks(stream: ChunkStream) -> impl std::future::Future<Output = Vec<Chunk>> {
    async move { stream.filter_map(|r| async move { r.ok() }).collect().await }
}
