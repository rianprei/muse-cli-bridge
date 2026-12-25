//! Parity proof for the 53 TUI methods + hidden device methods
//! (matrix section 3). Dead cookie path: upstream methods fail fast
//! with fixed secret-free errors; local/workflow methods answer real.
use bridge_core::workflow::{EventLog, Workflow};
use bridge_core::Engine;
use bridge_protocol::methods::{required_params, METHODS};
use bridge_protocol::official::OfficialEngine;
use bridge_protocol::{Router, TuiBridge};
use serde_json::json;
use std::sync::Arc;
#[tokio::test]
async fn all_53_methods_dispatch_with_fixed_errors() {
    let home = std::env::temp_dir().join(format!("parity-methods-{}", std::process::id()));
    std::fs::create_dir_all(home.join(".config/muse-cli-bridge")).unwrap();
    std::env::set_var("HOME", &home);
    std::env::set_var("MUSE_CLI_BRIDGE_COOKIE_PATH", home.join("no-cookies.txt"));
    let engine = Arc::new(OfficialEngine::with_bin(
        "/nonexistent/muse",
        home.join("no-auth.json"),
    ));
    let router = Arc::new(Router::new(vec![engine.clone() as Arc<dyn Engine>]));
    let workflow = Workflow::new(engine, EventLog::new(home.join("events.jsonl")));
    let mut bridge = TuiBridge::new(router, workflow);
    assert_eq!(METHODS.len(), 53);
    for method in METHODS {
        if let Some(first) = required_params(method).first() {
            let r = bridge.handle(method, &json!({})).await;
            assert!(
                r["error"].as_str().unwrap_or("").contains(first),
                "{method} missing-param: {r}"
            );
        }
        let mut params = json!({});
        for req in required_params(method) {
            params[req] = match *req {
                "op" => json!("pin"),
                "decision" => json!("deny"),
                "kind" => json!("test"),
                "method" => json!("no.such.route"),
                "path" => json!("/nope"),
                _ => json!("parity-dummy"),
            };
        }
        if method == "shutdown" {
            continue;
        }
        let r = bridge.handle(method, &params).await;
        assert!(r.is_object(), "{method} shape: {r}");
        let err = r.get("error").and_then(|e| e.as_str()).unwrap_or("");
        assert!(!err.contains("unknown method"), "{method}: {r}");
        assert!(!err.contains("hatch_sess"), "{method} leaked: {r}");
    }
    for (method, params) in [
        ("device_status", json!({})),
        ("device_approvals", json!({})),
        (
            "device_approve",
            json!({"approval_id": "nope", "decision": "deny"}),
        ),
        ("device.mode", json!({})),
        ("device.workspaces", json!({})),
        (
            "device.workspaces.add",
            json!({"path": home.to_string_lossy()}),
        ),
        (
            "device.workspaces.remove",
            json!({"path": home.to_string_lossy()}),
        ),
        ("ping", json!({})),
    ] {
        let r = bridge.handle(method, &params).await;
        assert!(r.is_object(), "{method}: {r}");
        assert!(
            !r.get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("")
                .contains("unknown"),
            "{method}: {r}"
        );
    }
    let frame: serde_json::Value = serde_json::from_str(
        &bridge
            .handle_line("{\"id\":9,\"method\":\"ping\",\"params\":{}}")
            .await,
    )
    .unwrap();
    assert_eq!(frame["result"]["ok"], json!(true));
    let _ = std::fs::remove_dir_all(home);
}
