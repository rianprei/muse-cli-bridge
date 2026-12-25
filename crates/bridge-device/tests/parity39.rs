//! Parity dispatch proof for all 39 device commands (matrix section 2)
//! plus approval/path-safety rows (sections 6-7).
use bridge_core::{ActivityStore, ApprovalMode};
use bridge_device::{command_names, is_mutating, DeviceTools};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
fn setup(mode: ApprovalMode) -> (DeviceTools, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "parity39-{}-{}-{}",
        std::process::id(),
        mode.as_str(),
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
fn assert_known(r: &Value, cmd: &str) {
    assert!(r.get("ok").is_some(), "{cmd} shape: {r}");
    let err = r.get("error").and_then(|e| e.as_str()).unwrap_or("");
    assert!(!err.contains("unknown"), "{cmd} unknown: {r}");
}
#[tokio::test]
async fn all_39_commands_dispatch() {
    let (t, dir) = setup(ApprovalMode::Auto);
    for args in [
        ["init", "-q"].as_slice(),
        ["config", "user.email", "t@t"].as_slice(),
        ["config", "user.name", "t"].as_slice(),
    ] {
        std::process::Command::new("git")
            .args(args)
            .current_dir(&dir)
            .output()
            .unwrap();
    }
    fs::write(dir.join("seed.txt"), "seed line\n").unwrap();
    std::process::Command::new("git")
        .args(["add", "."])
        .current_dir(&dir)
        .output()
        .unwrap();
    std::process::Command::new("git")
        .args(["commit", "-qm", "seed"])
        .current_dir(&dir)
        .output()
        .unwrap();
    let mut seen: Vec<&str> = Vec::new();
    macro_rules! call {
        ($cmd:expr, $params:expr) => {{
            let r = t.dispatch($cmd, $params).await;
            assert_known(&r, $cmd);
            seen.push($cmd);
            r
        }};
    }
    call!("bridge.health", json!({}));
    call!("system.info", json!({}));
    call!("activity.config", json!({}));
    call!("activity.list", json!({"limit": 5}));
    call!("activity.correct", json!({"task_id": "t1", "text": "note"}));
    call!("code.mkdir", json!({"path": "sub"}));
    call!(
        "code.write",
        json!({"path": "sub/a.txt", "content": "hello rust\n"})
    );
    call!("code.read", json!({"path": "sub/a.txt"}));
    call!(
        "code.edit",
        json!({"path": "sub/a.txt", "old_string": "rust", "new_string": "parity"})
    );
    call!("code.list", json!({"path": "sub"}));
    call!("code.search", json!({"query": "parity"}));
    call!("code.copy", json!({"src": "sub/a.txt", "dst": "sub/b.txt"}));
    call!(
        "code.rename",
        json!({"src": "sub/b.txt", "dst": "sub/c.txt"})
    );
    call!("code.delete", json!({"path": "sub/c.txt"}));
    call!("file.info", json!({"path": "sub/a.txt"}));
    call!("file.sha256", json!({"path": "sub/a.txt"}));
    call!(
        "file.read_base64",
        json!({"path": "sub/a.txt", "offset": 0, "length": 4})
    );
    call!(
        "file.write_base64",
        json!({"path": "sub/bin.dat", "base64": "aGk=", "offset": 0})
    );
    call!("file.search", json!({"query": "parity"}));
    call!("git.branch", json!({}));
    call!("git.status", json!({}));
    call!("git.log", json!({"limit": 3}));
    call!("git.diff", json!({}));
    call!(
        "net.check",
        json!({"host": "127.0.0.1", "port": 9, "timeout_s": 1})
    );
    call!("pkg.info", json!({"name": "cargo"}));
    call!("process.list", json!({"limit": 5}));
    let r = call!("process.kill", json!({"pid": 1}));
    assert_eq!(r["ok"], false, "pid 1 must be refused");
    call!("screen.capture", json!({"path": "shot.png"}));
    call!(
        "device.batch",
        json!({"calls": [{"command": "bridge.health", "params": {}}]})
    );
    call!(
        "device.batch_write",
        json!({"calls": [{"command": "code.write", "params": {"path": "sub/batch.txt", "content": "b"}}]})
    );
    let r = call!("system.run", json!({"command": "cat", "background": true}));
    let sid = r["payload"]["shell_id"]
        .as_str()
        .unwrap_or("bg1")
        .to_string();
    call!("shell.list", json!({}));
    call!("shell.write", json!({"shell_id": sid, "text": "ping\n"}));
    call!("shell.output", json!({"shell_id": sid, "wait_s": 2}));
    call!("shell.pause", json!({"shell_id": sid}));
    call!("shell.resume", json!({"shell_id": sid}));
    call!("shell.kill", json!({"shell_id": sid}));
    call!("activity.pause", json!({}));
    let r = t
        .dispatch("code.write", json!({"path": "paused.txt", "content": "x"}))
        .await;
    assert_eq!(r["ok"], false, "mutating refused while paused: {r}");
    call!("activity.resume", json!({}));
    seen.sort();
    seen.dedup();
    assert_eq!(seen.len(), 39, "dispatched: {seen:?}");
    for name in seen.iter() {
        assert!(command_names().contains(name), "unknown {name}");
    }
    assert_eq!(
        command_names().iter().filter(|n| is_mutating(n)).count(),
        22
    );
    let _ = fs::remove_dir_all(dir);
}
#[tokio::test]
async fn approval_modes_and_path_safety() {
    for (mode, write_ok) in [
        (ApprovalMode::OnRequest, false),
        (ApprovalMode::Trusted, true),
        (ApprovalMode::Auto, true),
    ] {
        let (t, dir) = setup(mode);
        let r = t
            .dispatch("code.write", json!({"path": "x.txt", "content": "y"}))
            .await;
        assert_eq!(r["ok"], write_ok, "{mode:?}: {r}");
        let r = t
            .dispatch("system.run", json!({"command": "echo hi"}))
            .await;
        assert_eq!(
            r["ok"],
            mode == ApprovalMode::Auto,
            "shell gate {mode:?}: {r}"
        );
        let r = t
            .dispatch("code.read", json!({"path": "../../etc/passwd"}))
            .await;
        assert_eq!(r["ok"], false, "escape refused {mode:?}");
        let _ = fs::remove_dir_all(dir);
    }
}
