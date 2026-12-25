//! Engine router: ranked choice from bridge-core policy, health probe
//! before each stream, fallback to the next healthy engine (explicit
//! selection is fixed, no fallback, unhealthy = 503 error chunk).

use std::collections::HashMap;
use std::sync::Arc;

use bridge_core::models::ChunkStream;
use bridge_core::routes::RouteDecision;
use bridge_core::{BridgeError, ChatRequest, Chunk, ChunkKind, Engine, HealthStatus};
use futures::StreamExt;
use serde_json::json;

pub struct Router {
    engines: HashMap<String, Arc<dyn Engine>>,
    decision: RouteDecision,
}

impl Router {
    pub fn new(engines: Vec<Arc<dyn Engine>>) -> Self {
        let decision = RouteDecision::canonical();
        Self {
            engines: engines
                .into_iter()
                .map(|e| (e.name().to_string(), e))
                .collect(),
            decision,
        }
    }
    pub fn engine(&self, name: &str) -> Option<Arc<dyn Engine>> {
        self.engines.get(name).cloned()
    }
    pub fn explain(&self, req: &ChatRequest) -> Result<String, BridgeError> {
        self.decision.explain(req)
    }
    pub async fn health_all(&self) -> Vec<(String, bridge_core::Health)> {
        let mut out = Vec::new();
        for name in ["official", "noise", "cdp"] {
            if let Some(engine) = self.engines.get(name) {
                out.push((name.to_string(), engine.health().await));
            }
        }
        out
    }
    /// Stream from the chosen engine; on a pre-stream health failure or an
    /// error chunk before any output, fall back to the next ranked engine
    /// unless the request pinned an explicit engine.
    pub fn chat(&self, req: ChatRequest) -> ChunkStream {
        let ranked = self.decision.ranked(&req).unwrap_or_default();
        let explicit = req.engine.is_some();
        let engines: Vec<Arc<dyn Engine>> = ranked
            .iter()
            .filter_map(|r| self.engines.get(&r.name).cloned())
            .collect();
        let stream = futures::stream::once(async move {
            if engines.is_empty() {
                return futures::stream::iter(vec![Ok(
                    Chunk::new(ChunkKind::Error).with_data(json!({"status": 503}))
                )])
                .boxed();
            }
            let mut last_error: Option<Chunk> = None;
            for (i, engine) in engines.iter().enumerate() {
                let health = engine.health().await;
                if health.status != HealthStatus::Ok {
                    if explicit || i + 1 == engines.len() {
                        return futures::stream::iter(vec![Ok(Chunk::new(ChunkKind::Error)
                            .with_data(json!({"status": 503, "engine": engine.name()})))])
                        .boxed();
                    }
                    continue;
                }
                let chunks: Vec<Result<Chunk, BridgeError>> =
                    engine.chat(req.clone()).collect().await;
                let failed = chunks.iter().any(|c| {
                    matches!(c,
                    Ok(chunk) if chunk.kind == ChunkKind::Error)
                });
                if failed && !explicit && i + 1 < engines.len() {
                    last_error = chunks
                        .into_iter()
                        .filter_map(|c| c.ok())
                        .find(|c| c.kind == ChunkKind::Error);
                    continue;
                }
                return futures::stream::iter(chunks).boxed();
            }
            futures::stream::iter(vec![Ok(last_error.unwrap_or_else(|| {
                Chunk::new(ChunkKind::Error).with_data(json!({"status": 503}))
            }))])
            .boxed()
        })
        .flatten();
        Box::pin(stream)
    }
}
