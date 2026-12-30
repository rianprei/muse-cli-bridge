//! bridge-protocol — engines, router, Noise gateway client and the
//! JSON-lines TUI bridge (53 methods).
//!
//! Official + CDP engines, the router and the Noise gateway client
//! (HTTPS auth, websocket, Noise XX handshake, protobuf envelopes,
//! chat/history/lists) are implemented in Rust; live evidence is
//! recorded in docs/rust-parity.md only after a real gateway exchange.

pub mod cdp;
pub mod cookie_refresh;
pub mod media;
pub mod methods;
pub mod msp;
pub mod native_tools;
pub mod noise;
pub mod official;
pub mod router;
pub mod tui_bridge;

pub use cdp::CdpEngine;
pub use media::{MediaAsset, MediaKind, MediaReference, MediaRequest, MediaResult};
pub use methods::METHODS;
pub use noise::{spawn_cookie_keepalive, LiveReport, NoiseClient, NoiseClientConfig, NoiseEngine};
pub use official::OfficialEngine;
pub use router::Router;
pub use tui_bridge::TuiBridge;

use std::sync::Arc;

use bridge_core::Engine;

/// The three canonical engines wired into a router (noise, cdp, official
/// ranking is decided by bridge-core route policy).
pub fn default_router() -> Arc<Router> {
    let noise = Arc::new(NoiseEngine::new());
    let engines: Vec<Arc<dyn Engine>> =
        vec![Arc::new(CdpEngine::new()), Arc::new(OfficialEngine::new())];
    Arc::new(Router::new(engines).with_noise_engine(noise))
}
