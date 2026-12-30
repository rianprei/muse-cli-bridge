//! Proxy core for the local DeskDive<->Muse gateway (merged from
//! branch `proxy-best`; HTTP flow log + brain gate live in `proxy.rs`,
//! this module is the resilience layer inside it — see `http.rs`).
//! Design from the 10-repo study (2026-12-25): Pingora phases, Envoy
//! bulkhead + retry budget, HAProxy timeout taxonomy, NGINX SSE
//! semantics, mitmproxy flow + server replay, Caddy admin/logs,
//! Traefik middleware + circuit breaker. Hard rules: retry only
//! before the turn is accepted (503 class), never after any chunk;
//! no hedging/cache/buffering; every budget bounded; flow log
//! redacted by construction (shape/timings/counts only).
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

#[derive(Debug, Clone)]
pub struct ProxyConfig {
    pub max_inflight: usize,
    pub queue_wait: Duration,
    pub first_byte_timeout: Duration,
    pub idle_timeout: Duration,
    pub total_timeout: Duration,
    pub heartbeat: Duration,
    pub body_cap_bytes: usize,
    pub breaker_threshold: u32,
    pub breaker_cooldown: Duration,
    pub max_retries: u32,
    pub flow_ring: usize,
}
impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            max_inflight: 6,
            queue_wait: Duration::from_secs(30),
            first_byte_timeout: Duration::from_secs(180),
            idle_timeout: Duration::from_secs(90),
            total_timeout: Duration::from_secs(900),
            heartbeat: Duration::from_secs(15),
            body_cap_bytes: 8 * 1024 * 1024,
            breaker_threshold: 5,
            breaker_cooldown: Duration::from_secs(30),
            max_retries: 2,
            flow_ring: 128,
        }
    }
}
impl ProxyConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        let num = |k: &str| std::env::var(k).ok().and_then(|v| v.parse::<u64>().ok());
        if let Some(v) = num("MUSE_PROXY_MAX_INFLIGHT") {
            cfg.max_inflight = (v as usize).clamp(1, 64);
        }
        if let Some(v) = num("MUSE_PROXY_QUEUE_WAIT_SECS") {
            cfg.queue_wait = Duration::from_secs(v.clamp(0, 300));
        }
        if let Some(v) = num("MUSE_PROXY_FIRST_BYTE_SECS") {
            cfg.first_byte_timeout = Duration::from_secs(v.clamp(1, 1800));
        }
        if let Some(v) = num("MUSE_PROXY_IDLE_SECS") {
            cfg.idle_timeout = Duration::from_secs(v.clamp(1, 1800));
        }
        if let Some(v) = num("MUSE_PROXY_TOTAL_SECS") {
            cfg.total_timeout = Duration::from_secs(v.clamp(1, 7200));
        }
        if let Some(v) = num("MUSE_PROXY_HEARTBEAT_SECS") {
            cfg.heartbeat = Duration::from_secs(v.clamp(1, 120));
        }
        if let Some(v) = num("MUSE_PROXY_BODY_CAP_BYTES") {
            cfg.body_cap_bytes = (v as usize).clamp(1024, 64 * 1024 * 1024);
        }
        cfg
    }
}
/// One redacted flow record (mitmproxy Flow, shape only).
#[derive(Debug, Clone, Serialize)]
pub struct Flow {
    pub id: String,
    pub ts_secs: u64,
    pub route: String,
    pub model: String,
    pub stream: bool,
    pub status: u16,
    pub ttft_ms: Option<u64>,
    pub duration_ms: u64,
    pub chunks: u64,
    pub tool_calls: u64,
    pub retries: u32,
    pub error_class: Option<String>,
    pub chunk_kinds: Vec<String>,
}
#[derive(Debug, Default)]
struct Breaker {
    consecutive_failures: u32,
    open_until: Option<Instant>,
    probe_in_flight: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub enum GateError {
    Overloaded,
    CircuitOpen { retry_after_secs: u64 },
}
pub struct ProxyCore {
    pub config: ProxyConfig,
    semaphore: std::sync::Arc<Semaphore>,
    breaker: Mutex<Breaker>,
    flows: Mutex<VecDeque<Flow>>,
    pub requests: AtomicU64,
    pub errors: AtomicU64,
    pub retries: AtomicU64,
    pub retry_overflow: AtomicU64,
    pub breaker_opens: AtomicU64,
    pub overloaded: AtomicU64,
    pub inflight: AtomicUsize,
    ttft_sum_ms: AtomicU64,
    ttft_count: AtomicU64,
    duration_sum_ms: AtomicU64,
    draining: AtomicBool,
}
impl ProxyCore {
    pub fn new(config: ProxyConfig) -> Self {
        let permits = config.max_inflight.max(1);
        Self {
            config,
            semaphore: std::sync::Arc::new(Semaphore::new(permits)),
            breaker: Mutex::new(Breaker::default()),
            flows: Mutex::new(VecDeque::new()),
            requests: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            retries: AtomicU64::new(0),
            retry_overflow: AtomicU64::new(0),
            breaker_opens: AtomicU64::new(0),
            overloaded: AtomicU64::new(0),
            inflight: AtomicUsize::new(0),
            ttft_sum_ms: AtomicU64::new(0),
            ttft_count: AtomicU64::new(0),
            duration_sum_ms: AtomicU64::new(0),
            draining: AtomicBool::new(false),
        }
    }
    pub fn from_env() -> Self {
        Self::new(ProxyConfig::from_env())
    }
    pub async fn acquire(&self) -> Result<OwnedSemaphorePermit, GateError> {
        let mut is_probe = false;
        {
            let mut b = self.breaker.lock().expect("breaker lock");
            if let Some(until) = b.open_until {
                let now = Instant::now();
                if now < until {
                    return Err(GateError::CircuitOpen {
                        retry_after_secs: (until - now).as_secs().max(1),
                    });
                }
                if b.probe_in_flight {
                    return Err(GateError::CircuitOpen {
                        retry_after_secs: 1,
                    });
                }
                b.probe_in_flight = true;
                is_probe = true;
            }
        }
        // If this future is cancelled while queueing (deadline /
        // disconnect), a half-open probe must not leak: clear it.
        struct ProbeGuard<'a> {
            core: &'a ProxyCore,
            armed: bool,
        }
        impl Drop for ProbeGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.core.clear_probe();
                }
            }
        }
        let mut probe = ProbeGuard {
            core: self,
            armed: is_probe,
        };
        let waited = tokio::time::timeout(
            self.config.queue_wait,
            self.semaphore.clone().acquire_owned(),
        )
        .await;
        probe.armed = false;
        match waited {
            Ok(Ok(p)) => {
                self.inflight.fetch_add(1, Ordering::Relaxed);
                Ok(p)
            }
            _ => {
                self.overloaded.fetch_add(1, Ordering::Relaxed);
                self.clear_probe();
                Err(GateError::Overloaded)
            }
        }
    }
    fn clear_probe(&self) {
        if let Ok(mut b) = self.breaker.lock() {
            b.probe_in_flight = false;
        }
    }
    pub fn release(&self) {
        let _ = self
            .inflight
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
    }
    /// Neither success nor transport failure (4xx, brain-busy 429,
    /// client cancel): clears a half-open probe, leaves the failure
    /// count untouched.
    pub fn record_neutral(&self) {
        self.clear_probe();
    }
    pub fn retry_allowed(&self) -> bool {
        let budget = (self.requests.load(Ordering::Relaxed) / 5).max(3);
        if self.retries.load(Ordering::Relaxed) < budget {
            true
        } else {
            self.retry_overflow.fetch_add(1, Ordering::Relaxed);
            false
        }
    }
    pub fn record_success(&self) {
        if let Ok(mut b) = self.breaker.lock() {
            b.consecutive_failures = 0;
            b.open_until = None;
            b.probe_in_flight = false;
        }
    }
    pub fn record_transport_failure(&self) {
        if let Ok(mut b) = self.breaker.lock() {
            b.consecutive_failures += 1;
            b.probe_in_flight = false;
            if b.consecutive_failures >= self.config.breaker_threshold {
                b.open_until = Some(Instant::now() + self.config.breaker_cooldown);
                self.breaker_opens.fetch_add(1, Ordering::Relaxed);
            }
        }
    }
    pub fn breaker_state(&self) -> &'static str {
        match self.breaker.lock() {
            Ok(b) => match b.open_until {
                Some(u) if Instant::now() < u => "open",
                Some(_) => "half_open",
                None => "closed",
            },
            Err(_) => "unknown",
        }
    }
    pub fn record_flow(&self, flow: Flow) {
        self.requests.fetch_add(1, Ordering::Relaxed);
        if flow.status >= 500 {
            self.errors.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(t) = flow.ttft_ms {
            self.ttft_sum_ms.fetch_add(t, Ordering::Relaxed);
            self.ttft_count.fetch_add(1, Ordering::Relaxed);
        }
        self.duration_sum_ms
            .fetch_add(flow.duration_ms, Ordering::Relaxed);
        if let Ok(mut flows) = self.flows.lock() {
            if flows.len() >= self.config.flow_ring.max(1) {
                flows.pop_front();
            }
            flows.push_back(flow);
        }
    }
    pub fn flows_json(&self) -> Value {
        let flows: Vec<Flow> = self
            .flows
            .lock()
            .map(|f| f.iter().cloned().collect())
            .unwrap_or_default();
        json!({"flows": flows})
    }
    pub fn flow_by_id(&self, id: &str) -> Option<Flow> {
        self.flows
            .lock()
            .ok()
            .and_then(|f| f.iter().rev().find(|x| x.id == id).cloned())
    }
    pub fn health_json(&self) -> Value {
        json!({"ok": !self.draining.load(Ordering::Relaxed) && self.breaker_state() != "open",
            "breaker": self.breaker_state(), "inflight": self.inflight.load(Ordering::Relaxed),
            "max_inflight": self.config.max_inflight,
            "requests": self.requests.load(Ordering::Relaxed),
            "errors": self.errors.load(Ordering::Relaxed),
            "draining": self.draining.load(Ordering::Relaxed)})
    }
    pub fn metrics_text(&self) -> String {
        let n = self.ttft_count.load(Ordering::Relaxed).max(1);
        format!("muse_proxy_requests_total {}\nmuse_proxy_errors_total {}\nmuse_proxy_retries_total {}\nmuse_proxy_retry_overflow_total {}\nmuse_proxy_breaker_opens_total {}\nmuse_proxy_overloaded_total {}\nmuse_proxy_inflight {}\nmuse_proxy_ttft_ms_avg {}\nmuse_proxy_breaker_open {}\n",
            self.requests.load(Ordering::Relaxed), self.errors.load(Ordering::Relaxed),
            self.retries.load(Ordering::Relaxed), self.retry_overflow.load(Ordering::Relaxed),
            self.breaker_opens.load(Ordering::Relaxed), self.overloaded.load(Ordering::Relaxed),
            self.inflight.load(Ordering::Relaxed), self.ttft_sum_ms.load(Ordering::Relaxed) / n,
            u8::from(self.breaker_state() == "open"))
    }
    pub fn begin_drain(&self) {
        self.draining.store(true, Ordering::Relaxed);
    }
}
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
pub fn backoff(attempt: u32) -> Duration {
    let cap_ms = 250u64.saturating_mul(1u64 << attempt.min(5)).min(5_000);
    let jitter = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::from(d.subsec_nanos()) % (cap_ms + 1))
        .unwrap_or(cap_ms / 2);
    Duration::from_millis(jitter)
}
#[cfg(test)]
mod tests {
    use super::*;
    fn core() -> ProxyCore {
        ProxyCore::new(ProxyConfig {
            max_inflight: 1,
            queue_wait: Duration::from_millis(50),
            breaker_threshold: 3,
            breaker_cooldown: Duration::from_millis(80),
            ..ProxyConfig::default()
        })
    }
    #[tokio::test]
    async fn bulkhead_fails_fast_when_full() {
        let c = core();
        let _p = c.acquire().await.expect("slot");
        assert_eq!(c.acquire().await.err(), Some(GateError::Overloaded));
    }
    #[tokio::test]
    async fn breaker_opens_then_half_open_probe() {
        let c = core();
        for _ in 0..3 {
            c.record_transport_failure();
        }
        assert_eq!(c.breaker_state(), "open");
        assert!(matches!(
            c.acquire().await,
            Err(GateError::CircuitOpen { .. })
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _p = c.acquire().await.expect("probe");
        c.record_success();
        assert_eq!(c.breaker_state(), "closed");
    }
    #[test]
    fn retry_budget_caps() {
        let c = core();
        c.requests.store(100, Ordering::Relaxed);
        c.retries.store(19, Ordering::Relaxed);
        assert!(c.retry_allowed());
        c.retries.store(20, Ordering::Relaxed);
        assert!(!c.retry_allowed());
    }
    #[test]
    fn flow_ring_bounded_redacted() {
        let cfg = ProxyConfig {
            flow_ring: 2,
            ..ProxyConfig::default()
        };
        let c = ProxyCore::new(cfg);
        for i in 0..3 {
            c.record_flow(Flow {
                id: format!("f{i}"),
                ts_secs: 0,
                route: "/v1/chat/completions".into(),
                model: "muse".into(),
                stream: true,
                status: 200,
                ttft_ms: Some(10),
                duration_ms: 20,
                chunks: 2,
                tool_calls: 0,
                retries: 0,
                error_class: None,
                chunk_kinds: vec!["text_delta".into()],
            });
        }
        assert_eq!(c.flows_json()["flows"].as_array().map(Vec::len), Some(2));
        assert!(c.flow_by_id("f0").is_none() && c.flow_by_id("f2").is_some());
    }
    #[tokio::test]
    async fn neutral_clears_probe_and_release_saturates() {
        let c = core();
        for _ in 0..3 {
            c.record_transport_failure();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        let _p = c.acquire().await.expect("probe");
        c.record_neutral();
        // Probe cleared: a second acquire is not blocked as probe-in-flight
        // (it queues on the bulkhead instead, here max_inflight=1).
        assert_eq!(c.acquire().await.err(), Some(GateError::Overloaded));
        c.release();
        c.release();
        assert_eq!(c.inflight.load(Ordering::Relaxed), 0);
    }
    #[test]
    fn backoff_capped() {
        for a in 0..8 {
            assert!(backoff(a) <= Duration::from_millis(5_000));
        }
    }
}
