//! Overhead bench: N buffered requests through the full router+proxy
//! core against FakeEngine (upstream cost = 0, so this is proxy cost).
use axum::body::Body;
use axum::http::Request;
use bridge_server::{router, FakeEngine, ServerState};
use std::sync::Arc;
use std::time::Instant;
use tower::ServiceExt;
#[tokio::main]
async fn main() {
    let app = router(ServerState::new(Arc::new(FakeEngine::text("hello"))));
    let body = r#"{"stream":false,"messages":[{"role":"user","content":"hi"}]}"#;
    let n = 500;
    let mut samples = Vec::with_capacity(n);
    for _ in 0..n {
        let req = Request::builder()
            .method("POST")
            .uri("/v1/chat/completions")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let start = Instant::now();
        let resp = app.clone().oneshot(req).await.unwrap();
        let _ = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        samples.push(start.elapsed().as_micros() as u64);
    }
    samples.sort_unstable();
    println!(
        "proxy overhead n={n} p50={}us p99={}us max={}us",
        samples[n / 2],
        samples[n * 99 / 100],
        samples[n - 1]
    );
}
