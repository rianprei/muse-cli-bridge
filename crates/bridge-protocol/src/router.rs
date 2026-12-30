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
    noise: Option<Arc<crate::noise::NoiseEngine>>,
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
            noise: None,
        }
    }
    pub fn with_noise_engine(mut self, noise: Arc<crate::noise::NoiseEngine>) -> Self {
        self.engines
            .insert("noise".to_string(), noise.clone() as Arc<dyn Engine>);
        self.noise = Some(noise);
        self
    }
    pub fn noise_engine(&self) -> Option<Arc<crate::noise::NoiseEngine>> {
        self.noise.clone()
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
    /// unless the request pinned an explicit engine. Only the prefix up
    /// to the first non-activity chunk is peeked for that decision; the
    /// rest of the engine stream is forwarded chunk by chunk as it
    /// arrives (the old collect-everything version held every delta
    /// until the turn ended, so clients saw one burst at the end).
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
                let mut stream = engine.chat(req.clone());
                // Peek only until the first chunk that counts as output.
                // Activity chunks are not output (the HTTP layer drops
                // them), so an error after activities can still fall
                // back; an error after real output cannot.
                let mut prefix: Vec<Result<Chunk, BridgeError>> = Vec::new();
                let mut first_error: Option<Chunk> = None;
                loop {
                    match stream.next().await {
                        Some(Ok(chunk)) if chunk.kind == ChunkKind::Activity => {
                            prefix.push(Ok(chunk));
                        }
                        Some(Ok(chunk)) if chunk.kind == ChunkKind::Error => {
                            first_error = Some(chunk);
                            break;
                        }
                        Some(item) => {
                            prefix.push(item);
                            break;
                        }
                        None => break,
                    }
                }
                if let Some(error) = first_error {
                    if !explicit && i + 1 < engines.len() {
                        last_error = Some(error);
                        continue;
                    }
                    prefix.push(Ok(error));
                }
                return futures::stream::iter(prefix).chain(stream).boxed();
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
