//! Demo entry point: the full TUI against the seeded offline fake
//! bridge (Bun `MUSE_CLI_TUI_FAKE=1` parity). No network, no
//! credentials, no real device command. Used for PTY proof runs:
//! `cargo run -p bridge-tui --bin bridge-tui-demo` in a real terminal.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    bridge_tui::run_tui_demo().await
}
