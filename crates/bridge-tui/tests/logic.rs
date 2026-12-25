//! Logic tests: methods, formatting, clipboard, transport, controller.

use bridge_tui::clipboard::{copy_text_with, osc52_payload, CopyDeps};
use bridge_tui::format::*;
use bridge_tui::methods::{
    approval_detail, filter_methods, is_mutating_method, required_params, METHODS,
};
use bridge_tui::protocol::{ApprovalMode, Message, Role};
use bridge_tui::spawn::BridgeSpawnConfig;
use bridge_tui::transport::redact_stderr;
use bridge_tui::{App, BridgeClient, Controller, FakeTransport, SpawnTransport, Store};
use serde_json::json;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

#[test]
fn methods_are_exactly_53_unique_in_order() {
    assert_eq!(METHODS.len(), 53);
    let unique: HashSet<_> = METHODS.iter().collect();
    assert_eq!(unique.len(), 53, "duplicate method names");
    assert_eq!(METHODS[0], "connect");
    assert_eq!(METHODS[23], "shutdown");
    assert_eq!(METHODS[24], "voices");
    assert_eq!(METHODS[45], "grill");
    assert_eq!(METHODS[46], "request_approval");
    assert_eq!(METHODS[52], "worktree");
    for expected in [
        "raw",
        "event_log",
        "replay",
        "plan",
        "approve",
        "background",
    ] {
        assert!(METHODS.contains(&expected), "missing {expected}");
    }
}

#[test]
fn required_params_match_palette_contract() {
    assert_eq!(required_params("send"), &["text"]);
    assert_eq!(required_params("session_op"), &["op", "session_id"]);
    assert_eq!(required_params("approve"), &["approval_id", "decision"]);
    assert!(required_params("ping").is_empty());
    assert!(required_params("sessions").is_empty());
}

#[test]
fn palette_filter_substring_then_fuzzy() {
    assert_eq!(filter_methods(&METHODS, "voi"), vec!["voices", "voice"]);
    assert_eq!(filter_methods(&METHODS, "").len(), 53);
    let fuzzy = filter_methods(&METHODS, "sa");
    assert!(fuzzy.contains(&"session_archive"), "{fuzzy:?}");
    assert!(filter_methods(&METHODS, "zzzz").is_empty());
}

#[test]
fn mutating_gate_and_content_free_detail() {
    assert!(is_mutating_method("raw", &json!({"method": "feed.status"})));
    assert!(is_mutating_method("download", &json!({})));
    assert!(is_mutating_method("session_op", &json!({"op": "delete"})));
    assert!(!is_mutating_method("session_op", &json!({"op": "pin"})));
    assert!(!is_mutating_method("send", &json!({})));
    assert_eq!(
        approval_detail("raw", &json!({"secret": "x"})),
        "method=raw"
    );
    assert_eq!(
        approval_detail("session_op", &json!({"op": "delete"})),
        "method=session_op op=delete"
    );
}

#[test]
fn safe_detail_strips_escapes_and_bidi() {
    let dirty = "\x1b[31mred\x1b[0m\nline\ttwo \u{202e}evil\x07";
    assert_eq!(safe_detail(dirty, 4000), "red line two evil");
    assert_eq!(safe_detail(&"x".repeat(5000), 10).len(), 10);
}

#[test]
fn normalize_approvals_drops_malformed_dupes_and_decided() {
    let value = json!({"approvals": [
        {"approval_id": "a1", "action": "system.run", "detail": "ls", "status": "pending"},
        {"approval_id": "a1", "action": "dup", "detail": "dup"},
        {"approval_id": "a2", "action": "x", "detail": "y", "status": "approved"},
        {"approval_id": "", "action": "x"},
        {"nope": true},
        {"approval_id": "a3", "action": "code.write", "detail": "\x1b[31mfile"}
    ]});
    let decided: HashSet<String> = ["a3".to_string()].into_iter().collect();
    let rows = normalize_approvals(&value, &decided, 50);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].approval_id, "a1");
    let rows = normalize_approvals(&value, &HashSet::new(), 50);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].detail, "file");
}

#[test]
fn merge_messages_by_seq_and_card() {
    let a = Message::new(1, Role::User, "hi", 0);
    let mut card_old = Message::new(2, Role::Assistant, "", 0);
    card_old.card = Some(bridge_tui::protocol::Card {
        id: Some("c1".into()),
        title: "old".into(),
        ..Default::default()
    });
    let mut card_new = card_old.clone();
    card_new.seq = 3;
    card_new.card.as_mut().unwrap().title = "new".into();
    let merged = merge_messages(&[a, card_old], &[card_new]);
    assert_eq!(merged.len(), 2);
    assert_eq!(merged[1].card.as_ref().unwrap().title, "new");
}

#[test]
fn format_helpers() {
    assert_eq!(truncate("hello world", 5), "hell…");
    assert_eq!(truncate("hi", 5), "hi");
    assert_eq!(
        one_line("**bold** [label](http://x)  text"),
        "bold label text"
    );
    assert_eq!(host("https://www.example.com/a"), "example.com");
    assert_eq!(file_name("/a/b/c.txt?x=1"), "c.txt");
    assert!(fuzzy_score("ses", "sessions") > 0.0);
    assert_eq!(fuzzy_score("zzz", "sessions"), -1.0);
    assert_eq!(workspace_count_label(None), "workspaces indisponíveis");
    assert_eq!(workspace_count_label(Some(1)), "1 workspace");
    assert_eq!(workspace_count_label(Some(3)), "3 workspaces");
    assert_eq!(approval_poll_delay_ms(0), 2000);
    assert_eq!(approval_poll_delay_ms(1), 4000);
    assert_eq!(approval_poll_delay_ms(9), 30_000);
    assert_eq!(cadence(Some("interval@6h")), "Every 6 hours");
    assert_eq!(cadence(Some("daily@08:39:00")), "Daily at 8:39 AM");
    assert_eq!(count_unread(&json!({"counts": {"a": 2, "b": 3}})), Some(5));
    assert_eq!(
        ApprovalMode::parse(Some(&json!("bogus"))),
        ApprovalMode::OnRequest
    );
    assert_eq!(ApprovalMode::OnRequest.next(), ApprovalMode::Trusted);
}

#[test]
fn transcript_markdown_speakers() {
    let messages = vec![
        Message::new(1, Role::User, "oi", 0),
        Message::new(2, Role::Assistant, "olá", 0),
        Message::new(3, Role::Assistant, "  ", 0),
    ];
    assert_eq!(transcript_markdown(&messages), "**You**: oi\n**Muse**: olá");
}

#[test]
fn redact_stderr_hides_secrets() {
    let out = redact_stderr("Authorization: Bearer abcdefgh12345678 token=hunter2secret");
    assert!(!out.contains("abcdefgh12345678"), "{out}");
    assert!(!out.contains("hunter2secret"), "{out}");
    let jwt = redact_stderr("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.signaturepart");
    assert!(!jwt.contains("eyJ"), "{jwt}");
    assert_eq!(redact_stderr("plain log line"), "plain log line");
}

#[test]
fn osc52_and_clipboard_fallbacks() {
    assert_eq!(osc52_payload("hi"), "\x1b]52;c;aGk=\x07");
    // TTY: OSC52 claims success.
    let written = Arc::new(std::sync::Mutex::new(String::new()));
    let sink = written.clone();
    let mut deps = CopyDeps {
        is_tty: true,
        write: Box::new(move |chunk| sink.lock().unwrap().push_str(chunk)),
        which: Box::new(|_| false),
        spawn: Box::new(|_, _| false),
        home: None,
    };
    let res = copy_text_with("hello", &mut deps);
    assert!(res.ok && res.via == "osc52");
    assert!(written.lock().unwrap().contains("aGVsbG8="));
    // No TTY, no tools: private 0600 file.
    let home = std::env::temp_dir().join(format!("bridge-tui-clip-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    let mut deps = CopyDeps {
        is_tty: false,
        write: Box::new(|_| {}),
        which: Box::new(|_| false),
        spawn: Box::new(|_, _| false),
        home: Some(home.clone()),
    };
    let res = copy_text_with("segredo", &mut deps);
    assert!(res.ok && res.via == "file", "{res:?}");
    let file = home.join(".config/muse-cli/clipboard.txt");
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "segredo");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let _ = std::fs::remove_dir_all(&home);
}

#[tokio::test]
async fn fake_transport_request_event_and_error() {
    let fake = Arc::new(FakeTransport::new());
    let client = BridgeClient::new(fake.clone());
    let res = client.call("ping", json!({})).await.unwrap();
    assert_eq!(res["pong"], json!(true));
    fake.inject_event("connection", json!({"state": "online"}));
    // Give the dispatcher a turn, then drain.
    tokio::task::yield_now().await;
    let events = client.poll_events();
    assert!(
        events.iter().any(|(name, _)| name == "connection"),
        "{events:?}"
    );
    fake.set_error("status", json!({"kind": "auth", "message": "expired"}));
    let err = client.call("status", json!({})).await.unwrap_err();
    assert_eq!(err.kind, "auth");
    assert_eq!(fake.sent_methods(), vec!["ping", "status"]);
}

#[tokio::test]
async fn request_times_out_without_reply() {
    let fake = Arc::new(FakeTransport::with_responder(|_| Vec::new()));
    let client = BridgeClient::new(fake);
    let err = client
        .call_timeout("ping", json!({}), Duration::from_millis(50))
        .await
        .unwrap_err();
    assert_eq!(err.kind, "timeout");
}

#[tokio::test]
async fn spawn_transport_round_trip() {
    // A tiny shell bridge: answer every line with a fixed pong frame.
    let config = BridgeSpawnConfig {
        program: "sh".to_string(),
        args: vec![
            "-c".to_string(),
            "while IFS= read -r line; do echo '{\"id\":1,\"result\":{\"pong\":true}}'; done"
                .to_string(),
        ],
        env: Vec::new(),
        cwd: None,
        stderr_log: None,
    };
    let transport = SpawnTransport::spawn(&config);
    let client = BridgeClient::new(transport);
    let res = client
        .call_timeout("ping", json!({}), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(res["pong"], json!(true));
    client.close().await;
}

#[tokio::test]
async fn boot_with_fake_reaches_ready() {
    let fake = Arc::new(FakeTransport::new());
    fake.set_result(
        "sessions",
        json!({"sessions": [
            {"session_id": null, "title": "main chat", "updated_at_ms": 0, "unread": 0},
            {"session_id": "s2", "title": "side", "updated_at_ms": 0, "unread": 2}
        ]}),
    );
    let app = App::with_transport(fake.clone());
    app.controller.boot().await;
    // Background refreshes (sessions/mode/approvals) settle async.
    for _ in 0..50 {
        if app.state().sessions.data.as_ref().map(|d| d.len()) == Some(2) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let state = app.state();
    assert_eq!(state.phase, bridge_tui::BootPhase::Ready);
    assert_eq!(state.vm_id, "fake-vm-0001");
    assert_eq!(state.sessions.data.unwrap().len(), 2);
    assert!(fake.sent_methods().contains(&"connect".to_string()));
}

#[tokio::test]
async fn boot_auth_error_lands_on_sign_in_phase() {
    let fake = Arc::new(FakeTransport::new());
    fake.set_error(
        "connect",
        json!({"kind": "auth", "message": "login expired"}),
    );
    let app = App::with_transport(fake);
    app.controller.boot().await;
    assert_eq!(app.state().phase, bridge_tui::BootPhase::Auth);
    assert_eq!(app.state().phase_detail, "login expired");
}

#[tokio::test]
async fn dispatch_mutating_opens_modal_and_deny_is_noop() {
    let fake = Arc::new(FakeTransport::new());
    let ctl = Controller::new(BridgeClient::new(fake.clone()), Store::default());
    ctl.dispatch_method("download", json!({"path": "/tmp/x"}))
        .await;
    assert!(matches!(
        ctl.state().overlay,
        Some(bridge_tui::Overlay::Approve { .. })
    ));
    assert!(
        fake.sent_methods().is_empty(),
        "nothing dispatched before approval"
    );
    ctl.decide_approval("deny").await;
    assert!(fake.sent_methods().is_empty(), "deny dispatched something");
    assert!(ctl.state().overlay.is_none());
    // Approve path dispatches exactly once.
    ctl.dispatch_method("download", json!({"path": "/tmp/x"}))
        .await;
    ctl.decide_approval("approve").await;
    assert_eq!(fake.sent_methods(), vec!["download"]);
}

#[tokio::test]
async fn approval_mode_cycles_and_persists_via_bridge() {
    let fake = Arc::new(FakeTransport::new());
    let ctl = Controller::new(BridgeClient::new(fake.clone()), Store::default());
    assert_eq!(ctl.toggle_approval_mode().await, ApprovalMode::Trusted);
    assert_eq!(ctl.toggle_approval_mode().await, ApprovalMode::Auto);
    assert_eq!(ctl.toggle_approval_mode().await, ApprovalMode::OnRequest);
    assert_eq!(
        fake.sent_methods(),
        vec!["device.mode", "device.mode", "device.mode"]
    );
}

#[tokio::test]
async fn device_approval_event_surfaces_and_ctrl_g_decides() {
    let fake = Arc::new(FakeTransport::new());
    fake.set_result(
        "device_approvals",
        json!({"approvals": [{"approval_id": "a1", "action": "system.run", "detail": "ls -la"}]}),
    );
    let ctl = Controller::new(BridgeClient::new(fake.clone()), Store::default());
    ctl.store.update(|s| s.phase = bridge_tui::BootPhase::Ready);
    ctl.handle_event(
        "device.approval",
        &json!({"approval_id": "a1", "action": "system.run", "detail": "ls -la"}),
    );
    assert_eq!(
        ctl.state().right_panel_section,
        bridge_tui::PanelSection::Aprovacoes
    );
    ctl.decide_next_device_approval("approve").await;
    let decide = fake
        .last_request("device_approve")
        .expect("device_approve sent");
    assert_eq!(decide["params"]["approval_id"], json!("a1"));
    assert_eq!(decide["params"]["decision"], json!("approve"));
}

#[tokio::test]
async fn demo_transport_boots_sends_and_settles_approval() {
    let app = App::with_transport(bridge_tui::demo_transport());
    app.controller.boot().await;
    for _ in 0..100 {
        let state = app.state();
        if state.sessions.data.as_ref().map(|d| d.len()) == Some(3)
            && state.device_approvals.len() == 1
        {
            break;
        }
        app.controller.poll_bridge_events();
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let state = app.state();
    assert_eq!(state.phase, bridge_tui::BootPhase::Ready);
    assert_eq!(state.sessions.data.unwrap().len(), 3);
    assert_eq!(state.messages.len(), 4);
    assert!(state.messages.iter().any(|m| m.card.is_some()));
    assert_eq!(state.device_approvals[0].approval_id, "demo-approval-1");
    // Send streams draft/message/idle back through the event queue.
    app.controller.send("oi demo", &[]).await;
    for _ in 0..100 {
        app.controller.poll_bridge_events();
        if !app.state().awaiting && app.state().pending.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let state = app.state();
    assert!(!state.awaiting, "demo send never settled");
    assert!(state
        .messages
        .iter()
        .any(|m| m.text.contains("Recebi: **oi demo**")));
    // The pending demo approval really settles by exact id.
    assert!(
        app.controller
            .decide_device_approval("demo-approval-1", "approve")
            .await
    );
    assert!(app.state().device_approvals.is_empty());
}

#[test]
fn spawn_default_targets_bridge_subcommand() {
    let config = BridgeSpawnConfig::default();
    assert_eq!(config.args, vec!["bridge".to_string()]);
}
