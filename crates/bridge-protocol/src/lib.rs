//! bridge-protocol — engines, router, Noise gateway client and the
//! JSON-lines TUI bridge (53 methods).
//!
//! Honest status: official + CDP engines and the router are real;
//! the Noise gateway websocket exchange is not yet live-proven in Rust
//! (TLS fingerprint blocker, see `noise` module docs) and returns fixed
//! errors instead of faking replies.

pub mod cdp;
pub mod methods;
pub mod msp;
pub mod noise;
pub mod official;
pub mod router;
pub mod tui_bridge;

pub use cdp::CdpEngine;
pub use methods::METHODS;
pub use noise::NoiseEngine;
pub use official::OfficialEngine;
pub use router::Router;
pub use tui_bridge::TuiBridge;

use std::sync::Arc;

use bridge_core::Engine;

/// The three canonical engines wired into a router (noise, cdp, official
/// ranking is decided by bridge-core route policy).
pub fn default_router() -> Arc<Router> {
    let engines: Vec<Arc<dyn Engine>> = vec![
        Arc::new(NoiseEngine::new()),
        Arc::new(CdpEngine::new()),
        Arc::new(OfficialEngine::new()),
    ];
    Arc::new(Router::new(engines))
}
