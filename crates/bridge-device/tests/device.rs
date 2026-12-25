use bridge_core::{ActivityStore, ApprovalMode};
use bridge_device::framing::*;
use bridge_device::{command_names, DeviceTools};
use serde_json::json;
use std::fs;
use std::path::PathBuf;

fn tools(mode: ApprovalMode) -> (DeviceTools, PathBuf) {
    let dir = std::env::temp_dir().join(format!("bridge-device-test-{}", uuid_like()));
    fs::create_dir_all(&dir).unwrap();
    let activity = ActivityStore::new(dir.join("activity"));
    (
        DeviceTools::with_activity(vec![dir.clone()], mode, activity),
        dir,
    )
}
fn uuid_like() -> String {
    format!(
        "{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

#[test]
fn thirty_nine_commands_unique() {
    let names = command_names();
    assert_eq!(names.len(), 39);
    let mut sorted = names.to_vec();
    sorted.sort();
    sorted.dedup();
    assert_eq!(sorted.len(), 39);
}

#[tokio::test]
async fn write_read_edit_search_roundtrip() {
    let (t, dir) = tools(ApprovalMode::Auto);
    let r = t
        .dispatch(
            "code.write",
            json!({"path": "a/b.txt", "content": "hello\nworld\n"}),
        )
        .await;
    assert_eq!(r["ok"], true, "{r}");
    let r = t.dispatch("code.read", json!({"path": "a/b.txt"})).await;
    assert!(r["payload"]["content"].as_str().unwrap().contains("hello"));
    let r = t
        .dispatch(
            "code.edit",
            json!({"path": "a/b.txt", "old_string": "world", "new_string": "rust"}),
        )
        .await;
    assert_eq!(r["ok"], true);
    let r = t.dispatch("code.search", json!({"query": "rust"})).await;
    assert_eq!(r["payload"]["count"], 1);
    let r = t.dispatch("file.sha256", json!({"path": "a/b.txt"})).await;
    assert_eq!(r["payload"]["sha256"].as_str().unwrap().len(), 64);
    fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn approval_and_escape_refusals() {
    let (t, dir) = tools(ApprovalMode::OnRequest);
    let r = t
        .dispatch("code.write", json!({"path": "x.txt", "content": "y"}))
        .await;
    assert_eq!(r["error"], "approval_required");
    let r = t
        .dispatch("code.read", json!({"path": "../etc/passwd"}))
        .await;
    assert_eq!(r["ok"], false);
    let r = t.dispatch("system.run", json!({"command": "pwd"})).await;
    assert_eq!(r["ok"], true, "safe form: {r}");
    let r = t
        .dispatch("system.run", json!({"command": "echo hi; rm -rf /"}))
        .await;
    assert_eq!(r["error"], "approval_required");
    fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn symlink_write_refused_and_batch_rules() {
    let (t, dir) = tools(ApprovalMode::Auto);
    fs::write(dir.join("real.txt"), "data").unwrap();
    std::os::unix::fs::symlink(dir.join("real.txt"), dir.join("link.txt")).unwrap();
    let r = t
        .dispatch("code.write", json!({"path": "link.txt", "content": "evil"}))
        .await;
    assert_eq!(r["ok"], false, "{r}");
    let r = t
        .dispatch(
            "device.batch",
            json!({"calls": [
                {"command": "bridge.health", "params": {}},
                {"command": "code.write", "params": {"path": "z", "content": "z"}}
            ]}),
        )
        .await;
    assert_eq!(r["payload"]["results"][0]["ok"], true);
    assert_eq!(r["payload"]["results"][1]["ok"], false);
    fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn background_shell_write_output() {
    let (t, dir) = tools(ApprovalMode::Auto);
    let r = t
        .dispatch("system.run", json!({"command": "cat", "background": true}))
        .await;
    let id = r["payload"]["shell_id"].as_str().unwrap().to_string();
    t.dispatch("shell.write", json!({"shell_id": id, "text": "ping\n"}))
        .await;
    let r = t
        .dispatch("shell.output", json!({"shell_id": id, "wait_s": 2}))
        .await;
    assert!(
        r["payload"]["output"].as_str().unwrap().contains("ping"),
        "{r}"
    );
    t.dispatch("shell.kill", json!({"shell_id": id})).await;
    fs::remove_dir_all(dir).ok();
}

#[tokio::test]
async fn output_cap_spills() {
    let (t, dir) = tools(ApprovalMode::Auto);
    let r = t
        .dispatch(
            "system.run",
            json!({"command": "head -c 400000 /dev/zero | tr '\0' 'y'"}),
        )
        .await;
    assert_eq!(r["payload"]["truncated"], true);
    assert!(r["payload"]["stdout"].as_str().unwrap().len() <= 262_144);
    assert!(r["payload"]["stdout"]
        .as_str()
        .unwrap()
        .contains("full output:"));
    fs::remove_dir_all(dir).ok();
}

#[test]
fn framing_roundtrips() {
    let frames = encode_service(7, b"hello service", Some(42)).unwrap();
    let mut asm = FrameAssembler::new();
    let mut record = None;
    for f in &frames {
        record = asm.feed(f).unwrap().or(record);
    }
    let (service, frame) = decode_service(&record.unwrap()).unwrap();
    assert_eq!(service, 7);
    assert_eq!(frame, b"hello service");
    let big = vec![b'x'; MAX_CHUNK_BYTES * 3];
    let frames = encode_service(1, &big, Some(9)).unwrap();
    assert!(frames.len() >= 3);
    let mut asm = FrameAssembler::new();
    let mut record = None;
    for f in frames.iter().rev() {
        record = asm.feed(f).unwrap().or(record);
    }
    assert!(record.is_some());
    let msg = json!({"type": "ping", "n": 1});
    let encoded = encode_control_message(&msg).unwrap();
    let mut dec = ControlMessageDecoder::new();
    assert!(dec.feed(&encoded[..3]).unwrap().is_empty());
    assert_eq!(dec.feed(&encoded[3..]).unwrap(), vec![msg]);
}
