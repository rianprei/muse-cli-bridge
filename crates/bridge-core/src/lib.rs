//! bridge-core — models, config paths, credential metadata,
//! sanitize/redact, approval modes, activity/audit, workflow primitives
//! and the routing decision for the Rust rewrite of muse-cli-bridge.
//!
//! Parity contracts (see `RUST_REWRITE.md`): same config paths and `0600`
//! rules as the Python bridge, metadata only in reports, never print token,
//! cookie or password values, approval modes on-request/trusted/auto,
//! audit/activity without argument values.

pub mod activity;

/// Install the pure-Rust RustCrypto provider as rustls' process default.
/// reqwest/tokio-tungstenite are built `no-provider` so no C/asm crypto
/// (ring/aws-lc) is compiled in; every TLS path must call this first.
/// Idempotent.
pub fn install_tls_crypto_provider() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = rustls_rustcrypto::provider().install_default();
    });
}
pub mod approval;
pub mod auth;
pub mod config;
pub mod doctor;
pub mod errors;
pub mod models;
pub mod routes;
pub mod sanitize;
pub mod trace;
pub mod workflow;

pub use activity::{ActivityEvent, ActivityStore, AutonomyChanges, AutonomyConfig};
pub use approval::{
    load_approval_mode, load_approval_mode_from, save_approval_mode, save_approval_mode_to,
    ApprovalMode,
};
pub use auth::{discover_credentials, discover_credentials_with, Credential};
pub use doctor::{
    credential_health, doctor_line, doctor_report, doctor_report_with, with_credential_status,
};
pub use errors::{BridgeError, ErrorKind, Result};
pub use models::{
    ChatRequest, Chunk, ChunkKind, ChunkStream, Engine, EngineKind, Health, HealthStatus,
};
pub use routes::{load_policy, EngineDescriptor, RankedEngine, RouteDecision, RoutePolicy};
pub use sanitize::{is_secret_key, redact_text, redact_text_with_limit, sanitize};
pub use trace::{set_trace_enabled, trace_enabled, TRACE_ENV};
pub use workflow::{EventLog, PayloadTooLarge, Workflow};
