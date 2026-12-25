//! CDP engine: chat/media through a local muse-bridge HTTP service.

use std::collections::BTreeSet;

use async_trait::async_trait;
use bridge_core::models::ChunkStream;
use bridge_core::{
    discover_credentials, ChatRequest, Chunk, ChunkKind, Engine, Health, HealthStatus,
};
use futures::StreamExt;
use serde_json::{json, Value};

pub struct CdpEngine {
    base_url: String,
    client: reqwest::Client,
}

impl CdpEngine {
    pub fn new() -> Self {
        let port = std::env::var("MUSE_BRIDGE_PORT").unwrap_or_else(|_| "18610".into());
        Self::with_base(&format!("http://127.0.0.1:{port}"))
    }
    pub fn with_base(base_url: &str) -> Self {
        bridge_core::install_tls_crypto_provider();
        Self {
            base_url: base_url.trim_end_matches('/').to_string(),
            client: reqwest::Client::new(),
        }
    }
    pub async fn generate_image(&self, prompt: &str) -> Result<Value, String> {
        self.post_json("/v1/images/generations", json!({"prompt": prompt}))
            .await
    }
    pub async fn generate_video(&self, prompt: &str) -> Result<Value, String> {
        self.post_json("/v1/videos", json!({"prompt": prompt}))
            .await
    }
    async fn post_json(&self, path: &str, body: Value) -> Result<Value, String> {
        let resp = self
            .client
            .post(format!("{}{path}", self.base_url))
            .json(&body)
            .send()
            .await
            .map_err(|_| "cdp_unavailable".to_string())?;
        if !resp.status().is_success() {
            return Err("cdp_unavailable".into());
        }
        resp.json().await.map_err(|_| "cdp_unavailable".to_string())
    }
}
impl Default for CdpEngine {
    fn default() -> Self {
        Self::new()
    }
}

pub fn chunks_from_event(event: &Value) -> Vec<Chunk> {
    let mut out = Vec::new();
    if let Some(choices) = event.get("choices").and_then(|v| v.as_array()) {
        for choice in choices {
            if let Some(delta) = choice.get("delta") {
                if let Some(text) = delta.get("content").and_then(|v| v.as_str()) {
                    if !text.is_empty() {
                        out.push(Chunk::text_delta(text));
                    }
                }
                if let Some(calls) = delta.get("tool_calls") {
                    out.push(
                        Chunk::new(ChunkKind::ToolCall).with_data(json!({"tool_calls": calls})),
                    );
                }
            }
            if choice
                .get("finish_reason")
                .map(|v| !v.is_null())
                .unwrap_or(false)
            {
                out.push(Chunk::final_text(""));
            }
        }
    }
    if let Some(usage) = event.get("usage") {
        if !usage.is_null() {
            out.push(Chunk::new(ChunkKind::Usage).with_data(usage.clone()));
        }
    }
    if event.get("error").map(|v| !v.is_null()).unwrap_or(false) {
        out.push(Chunk::new(ChunkKind::Error).with_data(json!({"status": 502})));
    }
    out
}

#[async_trait]
impl Engine for CdpEngine {
    fn name(&self) -> &str {
        "cdp"
    }
    fn capabilities(&self) -> BTreeSet<String> {
        ["chat", "image", "video", "multi_account"]
            .iter()
            .map(|s| s.to_string())
            .collect()
    }
    async fn health(&self) -> Health {
        let cred = discover_credentials()
            .into_iter()
            .find(|c| c.name() == "cdp");
        match cred {
            Some(c) if c.present && c.mode_ok => Health::ok(),
            Some(c) if c.present => Health::with_detail(
                HealthStatus::Degraded,
                "accounts.json has loose permissions; chmod 0600 and retry",
            ),
            _ => Health::with_detail(
                HealthStatus::Degraded,
                "no accounts configured; log in via the muse-bridge dashboard",
            ),
        }
    }
    fn chat(&self, req: ChatRequest) -> ChunkStream {
        let base = self.base_url.clone();
        let client = self.client.clone();
        let stream = futures::stream::once(async move {
            let mut body = json!({"messages": req.messages, "stream": req.stream});
            if let Some(model) = &req.model {
                body["model"] = json!(model);
            }
            if let Some(tools) = &req.tools {
                body["tools"] = json!(tools);
            }
            let resp = client
                .post(format!("{base}/v1/chat/completions"))
                .json(&body)
                .send()
                .await;
            match resp {
                Ok(r) if r.status().is_success() => {
                    let text = r.text().await.unwrap_or_default();
                    let mut chunks = Vec::new();
                    let mut saw_final = false;
                    for line in text.lines() {
                        let Some(payload) = line.strip_prefix("data:") else {
                            continue;
                        };
                        let payload = payload.trim();
                        if payload == "[DONE]" {
                            continue;
                        }
                        if let Ok(event) = serde_json::from_str::<Value>(payload) {
                            for chunk in chunks_from_event(&event) {
                                if chunk.kind == ChunkKind::Final {
                                    saw_final = true;
                                }
                                chunks.push(Ok(chunk));
                            }
                        }
                    }
                    if !saw_final {
                        chunks.push(Ok(Chunk::final_text("")));
                    }
                    futures::stream::iter(chunks)
                }
                _ => futures::stream::iter(vec![Ok(
                    Chunk::new(ChunkKind::Error).with_data(json!({"status": 502}))
                )]),
            }
        })
        .flatten();
        Box::pin(stream)
    }
}
