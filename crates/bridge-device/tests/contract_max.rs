//! Bridge-anything maximization contract: descriptor/dispatch/docs drift
//! guard, strict validation, dry-run, idempotency, audit duration and
//! dispatch evidence for the 10 host commands beyond the original 39.
use bridge_core::{ActivityStore, ApprovalMode};
use bridge_device::{command_names, commands_v2, is_mutating, DeviceTools};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;

fn setup(mode: ApprovalMode) -> (DeviceTools, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "contract-max-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let activity = ActivityStore::new(dir.join("activity"));
    (
        DeviceTools::with_activity(vec![dir.clone()], mode, activity),
        dir,
    )
}

#[test]
fn descriptor_dispatch_and_docs_do_not_drift() {
    let descriptor = commands_v2();
    let advertised: BTreeSet<&str> = descriptor
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    let dispatchable: BTreeSet<&str> = command_names().iter().copied().collect();
    assert_eq!(advertised, dispatchable, "descriptor != COMMAND_NAMES");
    assert_eq!(dispatchable.len(), 49);
    for (name, spec) in descriptor.as_object().unwrap() {
        assert!(
            spec["description"].as_str().is_some_and(|d| d.len() > 10),
            "{name} description"
        );
        for section in ["required", "optional"] {
            for (param, decl) in spec[section].as_object().unwrap() {
                assert!(
                    ["string", "integer", "number", "boolean", "array"]
                        .contains(&decl["type"].as_str().unwrap_or("")),
                    "{name}.{param} type"
                );
            }
        }
    }
    // Every command is documented in BRIDGE.md (version drift guard).
    let bridge_md = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../BRIDGE.md");
    let docs = fs::read_to_string(&bridge_md).expect("BRIDGE.md readable");
    for name in command_names() {
        assert!(docs.contains(name), "BRIDGE.md missing {name}");
    }
    // Approval classification: sensitive reads are gated, host reads are not.
    for gated in [
        "clipboard.get",
        "clipboard.set",
        "notify.send",
        "service.restart",
        "journal.tail",
    ] {
        assert!(is_mutating(gated), "{gated} must be approval-gated");
    }
    for open in [
        "service.status",
        "disk.info",
        "battery.info",
        "window.list",
        "docker.list",
    ] {
        assert!(!is_mutating(open), "{open} must be read-only");
    }
}

#[tokio::test]
async fn strict_validation_dry_run_idempotency_and_audit() {
    let (t, dir) = setup(ApprovalMode::OnRequest);
    // Unknown param / wrong type / missing required: refused, no coercion.
    for (cmd, params) in [
        ("code.read", json!({"path": "a", "bogus": 1})),
        ("code.read", json!({"path": 3})),
        ("code.read", json!({})),
        ("disk.info", json!({"all": "yes"})),
    ] {
        let r = t.dispatch(cmd, params).await;
        assert_eq!(r["error"], "invalid_params", "{cmd}: {r}");
    }
    // Dry-run previews without approval and without mutation.
    let r = t
        .dispatch(
            "code.write",
            json!({"path": "dry.txt", "content": "x", "dry_run": true}),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["payload"]["dry_run"], true);
    assert!(!dir.join("dry.txt").exists(), "dry-run must not write");
    let r = t
        .dispatch(
            "service.restart",
            json!({"unit": "muse-cli-bridge", "dry_run": true}),
        )
        .await;
    assert_eq!(r["error"], "self_restart_refused");
    let r = t
        .dispatch("system.run", json!({"command": "pwd", "dry_run": true}))
        .await;
    assert_eq!(r["payload"]["preview"]["safe_form"], true);

    // Idempotency: replay returns the stored result, conflict is refused,
    // and the file is written exactly once (second content never lands).
    let (t, dir) = setup(ApprovalMode::Auto);
    let first = t
        .dispatch(
            "code.write",
            json!({"path": "once.txt", "content": "first", "idempotency_key": "k-1"}),
        )
        .await;
    assert_eq!(first["ok"], true, "{first}");
    fs::write(dir.join("once.txt"), "tampered").unwrap();
    let replay = t
        .dispatch(
            "code.write",
            json!({"path": "once.txt", "content": "first", "idempotency_key": "k-1"}),
        )
        .await;
    assert_eq!(replay["payload"]["idempotent_replay"], true);
    assert_eq!(
        fs::read_to_string(dir.join("once.txt")).unwrap(),
        "tampered",
        "replay must not re-execute"
    );
    let conflict = t
        .dispatch(
            "code.write",
            json!({"path": "once.txt", "content": "other", "idempotency_key": "k-1"}),
        )
        .await;
    assert_eq!(conflict["error"], "idempotency_conflict");

    // Audit: invoke events carry duration_ms and no argument values.
    let events = t.dispatch("activity.list", json!({"limit": 20})).await;
    let list = events["payload"]["events"].as_array().unwrap();
    assert!(
        list.iter().any(|e| e.get("duration_ms").is_some()),
        "duration_ms in audit: {list:?}"
    );
    assert!(
        !serde_json::to_string(&list).unwrap().contains("first"),
        "audit must not store argument values"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn host_commands_dispatch_with_honest_errors() {
    let (t, dir) = setup(ApprovalMode::Auto);
    // Each new command is dispatchable; on a host without the tool it
    // returns its fixed unavailable code, never unknown_command.
    for (cmd, params) in [
        ("clipboard.get", json!({})),
        (
            "clipboard.set",
            json!({"text": "bridge-contract-test", "dry_run": true}),
        ),
        (
            "notify.send",
            json!({"title": "bridge", "body": "test", "dry_run": true}),
        ),
        (
            "service.status",
            json!({"unit": "muse-bridge-healthcheck.timer"}),
        ),
        ("service.restart", json!({"unit": "muse-cli-bridge"})),
        ("journal.tail", json!({"lines": 2})),
        ("disk.info", json!({})),
        ("battery.info", json!({})),
        ("window.list", json!({})),
        ("docker.list", json!({"limit": 2})),
    ] {
        let r: Value = t.dispatch(cmd, params).await;
        let error = r.get("error").and_then(|e| e.as_str()).unwrap_or("");
        assert_ne!(error, "unknown_command", "{cmd}: {r}");
        assert!(r.get("ok").is_some(), "{cmd} shape: {r}");
    }
    // Self-restart is always refused; battery always answers honestly.
    let r = t
        .dispatch(
            "service.restart",
            json!({"unit": "muse-cli-bridge.service"}),
        )
        .await;
    assert_eq!(r["error"], "self_restart_refused");
    let r = t.dispatch("battery.info", json!({})).await;
    assert_eq!(r["ok"], true);
    assert!(r["payload"]["present"].is_boolean());
    let r = t.dispatch("disk.info", json!({})).await;
    assert_eq!(r["ok"], true, "{r}");
    assert!(
        r["payload"]["filesystems"][0]["size_bytes"]
            .as_u64()
            .unwrap_or(0)
            > 0
    );
    // Batch: new read-only host commands allowed, sensitive reads refused.
    let r = t
        .dispatch(
            "device.batch",
            json!({"calls": [
                {"command": "disk.info", "params": {}},
                {"command": "clipboard.get", "params": {}},
                {"command": "battery.info", "params": {"bogus": 1}}
            ]}),
        )
        .await;
    let results = r["payload"]["results"].as_array().unwrap();
    assert_eq!(results[0]["ok"], true);
    assert_eq!(results[1]["error"], "refused_in_batch");
    assert_eq!(results[2]["error"], "invalid_params");
    let _ = fs::remove_dir_all(&dir);
}
