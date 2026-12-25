use std::collections::HashSet;
use std::sync::Arc;

use bridge_core::workflow::{EventLog, Workflow};
use bridge_core::{ChatRequest, ChunkKind, Engine};
use bridge_protocol::methods::{required_params, METHODS};
use bridge_protocol::msp::parse_event;
use bridge_protocol::noise::{
    logical_route, route_for, routes, service_id, vm_asleep_error, NoisePeer,
};
use bridge_protocol::official::{prompt_from, OfficialEngine};
use bridge_protocol::{Router, TuiBridge};
use futures::StreamExt;
use serde_json::json;

#[test]
fn fifty_three_unique_methods() {
    assert_eq!(METHODS.len(), 53);
    let set: HashSet<_> = METHODS.iter().collect();
    assert_eq!(set.len(), 53);
    assert_eq!(required_params("send"), &["text"]);
    assert_eq!(required_params("approve"), &["approval_id", "decision"]);
    assert!(required_params("ping").is_empty());
}

#[test]
fn msp_parser_fixtures() {
    let line = json!({"payload_type": "run.output.delta", "payload": {"text": "hi"}});
    let delta = parse_event(&line.to_string()).unwrap();
    assert_eq!(delta.kind, ChunkKind::TextDelta);
    assert_eq!(delta.text, "hi");
    let line = json!({"payload_type": "run.terminal.completed", "payload": {"text": "done"}});
    assert_eq!(
        parse_event(&line.to_string()).unwrap().kind,
        ChunkKind::Final
    );
    let line = json!({"payload_type": "run.usage", "payload": {"tokens": 3}});
    assert_eq!(
        parse_event(&line.to_string()).unwrap().kind,
        ChunkKind::Usage
    );
    assert!(parse_event("not json").is_none());
    assert!(parse_event(&json!({"payload_type": "other", "payload": {}}).to_string()).is_none());
    assert!(
        parse_event(&json!({"payload_type": "run.output.delta", "payload": {}}).to_string())
            .is_none()
    );
    assert!(parse_event("[1,2]").is_none());
}

#[test]
fn prompt_from_last_user_message() {
    let req = ChatRequest::new(vec![
        json!({"role": "user", "content": "first"}),
        json!({"role": "assistant", "content": "reply"}),
        json!({"role": "user", "content": [{"text": "a"}, "b"]}),
    ]);
    assert_eq!(prompt_from(&req), "a\nb");
    assert_eq!(prompt_from(&ChatRequest::new(vec![])), "");
}

#[test]
fn route_table_and_services() {
    assert_eq!(routes().len(), 402);
    assert!(route_for("chat.stream").is_some());
    assert!(route_for("no.such.route").is_none());
    assert_eq!(logical_route("chat.send"), Some("chat.stream"));
    assert_eq!(logical_route("ideas.list"), Some("api.idea-cards.list"));
    assert_eq!(service_id("daemon"), Some(0));
    assert_eq!(service_id("yolk"), Some(5));
    assert_eq!(service_id("nope"), None);
    assert!(vm_asleep_error("HTTP 502 Bad Gateway"));
    assert!(!vm_asleep_error("all good"));
}

#[test]
fn noise_xx_handshake_and_transport_roundtrip() {
    let mut initiator = NoisePeer::initiator().unwrap();
    let mut responder = NoisePeer::responder().unwrap();
    let m1 = initiator.write_handshake(b"").unwrap();
    responder.read_handshake(&m1).unwrap();
    let m2 = responder.write_handshake(b"").unwrap();
    initiator.read_handshake(&m2).unwrap();
    let m3 = initiator.write_handshake(b"").unwrap();
    responder.read_handshake(&m3).unwrap();
    assert!(initiator.is_finished());
    assert!(responder.is_finished());
    let mut a = initiator.finish().unwrap();
    let mut b = responder.finish().unwrap();
    let cipher = a.encrypt(b"hello gateway").unwrap();
    assert_ne!(cipher, b"hello gateway");
    assert_eq!(b.decrypt(&cipher).unwrap(), b"hello gateway");
    let reply = b.encrypt(b"pong").unwrap();
    assert_eq!(a.decrypt(&reply).unwrap(), b"pong");
}

#[tokio::test]
async fn official_engine_streams_fake_muse() {
    let dir = std::env::temp_dir().join(format!("fake-muse-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("muse");
    let delta = json!({"payload_type": "run.output.delta", "payload": {"text": "oi"}});
    let fin = json!({"payload_type": "run.terminal.completed", "payload": {"text": "oi!"}});
    let script = format!(
        "#!/bin/sh\necho '{}'\necho garbage\necho '{}'\n",
        delta, fin
    );
    std::fs::write(&bin, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let engine = OfficialEngine::with_bin(bin.to_str().unwrap(), dir.join("auth.json"));
    let req = ChatRequest::new(vec![json!({"role": "user", "content": "oi"})]);
    let chunks: Vec<_> = engine
        .chat(req)
        .filter_map(|r| async move { r.ok() })
        .collect()
        .await;
    assert_eq!(chunks.len(), 2);
    assert_eq!(chunks[0].text, "oi");
    assert_eq!(chunks[1].kind, ChunkKind::Final);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn tui_bridge_frames_and_validation() {
    let engine = Arc::new(OfficialEngine::with_bin(
        "/nonexistent/muse",
        std::env::temp_dir().join("no-auth.json"),
    ));
    let router = Arc::new(Router::new(vec![engine.clone() as Arc<dyn Engine>]));
    let log_path =
        std::env::temp_dir().join(format!("tui-bridge-test-{}.jsonl", std::process::id()));
    let workflow = Workflow::new(engine, EventLog::new(log_path));
    let mut bridge = TuiBridge::new(router, workflow);
    let frame = |v: serde_json::Value| v.to_string();
    let pong: serde_json::Value = serde_json::from_str(
        &bridge
            .handle_line(&frame(json!({"id": 1, "method": "ping", "params": {}})))
            .await,
    )
    .unwrap();
    assert_eq!(pong["result"]["ok"], json!(true));
    let unknown: serde_json::Value = serde_json::from_str(
        &bridge
            .handle_line(&frame(json!({"id": 2, "method": "nope", "params": {}})))
            .await,
    )
    .unwrap();
    assert!(unknown["error"]
        .as_str()
        .unwrap()
        .contains("unknown method"));
    let missing: serde_json::Value = serde_json::from_str(
        &bridge
            .handle_line(&frame(json!({"id": 3, "method": "send", "params": {}})))
            .await,
    )
    .unwrap();
    assert!(missing["error"]
        .as_str()
        .unwrap()
        .contains("missing required param"));
    let bad: serde_json::Value =
        serde_json::from_str(&bridge.handle_line("not json").await).unwrap();
    assert_eq!(bad["error"], json!("invalid_json"));
    let raw: serde_json::Value = serde_json::from_str(
        &bridge
            .handle_line(&frame(
                json!({"id": 4, "method": "raw", "params": {"method": "no.such.route"}}),
            ))
            .await,
    )
    .unwrap();
    assert_eq!(raw["error"], json!("unknown_route"));
}
