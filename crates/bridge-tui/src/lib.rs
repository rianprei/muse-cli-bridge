//! bridge-tui — ratatui/crossterm TUI for muse-cli-bridge.
//!
//! Rust rewrite of `muse-tui/` (Bun/OpenTUI): chat list, streaming
//! transcript, composer, right panel (Atividade/Aprovações/Identidade/
//! Tarefas/Configurações/Trace), status bar, sign-in overlay, Ctrl+K
//! palette with the exact 53 bridge methods, Ctrl+P go-anywhere, F1 help,
//! approval modals, dark/light Meta themes, mouse and the full shortcut
//! map. Transport is JSON-lines to a configurable bridge child process;
//! [`FakeTransport`] drives tests and demo mode without a terminal.
//!
//! Entry points: [`run_tui`] (spawn bridge), [`run_tui_with_transport`],
//! or embed [`App`]/[`Controller`]/[`Store`] and drive keys/mouse/render
//! yourself (that is how the TestBackend tests work).

pub mod app;
pub mod clipboard;
pub mod controller;
pub mod fake;
pub mod format;
pub mod keys;
pub mod labels;
pub mod markdown;
pub mod methods;
pub mod overlays;
pub mod panels;
pub mod protocol;
pub mod spawn;
pub mod store;
pub mod theme;
pub mod transport;
pub mod ui;

pub use app::{
    run_tui, run_tui_default, run_tui_demo, run_tui_with_transport, App, HitArea, MouseAction,
    TuiConfig,
};
pub use clipboard::{copy_text, osc52_payload, CopyResult};
pub use controller::Controller;
pub use fake::{demo_transport, FakeTransport};
pub use methods::{filter_methods, required_params, METHODS};
pub use protocol::{ApprovalMode, BridgeError, Chat, DeviceApproval, Message, Role, Session};
pub use spawn::{BridgeSpawnConfig, SpawnTransport};
pub use store::{BootPhase, Focus, Overlay, PanelSection, State, Store, View};
pub use theme::{Palette, ThemeName};
pub use transport::{BridgeClient, Transport, TransportEvent};
