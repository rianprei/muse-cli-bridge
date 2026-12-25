//! App: controller + render-local state (hit areas, tick, last size),
//! mouse handling, and the terminal run loop.

use crate::controller::Controller;
use crate::fake::demo_transport;
use crate::keys::attach_overlay;
use crate::labels::GoAction;
use crate::protocol::{Chat, Message};
use crate::spawn::{BridgeSpawnConfig, SpawnTransport};
use crate::store::*;
use crate::theme::ThemeName;
use crate::transport::{BridgeClient, Transport};
use crossterm::event::{Event, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Rect;
use ratatui::Frame;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollRegion {
    Transcript,
    Sidebar,
    RightPanel,
    List,
    Palette,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MouseAction {
    Region(ScrollRegion),
    View(View),
    SidebarNav(usize),
    ChatRow(usize),
    NewChat,
    RightSection(PanelSection),
    CloseRightPanel,
    ApprovalApprove(String),
    ApprovalDeny(String),
    ApprovalSelect(usize),
    OverlayApprove,
    OverlayDeny,
    ConfirmYes,
    ConfirmNo,
    SignIn,
    CloseOverlay,
    PaletteItem(usize),
    GoItem(usize),
    ThemeToggle,
    Login,
    ComposerFocus,
    Attach,
    RemoveAttachment(usize),
    ToggleApprovalMode,
    AddWorkspace,
    RemoveWorkspace(String),
    ViewAllTasks,
    BackToConversation,
    DownloadApp,
    AvatarOptions,
    EventFilter(String),
    EventReplay(i64),
    ListItem(usize),
    RetryPending(String),
    /// ⧉ copy label / right-click on a transcript message (Bun parity).
    CopyMessage(Box<Message>),
    /// File chip click: approval-gated download (Bun `FileChips`).
    DownloadFile(String),
    /// Card click: open its URL in the browser (Bun `WidgetCard`).
    OpenUrl(String),
    /// Choice chip / welcome suggestion click: send it (Bun `Choices`).
    SendChoice(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct HitArea {
    pub rect: Rect,
    pub action: MouseAction,
    /// True when this area answers the right mouse button (copy).
    pub right: bool,
}

impl HitArea {
    pub fn new(rect: Rect, action: MouseAction) -> Self {
        HitArea {
            rect,
            action,
            right: false,
        }
    }
    pub fn right_click(rect: Rect, action: MouseAction) -> Self {
        HitArea {
            rect,
            action,
            right: true,
        }
    }
    pub fn contains(&self, column: u16, row: u16) -> bool {
        column >= self.rect.x
            && column < self.rect.x + self.rect.width
            && row >= self.rect.y
            && row < self.rect.y + self.rect.height
    }
}

/// The whole TUI as one testable value: drive it with `handle_key` /
/// `handle_mouse`, render it with `render` (e.g. into a TestBackend).
pub struct App {
    pub controller: Controller,
    pub hits: Vec<HitArea>,
    pub tick: u64,
    pub width: u16,
    pub height: u16,
    /// Typewriter reveal for the streaming draft (Bun `useTypewriter`):
    /// which draft, how many chars are shown, at which tick it advanced.
    draft_key: Option<String>,
    draft_shown: usize,
    draft_tick: u64,
}

impl App {
    pub fn new(controller: Controller) -> Self {
        App {
            controller,
            hits: Vec::new(),
            tick: 0,
            width: 140,
            height: 40,
            draft_key: None,
            draft_shown: 0,
            draft_tick: 0,
        }
    }

    pub fn with_transport(transport: Arc<dyn Transport>) -> Self {
        App::new(Controller::new(
            BridgeClient::new(transport),
            Store::default(),
        ))
    }

    pub fn state(&self) -> State {
        self.controller.state()
    }

    pub fn should_quit(&self) -> bool {
        self.controller.store.get().should_quit
    }

    pub fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        self.width = area.width;
        self.height = area.height;
        let mut state = self.controller.state();
        self.apply_typewriter(&mut state);
        crate::ui::render(frame, &state, &mut self.hits, self.tick);
    }

    /// Reveal streamed draft text at a pace that catches up with the
    /// backlog (Bun: every 33ms, step `max(2, backlog/8)`; the run loop
    /// ticks every 70ms, so the step here is `max(4, backlog/4)`).
    fn apply_typewriter(&mut self, state: &mut State) {
        let Some(draft) = &mut state.draft else {
            self.draft_key = None;
            self.draft_shown = 0;
            return;
        };
        let key = format!("{}:{}", draft.seq, draft.id);
        let total = draft.text.chars().count();
        if self.draft_key.as_deref() != Some(key.as_str()) {
            self.draft_key = Some(key);
            self.draft_shown = 0;
            self.draft_tick = self.tick;
            // First frame already shows the first step, never a blank.
            self.draft_shown = total.min(4.max(total / 4));
        } else if self.tick > self.draft_tick {
            for _ in self.draft_tick..self.tick {
                if self.draft_shown >= total {
                    break;
                }
                let backlog = total - self.draft_shown;
                self.draft_shown += 4.max(backlog / 4);
            }
            self.draft_tick = self.tick;
        }
        if self.draft_shown < total {
            draft.text = draft.text.chars().take(self.draft_shown).collect();
        }
    }

    pub async fn handle_key(&mut self, key: KeyEvent) {
        self.controller.handle_key(key, self.width).await;
    }

    pub async fn handle_event(&mut self, event: Event) {
        match event {
            Event::Key(key) => self.handle_key(key).await,
            Event::Mouse(mouse) => self.handle_mouse(mouse).await,
            Event::Paste(text) => {
                if self.controller.store.get().overlay.is_none()
                    && self.controller.store.get().focus == Focus::Composer
                {
                    self.controller.store.update(|s| {
                        let at = s.composer_cursor.min(s.composer.len());
                        s.composer.insert_str(at, &text);
                        s.composer_cursor = at + text.len();
                    });
                }
            }
            Event::Resize(width, height) => {
                self.width = width;
                self.height = height;
            }
            _ => {}
        }
    }

    fn hit(&self, column: u16, row: u16, right: bool) -> Option<MouseAction> {
        // Later hits were drawn on top (overlays, buttons).
        self.hits
            .iter()
            .rev()
            .find(|h| {
                h.right == right
                    && h.contains(column, row)
                    && !matches!(h.action, MouseAction::Region(_))
            })
            .map(|h| h.action.clone())
    }

    fn region(&self, column: u16, row: u16) -> Option<ScrollRegion> {
        self.hits.iter().rev().find_map(|h| match h.action {
            MouseAction::Region(region) if h.contains(column, row) => Some(region),
            _ => None,
        })
    }

    pub async fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollDown => self.scroll(mouse.column, mouse.row, 3),
            MouseEventKind::ScrollUp => self.scroll(mouse.column, mouse.row, -3),
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(action) = self.hit(mouse.column, mouse.row, false) {
                    self.run_mouse_action(action).await;
                }
            }
            MouseEventKind::Down(MouseButton::Right) => {
                if let Some(action) = self.hit(mouse.column, mouse.row, true) {
                    self.run_mouse_action(action).await;
                }
            }
            _ => {}
        }
    }

    fn scroll(&mut self, column: u16, row: u16, delta: i64) {
        let overlay = self.controller.store.get().overlay.clone();
        match overlay {
            Some(Overlay::Palette { query, index }) => {
                let len = crate::methods::filter_methods(&crate::methods::METHODS, &query).len();
                let next = crate::format::clamp_index(index as i64 + delta.signum(), len);
                self.controller
                    .set_overlay(Some(Overlay::Palette { query, index: next }));
                return;
            }
            Some(Overlay::Go { query, index }) => {
                let len =
                    crate::labels::filter_go_items(crate::labels::go_items(&self.state()), &query)
                        .len();
                let next = crate::format::clamp_index(index as i64 + delta.signum(), len);
                self.controller
                    .set_overlay(Some(Overlay::Go { query, index: next }));
                return;
            }
            Some(_) => return,
            None => {}
        }
        match self.region(column, row) {
            Some(ScrollRegion::Transcript) => {
                self.controller.store.update(|s| {
                    if delta < 0 {
                        s.follow_bottom = false;
                        s.transcript_scroll = s
                            .transcript_scroll
                            .saturating_sub(delta.unsigned_abs() as usize);
                    } else {
                        s.transcript_scroll = s.transcript_scroll.saturating_add(delta as usize);
                    }
                });
            }
            Some(ScrollRegion::Sidebar) => {
                let len = self
                    .controller
                    .store
                    .get()
                    .sessions
                    .data
                    .as_ref()
                    .map(|d| d.len())
                    .unwrap_or(0);
                self.controller.store.update(|s| {
                    s.sidebar_index =
                        crate::format::clamp_index(s.sidebar_index as i64 + delta.signum(), len);
                });
            }
            Some(ScrollRegion::List) | Some(ScrollRegion::RightPanel) => {
                self.controller.store.update(|s| {
                    if delta < 0 {
                        s.list_scroll = s.list_scroll.saturating_sub(delta.unsigned_abs() as usize);
                    } else {
                        s.list_scroll = s.list_scroll.saturating_add(delta as usize);
                    }
                });
            }
            _ => {}
        }
    }

    async fn run_mouse_action(&mut self, action: MouseAction) {
        let ctl = self.controller.clone();
        match action {
            MouseAction::Region(_) => {}
            MouseAction::View(view) => ctl.go(view).await,
            MouseAction::SidebarNav(index) => match index {
                0 => ctl.go(View::Chat).await,
                1 => ctl.set_overlay(Some(Overlay::Palette {
                    query: String::new(),
                    index: 0,
                })),
                2 => ctl.set_overlay(Some(crate::controller::new_chat_prompt())),
                3 => ctl.open_right_section(PanelSection::Atividade).await,
                4 => ctl.open_right_section(PanelSection::Aprovacoes).await,
                5 => ctl.open_right_section(PanelSection::Identidade).await,
                _ => ctl.open_right_section(PanelSection::Configuracoes).await,
            },
            MouseAction::ChatRow(index) => {
                let session = {
                    let s = ctl.store.get();
                    s.sessions.data.as_ref().and_then(|d| d.get(index).cloned())
                };
                ctl.store.update(|s| s.sidebar_index = index);
                if let Some(session) = session {
                    let _ = ctl
                        .open_chat(
                            Chat {
                                session_id: session.session_id,
                                title: session.title,
                            },
                            false,
                        )
                        .await;
                }
            }
            MouseAction::NewChat => ctl.set_overlay(Some(crate::controller::new_chat_prompt())),
            MouseAction::RightSection(section) => ctl.open_right_section(section).await,
            MouseAction::CloseRightPanel => ctl.store.update(|s| s.right_panel_open = false),
            MouseAction::ApprovalApprove(id) => {
                ctl.decide_device_approval(&id, "approve").await;
            }
            MouseAction::ApprovalDeny(id) => {
                ctl.decide_device_approval(&id, "deny").await;
            }
            MouseAction::ApprovalSelect(index) => ctl.store.update(|s| {
                s.approval_selected = index;
                s.approval_panel_focus = true;
            }),
            MouseAction::OverlayApprove => ctl.decide_approval("approve").await,
            MouseAction::OverlayDeny => ctl.decide_approval("deny").await,
            MouseAction::ConfirmYes => {
                // Reuse the keyboard path so confirm semantics stay single.
                ctl.handle_key(
                    KeyEvent::new(
                        crossterm::event::KeyCode::Enter,
                        crossterm::event::KeyModifiers::NONE,
                    ),
                    self.width,
                )
                .await;
            }
            MouseAction::ConfirmNo | MouseAction::CloseOverlay => ctl.set_overlay(None),
            MouseAction::SignIn => {
                if !ctl.store.get().login_busy {
                    ctl.login().await;
                }
            }
            MouseAction::PaletteItem(index) => {
                let query = match ctl.store.get().overlay.clone() {
                    Some(Overlay::Palette { query, .. }) => query,
                    _ => return,
                };
                ctl.set_overlay(Some(Overlay::Palette { query, index }));
                ctl.handle_key(
                    KeyEvent::new(
                        crossterm::event::KeyCode::Enter,
                        crossterm::event::KeyModifiers::NONE,
                    ),
                    self.width,
                )
                .await;
            }
            MouseAction::GoItem(index) => {
                let query = match ctl.store.get().overlay.clone() {
                    Some(Overlay::Go { query, .. }) => query,
                    _ => return,
                };
                ctl.set_overlay(Some(Overlay::Go { query, index }));
                ctl.handle_key(
                    KeyEvent::new(
                        crossterm::event::KeyCode::Enter,
                        crossterm::event::KeyModifiers::NONE,
                    ),
                    self.width,
                )
                .await;
            }
            MouseAction::ThemeToggle => ctl.toggle_theme(),
            MouseAction::Login => ctl.open_sign_in(),
            MouseAction::ComposerFocus => ctl.store.update(|s| s.focus = Focus::Composer),
            MouseAction::Attach => ctl.set_overlay(Some(attach_overlay())),
            MouseAction::RemoveAttachment(index) => ctl.remove_attachment(index),
            MouseAction::ToggleApprovalMode => {
                ctl.toggle_approval_mode().await;
            }
            MouseAction::AddWorkspace => ctl.open_workspace_input(),
            MouseAction::RemoveWorkspace(path) => ctl.remove_workspace(&path).await,
            MouseAction::ViewAllTasks => ctl.go(View::Tasks).await,
            MouseAction::BackToConversation => {
                let _ = ctl.open_chat(Chat::main(), false).await;
            }
            MouseAction::DownloadApp => ctl.toast(
                "The Muse app is a web download; this local TUI has nothing to install.",
                ToastLevel::Info,
            ),
            MouseAction::AvatarOptions => ctl.open_right_section(PanelSection::Identidade).await,
            MouseAction::EventFilter(kind) => ctl.store.update(|s| s.event_filter = kind),
            MouseAction::EventReplay(seq) => ctl.replay_from(seq).await,
            MouseAction::ListItem(index) => {
                let view = ctl.store.get().view;
                ctl.store.update(|s| {
                    s.selected.insert(view, index);
                    s.focus = Focus::List;
                });
            }
            MouseAction::RetryPending(key) => ctl.retry_pending(&key).await,
            MouseAction::CopyMessage(message) => {
                ctl.copy_message(&message);
            }
            MouseAction::DownloadFile(path) => ctl.download(&path),
            MouseAction::OpenUrl(url) => ctl.open_url(&url),
            MouseAction::SendChoice(text) => ctl.send(&text, &[]).await,
        }
    }
}

/// Run-loop configuration. The bridge child is configurable so the
/// coordinator can wire the Rust binary (or legacy Python) as it lands.
#[derive(Debug, Clone)]
pub struct TuiConfig {
    pub bridge: BridgeSpawnConfig,
    pub theme: ThemeName,
    pub demo: bool,
}

impl Default for TuiConfig {
    fn default() -> Self {
        TuiConfig {
            bridge: BridgeSpawnConfig::default(),
            theme: ThemeName::Dark,
            demo: false,
        }
    }
}

impl TuiConfig {
    /// Legacy Python bridge child (`python3 -m muse_cli_bridge [--demo]`).
    pub fn python_bridge(demo: bool) -> Self {
        TuiConfig {
            bridge: BridgeSpawnConfig::python_bridge(demo),
            theme: ThemeName::Dark,
            demo,
        }
    }
}

/// Spawn the bridge child and run the TUI until quit.
///
/// `MUSE_CLI_TUI_FAKE=1` / `MUSE_CLI_DEMO=1` select the seeded offline
/// demo transport instead (Bun `main.tsx` parity): no child process, no
/// network, no credentials.
pub async fn run_tui(mut config: TuiConfig) -> anyhow::Result<()> {
    if std::env::var("MUSE_CLI_TUI_FAKE").as_deref() == Ok("1")
        || std::env::var("MUSE_CLI_DEMO").as_deref() == Ok("1")
    {
        config.demo = true;
        return run_tui_with_transport(demo_transport(), config).await;
    }
    let transport = SpawnTransport::spawn(&config.bridge);
    run_tui_with_transport(transport, config).await
}

/// Run the TUI against the seeded demo bridge (PTY proof / screenshots).
pub async fn run_tui_demo() -> anyhow::Result<()> {
    let config = TuiConfig {
        demo: true,
        ..TuiConfig::default()
    };
    run_tui_with_transport(demo_transport(), config).await
}

/// Run the TUI over any transport (fake in tests/demo, spawn in prod).
pub async fn run_tui_with_transport(
    transport: Arc<dyn Transport>,
    config: TuiConfig,
) -> anyhow::Result<()> {
    let store = Store::default();
    store.update(|s| {
        s.theme_mode = config.theme;
        s.demo = config.demo;
    });
    let controller = Controller::new(BridgeClient::new(transport), store);
    let mut app = App::new(controller.clone());

    install_panic_hook();
    crossterm::terminal::enable_raw_mode()?;
    let mut stdout = std::io::stdout();
    // PushKeyboardEnhancementFlags (kitty protocol) is what lets a real
    // terminal report Ctrl+Shift+G/C/T/A as distinct chords; without it
    // they collapse onto Ctrl+G/C/T/A and the deny/copy/trace/mode
    // shortcuts are unreachable outside TestBackend. Terminals without
    // support ignore the sequence.
    if let Err(e) = crossterm::execute!(
        stdout,
        crossterm::terminal::EnterAlternateScreen,
        crossterm::event::EnableMouseCapture,
        crossterm::event::EnableBracketedPaste,
        crossterm::event::PushKeyboardEnhancementFlags(
            crossterm::event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        ),
        crossterm::terminal::SetTitle("muse")
    ) {
        restore_terminal(&mut stdout);
        return Err(e.into());
    }
    let backend = ratatui::backend::CrosstermBackend::new(stdout);
    let mut terminal = ratatui::Terminal::new(backend)?;

    // Boot + background polls run beside the render loop (splash first).
    {
        let ctl = controller.clone();
        tokio::spawn(async move { ctl.boot().await });
    }
    controller.start_background();
    // Crossterm events on a blocking thread -> async channel.
    let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel::<Event>();
    std::thread::spawn(move || {
        while let Ok(event) = crossterm::event::read() {
            if event_tx.send(event).is_err() {
                break;
            }
        }
    });

    let mut ticker = tokio::time::interval(Duration::from_millis(70));
    let result = loop {
        if let Err(e) = terminal.draw(|frame| app.render(frame)) {
            break Err(e.into());
        }
        if app.should_quit() {
            break Ok(());
        }
        tokio::select! {
            event = event_rx.recv() => {
                match event {
                    Some(event) => app.handle_event(event).await,
                    None => break Ok(()),
                }
            }
            bridge_event = controller.bridge.next_event() => {
                if let Some((name, data)) = bridge_event {
                    controller.handle_event(&name, &data);
                }
            }
            _ = ticker.tick() => {
                app.tick = app.tick.wrapping_add(1);
                controller.expire_toasts();
            }
        }
    };

    controller.bridge.close().await;
    restore_terminal(terminal.backend_mut());
    let _ = terminal.show_cursor();
    result
}

/// Best-effort terminal restore: every step is attempted even when an
/// earlier one fails, so the shell is never left in raw mode or the
/// alternate screen because one escape write errored.
fn restore_terminal<W: std::io::Write>(out: &mut W) {
    let _ = crossterm::terminal::disable_raw_mode();
    let _ = crossterm::execute!(
        out,
        crossterm::event::PopKeyboardEnhancementFlags,
        crossterm::event::DisableBracketedPaste,
        crossterm::event::DisableMouseCapture,
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::terminal::SetTitle("")
    );
}

fn install_panic_hook() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let original = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let mut stdout = std::io::stdout();
            restore_terminal(&mut stdout);
            original(info);
        }));
    });
}

/// Convenience for the binary crate: default config, spawn bridge.
pub async fn run_tui_default() -> anyhow::Result<()> {
    run_tui(TuiConfig::default()).await
}

// Keep GoAction referenced for the public re-export in lib.rs.
#[allow(dead_code)]
fn _go_action_marker(_: GoAction) {}
