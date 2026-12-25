//! Render + keyboard + mouse tests through ratatui's TestBackend.

use bridge_tui::protocol::{Message, Role, Session};
use bridge_tui::store::{LoadStatus, Loadable};
use bridge_tui::{
    App, BootPhase, BridgeClient, Controller, CopyResult, FakeTransport, Focus, MouseAction,
    Overlay, PanelSection, Store, View,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use serde_json::json;
use std::sync::{Arc, Mutex};

fn ready_app() -> (App, Arc<FakeTransport>) {
    let fake = Arc::new(FakeTransport::new());
    let copied = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = copied.clone();
    let ctl = Controller::with_copy(
        BridgeClient::new(fake.clone()),
        Store::default(),
        Arc::new(move |text| {
            sink.lock().unwrap().push(text.to_string());
            CopyResult {
                ok: true,
                via: "osc52".to_string(),
            }
        }),
    );
    ctl.store.update(|s| {
        s.phase = BootPhase::Ready;
        s.connection = bridge_tui::protocol::ConnectionState::Online;
        s.vm_id = "vm-123456789".to_string();
        s.device_online = Some(true);
        s.workspaces = vec!["/home/rianprei/proj".to_string()];
        s.workspaces_loaded = true;
        s.sessions = Loadable::ready(
            vec![
                Session {
                    session_id: None,
                    title: "main chat".into(),
                    ..Default::default()
                },
                Session {
                    session_id: Some("s2".into()),
                    title: "side chat".into(),
                    unread: 2,
                    ..Default::default()
                },
            ],
            1,
        );
        s.messages = vec![
            Message::new(1, Role::User, "oi muse", 1_700_000_000_000),
            Message::new(
                2,
                Role::Assistant,
                "olá! como posso ajudar?",
                1_700_000_060_000,
            ),
        ];
    });
    (App::new(ctl), fake)
}

fn render(app: &mut App, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    let buffer = terminal.backend().buffer().clone();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}
fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}
fn ctrl_shift(c: char) -> KeyEvent {
    KeyEvent::new(
        KeyCode::Char(c),
        KeyModifiers::CONTROL | KeyModifiers::SHIFT,
    )
}
async fn type_text(app: &mut App, text: &str) {
    for c in text.chars() {
        app.handle_key(key(KeyCode::Char(c))).await;
    }
}

#[test]
fn renders_main_screen() {
    let (mut app, _fake) = ready_app();
    let screen = render(&mut app, 160, 40);
    for expected in [
        "muse",
        "Chat",
        "Feed",
        "Conversa",
        "Pesquisar",
        "Configurações",
        "CHATS",
        "Main chat",
        "side chat",
        "oi muse",
        "olá! como posso ajudar?",
        "Message your Muse",
        "Anexar arquivo",
        "Atividade",
        "Aprovações",
        "device online",
        "1 workspace",
        "on-request",
        "online",
        "F1",
    ] {
        assert!(screen.contains(expected), "missing {expected:?}\n{screen}");
    }
}

#[test]
fn renders_splash_sign_in_and_fatal() {
    let (mut app, _fake) = ready_app();
    app.controller.store.update(|s| {
        s.phase = BootPhase::Auth;
        s.phase_detail = "login expired".to_string();
    });
    let screen = render(&mut app, 100, 32);
    assert!(screen.contains("Let's get you signed in"), "{screen}");
    assert!(screen.contains("sign in from browser"), "{screen}");
    app.controller.store.update(|s| {
        s.phase = BootPhase::Fatal;
        s.phase_detail = "bridge stopped".to_string();
    });
    let screen = render(&mut app, 100, 32);
    assert!(screen.contains("Couldn't reach your Muse"), "{screen}");
    assert!(screen.contains("retry"), "{screen}");
}

#[test]
fn renders_sign_in_overlay_and_right_panel_sections() {
    let (mut app, _fake) = ready_app();
    app.controller.open_sign_in();
    let screen = render(&mut app, 160, 40);
    assert!(screen.contains("Let's get you signed in"), "{screen}");
    assert!(screen.contains("Ligar"), "{screen}");
    app.controller.set_overlay(None);
    app.controller.store.update(|s| {
        s.right_panel_section = PanelSection::Configuracoes;
    });
    let screen = render(&mut app, 160, 40);
    for expected in [
        "Diretórios permitidos",
        "/home/rianprei/proj",
        "Remover",
        "Adicionar workspace",
        "Alternar modo de aprovação:",
        "Ver todas as tarefas programadas",
    ] {
        assert!(screen.contains(expected), "missing {expected:?}\n{screen}");
    }
    app.controller.store.update(|s| {
        s.right_panel_section = PanelSection::Aprovacoes;
        s.device_approvals = vec![bridge_tui::DeviceApproval {
            approval_id: "a1".into(),
            action: "system.run".into(),
            detail: "ls -la /tmp".into(),
        }];
    });
    let screen = render(&mut app, 160, 40);
    for expected in ["ls -la /tmp", "Aprovar", "Negar", "Ctrl+D"] {
        assert!(screen.contains(expected), "missing {expected:?}\n{screen}");
    }
}

#[test]
fn renders_views_and_streaming_draft() {
    let (mut app, _fake) = ready_app();
    app.controller.store.update(|s| {
        s.draft = Some(Message::new(3, Role::Assistant, "pensando em voz alta", 0));
        s.awaiting = true;
    });
    // Typewriter reveal: first frame is partial, ticks catch up.
    let screen = render(&mut app, 160, 40);
    assert!(screen.contains("pensa▌"), "{screen}");
    assert!(!screen.contains("pensando em voz alta"), "{screen}");
    app.tick += 10;
    let screen = render(&mut app, 160, 40);
    assert!(screen.contains("pensando em voz alta▌"), "{screen}");
    assert!(screen.contains("replying"), "{screen}");
    app.controller.store.update(|s| {
        s.view = View::Feed;
        s.focus = Focus::List;
        s.feed = Loadable::ready(
            vec![bridge_tui::protocol::FeedUnit {
                id: "u1".into(),
                title: "Edição de hoje".into(),
                summary: Some("resumo".into()),
                ..Default::default()
            }],
            1,
        );
    });
    let screen = render(&mut app, 160, 40);
    assert!(screen.contains("Edição de hoje"), "{screen}");
    assert_eq!(app.state().feed.status, LoadStatus::Ready);
}

#[tokio::test]
async fn palette_filters_and_dispatches() {
    let (mut app, fake) = ready_app();
    app.handle_key(ctrl('k')).await;
    let screen = render(&mut app, 160, 40);
    assert!(screen.contains("Go anywhere"), "{screen}");
    assert!(screen.contains("connect"), "{screen}");
    type_text(&mut app, "ping").await;
    let screen = render(&mut app, 160, 40);
    assert!(screen.contains("ping"), "{screen}");
    assert!(!screen.contains("worktree"), "filter leaked\n{screen}");
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(fake.sent_methods().contains(&"ping".to_string()));
    assert!(app.state().overlay.is_none());
    // Esc clears the filter first, closes on the second press.
    app.handle_key(ctrl('k')).await;
    type_text(&mut app, "voi").await;
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(
        matches!(app.state().overlay, Some(Overlay::Palette { ref query, .. }) if query.is_empty())
    );
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.state().overlay.is_none());
    // Required params open the JSON overlay instead of dispatching.
    app.handle_key(ctrl('k')).await;
    type_text(&mut app, "send").await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert!(matches!(app.state().overlay, Some(Overlay::Json { .. })));
    let screen = render(&mut app, 160, 40);
    assert!(screen.contains("Required: text"), "{screen}");
    type_text(&mut app, "{\"text\":\"oi\"}").await;
    app.handle_key(key(KeyCode::Enter)).await;
    // submit spawns the dispatch; let it run.
    for _ in 0..20 {
        if fake.last_request("send").is_some() {
            break;
        }
        tokio::task::yield_now().await;
    }
    let send = fake.last_request("send").expect("send dispatched");
    assert_eq!(send["params"]["text"], json!("oi"));
}

#[tokio::test]
async fn go_palette_and_help() {
    let (mut app, fake) = ready_app();
    fake.set_result("feed", json!({"units": []}));
    app.handle_key(ctrl('p')).await;
    type_text(&mut app, "Feed").await;
    app.handle_key(key(KeyCode::Enter)).await;
    assert_eq!(app.state().view, View::Feed);
    app.handle_key(key(KeyCode::F(1))).await;
    let screen = render(&mut app, 160, 44);
    assert!(screen.contains("Keys and commands"), "{screen}");
    assert!(screen.contains("Ctrl+Shift+G"), "{screen}");
    app.handle_key(key(KeyCode::Esc)).await;
    assert!(app.state().overlay.is_none());
}

#[tokio::test]
async fn composer_enter_sends_via_fake_and_streams() {
    let (mut app, fake) = ready_app();
    type_text(&mut app, "nova pergunta").await;
    app.handle_key(key(KeyCode::Enter)).await;
    let send = fake.last_request("send").expect("send dispatched");
    assert_eq!(send["params"]["text"], json!("nova pergunta"));
    assert_eq!(app.state().pending.len(), 1);
    assert!(app.state().awaiting);
    // Streaming draft, then the final message settles the pending bubble.
    app.controller.handle_event(
        "draft",
        &json!({"session_id": null, "message": {
            "seq": 10, "id": "m10", "role": "assistant", "text": "resposta par", "at_ms": 0
        }}),
    );
    let screen = render(&mut app, 160, 40);
    assert!(screen.contains("▌"), "{screen}");
    app.tick += 10;
    let screen = render(&mut app, 160, 40);
    assert!(screen.contains("resposta par▌"), "{screen}");
    app.controller.handle_event(
        "message",
        &json!({"session_id": null, "message": {
            "seq": 10, "id": "m10", "role": "assistant", "text": "resposta final", "at_ms": 0
        }}),
    );
    let state = app.state();
    assert!(state.pending.is_empty());
    assert!(!state.awaiting);
    assert!(state.draft.is_none());
    assert!(state.messages.iter().any(|m| m.text == "resposta final"));
}

#[tokio::test]
async fn ctrl_c_clears_then_quits() {
    let (mut app, _fake) = ready_app();
    type_text(&mut app, "rascunho").await;
    app.handle_key(ctrl('c')).await;
    assert!(app.state().composer.is_empty());
    assert!(!app.should_quit());
    app.handle_key(ctrl('c')).await;
    assert!(app.should_quit());
}

#[tokio::test]
async fn copy_shortcuts_and_tab_focus() {
    let (mut app, _fake) = ready_app();
    app.handle_key(ctrl('y')).await;
    assert_eq!(
        app.state().last_copied.as_ref().map(|(t, _, _)| t.as_str()),
        Some("olá! como posso ajudar?")
    );
    app.handle_key(ctrl_shift('C')).await;
    let copied = app.state().last_copied.unwrap().0;
    assert!(copied.contains("**You**: oi muse"), "{copied}");
    assert!(copied.contains("**Muse**: olá!"), "{copied}");
    render(&mut app, 160, 40);
    app.handle_key(key(KeyCode::Tab)).await;
    assert_eq!(app.state().focus, Focus::Sidebar);
    app.handle_key(key(KeyCode::Tab)).await;
    assert_eq!(app.state().focus, Focus::Composer);
    // Theme toggle.
    app.handle_key(ctrl('t')).await;
    assert_eq!(app.state().theme_mode, bridge_tui::ThemeName::Light);
    let screen = render(&mut app, 160, 40);
    assert!(screen.contains("tema: claro"), "{screen}");
}

#[tokio::test]
async fn approval_modal_keys() {
    for (press, dispatched) in [
        (key(KeyCode::Char('y')), true),
        (key(KeyCode::Char('a')), true),
        (key(KeyCode::Enter), true),
        (key(KeyCode::Char('n')), false),
        (key(KeyCode::Esc), false),
        (ctrl('c'), false),
    ] {
        let (mut app, fake) = ready_app();
        app.controller.request_approval(
            "download",
            json!({"path": "/tmp/x"}),
            Some("Download this file?"),
            None,
        );
        let screen = render(&mut app, 160, 40);
        assert!(screen.contains("Aprovar"), "{screen}");
        assert!(screen.contains("Negar"), "{screen}");
        assert!(screen.contains("method=download"), "{screen}");
        app.handle_key(press).await;
        assert_eq!(
            fake.sent_methods().contains(&"download".to_string()),
            dispatched,
            "press {press:?}"
        );
        assert!(app.state().overlay.is_none());
    }
    // A chord must not confirm: Ctrl+Y copies instead of approving.
    let (mut app, fake) = ready_app();
    app.controller
        .request_approval("download", json!({"path": "/tmp/x"}), None, None);
    app.handle_key(ctrl('y')).await;
    assert!(fake.sent_methods().is_empty());
    assert!(app.state().overlay.is_some());
}

#[tokio::test]
async fn device_approve_deny_shortcuts() {
    let (mut app, fake) = ready_app();
    fake.set_result(
        "device_approvals",
        json!({"approvals": [{"approval_id": "a9", "action": "system.run", "detail": "id"}]}),
    );
    app.controller.refresh_device_approvals().await;
    app.handle_key(ctrl('g')).await;
    let decide = fake.last_request("device_approve").unwrap();
    assert_eq!(decide["params"]["decision"], json!("approve"));
    fake.set_result(
        "device_approvals",
        json!({"approvals": [{"approval_id": "a10", "action": "system.run", "detail": "id"}]}),
    );
    app.controller.refresh_device_approvals().await;
    app.handle_key(ctrl_shift('G')).await;
    let decide = fake.last_request("device_approve").unwrap();
    assert_eq!(decide["params"]["decision"], json!("deny"));
}

fn click(app: &App, action: &MouseAction) -> MouseEvent {
    let hit = app
        .hits
        .iter()
        .find(|h| &h.action == action)
        .unwrap_or_else(|| panic!("no hit for {action:?}; hits: {:?}", app.hits));
    MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: hit.rect.x + hit.rect.width / 2,
        row: hit.rect.y,
        modifiers: KeyModifiers::NONE,
    }
}

#[tokio::test]
async fn mouse_clicks_and_scroll() {
    let (mut app, fake) = ready_app();
    fake.set_result(
        "device_approvals",
        json!({"approvals": [{"approval_id": "a1", "action": "system.run", "detail": "ls"}]}),
    );
    app.controller.store.update(|s| {
        s.right_panel_section = PanelSection::Aprovacoes;
        s.device_approvals = vec![bridge_tui::DeviceApproval {
            approval_id: "a1".into(),
            action: "system.run".into(),
            detail: "ls".into(),
        }];
    });
    render(&mut app, 160, 40);
    // Negar button in the right panel.
    let event = click(&app, &MouseAction::ApprovalDeny("a1".to_string()));
    app.handle_mouse(event).await;
    let decide = fake
        .last_request("device_approve")
        .expect("deny dispatched");
    assert_eq!(decide["params"]["decision"], json!("deny"));
    // Sidebar chat row opens the side chat.
    render(&mut app, 160, 40);
    let event = click(&app, &MouseAction::ChatRow(1));
    app.handle_mouse(event).await;
    assert_eq!(app.state().chat.session_id.as_deref(), Some("s2"));
    assert!(fake.sent_methods().contains(&"open".to_string()));
    // Approval modal Aprovar button.
    app.controller
        .request_approval("download", json!({"path": "/tmp/x"}), None, None);
    render(&mut app, 160, 40);
    let event = click(&app, &MouseAction::OverlayApprove);
    app.handle_mouse(event).await;
    assert!(fake.sent_methods().contains(&"download".to_string()));
    // Wheel over the transcript scrolls up and unfollows.
    render(&mut app, 160, 40);
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 60,
        row: 10,
        modifiers: KeyModifiers::NONE,
    })
    .await;
    assert!(!app.state().follow_bottom);
}

#[tokio::test]
async fn slash_menu_and_new_chat_prompt() {
    let (mut app, fake) = ready_app();
    type_text(&mut app, "/fe").await;
    let screen = render(&mut app, 160, 40);
    assert!(screen.contains("/feed"), "{screen}");
    app.handle_key(key(KeyCode::Tab)).await;
    assert_eq!(app.state().composer, "/feed ");
    app.handle_key(ctrl('c')).await; // clear
    app.handle_key(ctrl('n')).await;
    assert!(matches!(app.state().overlay, Some(Overlay::Prompt { .. })));
    type_text(&mut app, "projeto novo").await;
    app.handle_key(key(KeyCode::Enter)).await;
    let new_chat = fake.last_request("new_chat").expect("new_chat dispatched");
    assert_eq!(new_chat["params"]["title"], json!("projeto novo"));
}

#[tokio::test]
async fn transcript_markdown_card_files_choices_and_mouse() {
    let (mut app, fake) = ready_app();
    let mut rich = Message::new(
        5,
        Role::Assistant,
        "# Plano\n\nFoco em **TUI** e `cargo test`.\n\n- [x] markdown\n- palette",
        1_700_000_120_000,
    );
    rich.files = vec![bridge_tui::protocol::FileRef {
        path: "relatorio.png".into(),
        kind: Some("image".into()),
        label: Some("relatorio.png".into()),
        byte_len: Some(2048),
        ..Default::default()
    }];
    rich.card = Some(bridge_tui::protocol::Card {
        id: Some("c1".into()),
        kind: "browser_task".into(),
        title: "Pesquisa concluída".into(),
        subtitle: Some("relatório pronto".into()),
        url: Some("https://example.com/relatorio".into()),
        status: Some("completed".into()),
    });
    rich.choices = vec![bridge_tui::protocol::Choice {
        id: "q1".into(),
        options: vec!["Detalhar".into(), "Resumir".into()],
        selected: None,
    }];
    app.controller.store.update(|s| s.messages = vec![rich]);
    let screen = render(&mut app, 160, 40);
    for expected in [
        "Plano",
        "Foco em TUI e cargo test.",
        "☑ markdown",
        "▣ relatorio.png",
        "image · 2 KB",
        "◎ Pesquisa concluída",
        "✓ done",
        "example.com  ↗",
        "↳ Detalhar",
        "⧉ copy",
    ] {
        assert!(screen.contains(expected), "missing {expected:?}\n{screen}");
    }
    assert!(!screen.contains("**TUI**"), "markers leaked\n{screen}");
    // File chip click opens the approval gate, dispatches nothing yet.
    let event = click(&app, &MouseAction::DownloadFile("relatorio.png".into()));
    app.handle_mouse(event).await;
    assert!(matches!(app.state().overlay, Some(Overlay::Approve { .. })));
    assert!(!fake.sent_methods().contains(&"download".to_string()));
    app.handle_key(key(KeyCode::Esc)).await;
    // Choice chip click sends the option through the bridge.
    render(&mut app, 160, 40);
    let event = click(&app, &MouseAction::SendChoice("Detalhar".into()));
    app.handle_mouse(event).await;
    let send = fake.last_request("send").expect("choice sent");
    assert_eq!(send["params"]["text"], json!("Detalhar"));
    // Right-click on the message copies it.
    render(&mut app, 160, 40);
    let hit = app
        .hits
        .iter()
        .find(|h| h.right && matches!(h.action, MouseAction::CopyMessage(_)))
        .expect("right-click copy hit")
        .clone();
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Right),
        column: hit.rect.x + 2,
        row: hit.rect.y,
        modifiers: KeyModifiers::NONE,
    })
    .await;
    assert!(app
        .state()
        .last_copied
        .as_ref()
        .is_some_and(|(t, _, _)| t.contains("# Plano")));
}

#[test]
fn welcome_suggestions_render() {
    let (mut app, _fake) = ready_app();
    app.controller.store.update(|s| s.messages.clear());
    let screen = render(&mut app, 160, 40);
    for expected in [
        "Hi, I'm your Muse.",
        "Ask me anything, or try one of these:",
        "What's on my plate today?",
        "Give me three ideas for this weekend",
    ] {
        assert!(screen.contains(expected), "missing {expected:?}\n{screen}");
    }
    assert!(app
        .hits
        .iter()
        .any(|h| matches!(h.action, MouseAction::SendChoice(_))));
}
