//! bridge-acp-inbox: items 7+8 for rianprei/muse-cli-bridge.
//!
//! - [`acp`]: Agent Client Protocol server (stdio JSON-RPC) for Zed /
//!   JetBrains-style editors, with cwd-confined tools and permission modes.
//! - [`inbox`]: async agent-to-agent delegation inbox with lease TTL,
//!   ack/nack, idempotency keys and atomic local persistence.
//! - [`tools`]: cwd confinement + permission gating shared by both.
//! - [`audit`]: append-only, secret-free audit events.
//!
//! Pure Rust; only `serde`/`serde_json` (already workspace deps of the
//! bridge). No network listener, no secret logging, audit is append-only.

pub mod acp;
pub mod audit;
pub mod inbox;
pub mod tools;
