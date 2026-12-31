//! Offline device link/auth/host tests: fake HTTP, fake transport,
//! approval inbox, and a loopback websocket Noise responder.
use std::collections::{HashMap, VecDeque};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use bridge_core::{ActivityStore, ApprovalMode};
use bridge_device::auth::{load_cookies, AuthError, AuthHttp, DeviceAuth, VmCredentials};
use bridge_device::framing::{
    body_chunk_frame, bytes_field, decode_service, decode_service_frame, encode_control_message,
    encode_service, new_chunk_id, uint_field, ControlMessageDecoder, DedupeJournal, DeviceLock,
    FrameAssembler, ServiceFrame,
};
use bridge_device::host::{self, DevicePaths};
use bridge_device::link::{DeviceLink, LinkConfig, LinkError, LinkResult, LinkTransport};
use bridge_device::{commands_v2, normalize_otp, safe_error_code, DeviceTools};
use serde_json::{json, Value};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("bridge-device-{tag}-{}", uuid_like()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}
fn uuid_like() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}
fn write_private(path: &PathBuf, value: &Value) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("{value}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}
fn mode_of(path: &PathBuf) -> u32 {
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[derive(Default)]
struct FakeHttp {
    responses: Mutex<HashMap<String, VecDeque<Result<Value, &'static str>>>>,
    calls: Mutex<Vec<(String, String, bool, Value)>>,
}
impl FakeHttp {
    fn on(&self, suffix: &str, response: Value) {
        self.responses
            .lock()
            .unwrap()
            .entry(suffix.to_string())
            .or_default()
            .push_back(Ok(response));
    }
    fn calls(&self) -> Vec<(String, String, bool, Value)> {
        self.calls.lock().unwrap().clone()
    }
}
#[async_trait]
impl AuthHttp for FakeHttp {
    async fn request(
        &self,
        method: &str,
        url: &str,
        bearer: Option<&str>,
        body: Option<Value>,
        failure: &'static str,
    ) -> Result<Value, AuthError> {
        self.calls.lock().unwrap().push((
            method.to_string(),
            url.to_string(),
            bearer.is_some(),
            body.unwrap_or(Value::Null),
        ));
        let mut map = self.responses.lock().unwrap();
        for (suffix, queue) in map.iter_mut() {
            if url.ends_with(suffix.as_str()) {
                if let Some(result) = queue.pop_front() {
                    return result.map_err(AuthError);
                }
            }
        }
        Err(AuthError(failure))
    }
}

#[tokio::test]
async fn enroll_full_flow_and_status_secret_free() {
    let dir = temp_dir("enroll");
    let state = dir.join("device.json");
    write_private(&state, &json!({"registered": true, "keep": 1}));
    let http = Arc::new(FakeHttp::default());
    http.on("/api/sdk-tokens", json!({"tokens": []}));
    http.on(
        "/api/sdk-tokens",
        json!({"token": "mgst_test", "sdkToken": {"id": "sdk1"}}),
    );
    http.on("/hatch/auth/start", json!({"access_token": "start-token"}));
    http.on("/hatch/auth/login_options", json!({}));
    http.on("/hatch/auth/send_otp", json!({"auth_state": "state-1"}));
    http.on(
        "/hatch/auth/confirm_otp",
        json!({"abra_access_token": "abra-1"}),
    );
    http.on(
        "/device_token/mint",
        json!({"payload": {
        "access_token": "dev-access", "refresh_token": "dev-refresh"}}),
    );
    http.on(
        "/fetch_vms",
        json!({"vm_list": [
        {"vm_id": "vm-1", "vm_auth_token": "vm-token"}]}),
    );
    let auth = DeviceAuth::with_http(state.clone(), http.clone());
    let sent = auth.enroll(Some("a@b.c"), None).await.unwrap();
    assert_eq!(sent["status"], "code_sent");
    assert_eq!(auth.status()["code_pending"], true);
    let done = auth.enroll(None, Some("12 34-56")).await.unwrap();
    assert_eq!(done["status"], "enrolled");
    let status = auth.status();
    assert_eq!(status["enrolled"], true);
    let status_text = status.to_string();
    for secret in ["mgst_test", "dev-access", "vm-token", "abra-1"] {
        assert!(!status_text.contains(secret));
    }
    assert_eq!(mode_of(&state), 0o600);
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&state).unwrap()).unwrap();
    assert_eq!(raw["keep"], 1, "unrelated sections preserved");
    assert!(raw["agent"].get("pending").is_none());
    assert!(auth.node_id().unwrap().starts_with("homelink-"));
    assert_eq!(auth.vm_credentials().unwrap().vm_id, "vm-1");
    let calls = http.calls();
    let confirm = calls.iter().find(|c| c.1.ends_with("confirm_otp")).unwrap();
    assert_eq!(confirm.3["otp_code"], "123456");
    let issue = calls
        .iter()
        .find(|c| c.0 == "POST" && c.1.ends_with("sdk-tokens"))
        .unwrap();
    assert_eq!(issue.3["termsVersion"], "2026-10-02-en");
    // Already enrolled: no further HTTP.
    let before = http.calls().len();
    let again = auth.enroll(Some("a@b.c"), None).await.unwrap();
    assert_eq!(again["status"], "already_enrolled");
    assert_eq!(http.calls().len(), before);
}

#[tokio::test]
async fn refresh_rotates_and_rejects_unchanged_or_stale() {
    let dir = temp_dir("refresh");
    let state = dir.join("device.json");
    write_private(
        &state,
        &json!({"agent": {
        "sdk_token": "mgst_test", "node_id": "homelink-abc123",
        "device": {"access_token": "old-access",
                   "refresh_token": "hatch_refresh:old-refresh"},
        "vm": {"vm_id": "vm-1", "vm_auth_token": "stale-vm"}}}),
    );
    let http = Arc::new(FakeHttp::default());
    http.on(
        "/device_token/refresh",
        json!({
        "access_token": "new-access", "refresh_token": "new-refresh"}),
    );
    http.on(
        "/fetch_vms",
        json!({"vm_list": [
        {"vm_id": "vm-1", "vm_auth_token": "stale-vm"},
        {"vm_id": "vm-1", "vm_auth_token": "fresh-vm"}]}),
    );
    let auth = DeviceAuth::with_http(state.clone(), http.clone());
    let result = auth.refresh().await.unwrap();
    assert_eq!(result["status"], "refreshed");
    assert_eq!(auth.vm_credentials().unwrap().vm_auth_token, "fresh-vm");
    // Unchanged pair must fail cleanly (single-use token protection).
    http.on(
        "/device_token/refresh",
        json!({
        "access_token": "new-access", "refresh_token": "new-refresh"}),
    );
    assert_eq!(auth.refresh().await.unwrap_err().0, "refresh_failed");
    // Not enrolled at all.
    let empty = DeviceAuth::with_http(dir.join("empty.json"), http.clone());
    assert_eq!(empty.refresh().await.unwrap_err().0, "not_enrolled");
    assert_eq!(
        empty
            .enroll(Some("bad\u{1}contact"), None)
            .await
            .unwrap_err()
            .0,
        "invalid_contact"
    );
}

#[test]
fn otp_and_cookie_and_error_code_shapes() {
    assert_eq!(normalize_otp("１２３４５６").unwrap(), "123456");
    assert_eq!(normalize_otp("12345").unwrap_err().0, "otp_format");
    assert_eq!(safe_error_code(Some("approval_denied")), "approval_denied");
    assert_eq!(safe_error_code(Some("leak: token value")), "command_failed");
    assert_eq!(safe_error_code(None), "command_failed");
    let dir = temp_dir("cookie");
    let jar = dir.join("cookies.txt");
    std::fs::write(
        &jar,
        ".muse.ai\tTRUE\t/\tTRUE\t0\thatch_sess\tabc\n\
        .muse.ai\tTRUE\t/\tTRUE\t0\tother\txyz\n",
    )
    .unwrap();
    assert_eq!(load_cookies(&jar).unwrap(), "hatch_sess=abc; other=xyz");
    std::fs::write(&jar, "{\"cookies\": {\"hatch_sess\": \"zzz\"}}").unwrap();
    assert_eq!(load_cookies(&jar).unwrap(), "hatch_sess=zzz");
    std::fs::write(&jar, "nothing here").unwrap();
    assert!(load_cookies(&jar).is_err());
}

#[test]
fn framing_service_frames_assembler_and_commands() {
    // Response frame decode.
    let mut resp = uint_field(1, 200);
    resp.extend(bytes_field(3, b"hello"));
    resp.extend(uint_field(4, 1));
    let mut frame = uint_field(1, 1);
    frame.extend(bytes_field(3, &resp));
    let decoded = decode_service_frame(&frame).unwrap();
    assert_eq!(
        (decoded.kind, decoded.status, decoded.end),
        ("response", 200, true)
    );
    assert_eq!(decoded.body, b"hello");
    // Assembler: conflicting retransmit drops with a fixed error.
    let record = encode_service(0, b"payload", Some(42)).unwrap();
    let mut assembler = FrameAssembler::new();
    assert!(assembler.feed(&record[0]).unwrap().is_some());
    let big = vec![b'x'; 70_000];
    let chunks = encode_service(0, &big, Some(7)).unwrap();
    assert!(chunks.len() > 1);
    let mut assembler = FrameAssembler::new();
    assert!(assembler.feed(&chunks[0]).unwrap().is_none());
    assert!(
        assembler.feed(&chunks[0]).unwrap().is_none(),
        "same retransmit deduped"
    );
    let other = encode_service(0, &vec![b'y'; 70_000], Some(7)).unwrap();
    assert!(assembler.feed(&other[0]).is_err(), "conflicting retransmit");
    // commands_v2 advertises exactly the 49 dispatchable names.
    let commands = commands_v2();
    let mut names: Vec<&str> = commands
        .as_object()
        .unwrap()
        .keys()
        .map(|k| k.as_str())
        .collect();
    names.sort();
    let mut expected: Vec<&str> = bridge_device::command_names().to_vec();
    expected.sort();
    assert_eq!(names, expected);
}

#[test]
fn dedupe_journal_python_json_and_legacy_hashes() {
    let dir = temp_dir("dedupe");
    let path = dir.join("device-dedupe.json");
    write_private(&path, &json!({"ids": ["inv-1", "inv-2"]}));
    let mut journal = DedupeJournal::new(path.clone());
    assert!(journal.seen("inv-1"));
    journal.add("inv-3");
    assert_eq!(mode_of(&path), 0o600);
    let reopened = DedupeJournal::new(path.clone());
    assert!(reopened.seen("inv-3") && reopened.seen("inv-2"));
    // Legacy hashed-line format still recognised, migrated on add.
    let legacy = dir.join("legacy.json");
    std::fs::write(
        &legacy,
        format!("{}\n", bridge_device::dedupe_key("old-inv")),
    )
    .unwrap();
    let mut journal = DedupeJournal::new(legacy.clone());
    assert!(journal.seen("old-inv"));
    journal.add("new-inv");
    assert!(DedupeJournal::new(legacy).seen("new-inv"));
}

#[test]
fn daemon_lock_flock_excludes_second_owner() {
    let dir = temp_dir("lock");
    let path = dir.join("device-daemon.lock");
    let mut first = DeviceLock::new(path.clone(), "homelink-a");
    assert!(first.acquire());
    assert_eq!(mode_of(&path), 0o600);
    assert!(DeviceLock::running(&path));
    let mut second = DeviceLock::new(path.clone(), "homelink-a");
    assert!(!second.acquire(), "live owner is never displaced");
    first.release();
    assert!(!DeviceLock::running(&path));
    assert!(second.acquire());
    second.release();
}

#[test]
fn host_register_status_autostart_isolated() {
    let dir = temp_dir("host");
    let paths = DevicePaths::resolve(Some(&dir), None);
    let status = host::device_status(&paths);
    assert_eq!(status["registered"], false);
    assert_eq!(status["enrollment"]["enrolled"], false);
    let refused = host::device_register(&paths, false);
    assert_eq!(refused["status"], "confirmation_required");
    assert!(!paths.state.exists(), "no-op without --yes");
    write_private(&paths.state, &json!({"agent": {"node_id": "homelink-x"}}));
    let done = host::device_register(&paths, true);
    assert_eq!(done["status"], "registered");
    let raw: Value = serde_json::from_str(&std::fs::read_to_string(&paths.state).unwrap()).unwrap();
    assert_eq!(raw["agent"]["node_id"], "homelink-x", "agent preserved");
    assert_eq!(
        host::device_register(&paths, true)["status"],
        "already_registered"
    );
    // Autostart entry text + file lifecycle under an isolated config/prefix.
    #[cfg(not(target_os = "android"))]
    let xdg = temp_dir("xdg");
    #[cfg(not(target_os = "android"))]
    std::env::set_var("XDG_CONFIG_HOME", &xdg);
    #[cfg(not(target_os = "android"))]
    {
        let unit = bridge_device::autostart_unit(
            &PathBuf::from("/opt/my bridge/bin"),
            &[PathBuf::from("/home/u/ws dir")],
        );
        assert!(unit.contains(
            "ExecStart='/opt/my bridge/bin' device daemon \
            --workspace '/home/u/ws dir'"
        ));
        assert!(unit.contains("OOMPolicy=continue"));
    }
    #[cfg(target_os = "android")]
    let (prefix, home, old_home) = {
        let prefix = temp_dir("prefix");
        std::fs::create_dir_all(prefix.join("var/service")).unwrap();
        let home = temp_dir("home");
        let old_home = std::env::var_os("HOME");
        std::env::set_var("HOME", &home);
        std::env::set_var("PREFIX", &prefix);
        (prefix, home, old_home)
    };
    let installed = host::autostart_install(
        &paths,
        &PathBuf::from("/usr/bin/muse-cli-bridge"),
        std::slice::from_ref(&dir),
    )
    .unwrap();
    assert_eq!(installed["installed"], true);
    #[cfg(target_os = "android")]
    {
        assert_eq!(installed["manager"], "runit");
        let service = PathBuf::from(installed["unit"].as_str().unwrap());
        let text = std::fs::read_to_string(service.join("run")).unwrap();
        assert!(text.contains("device daemon"), "{text}");
        assert!(text.contains("--workspace"), "{text}");
        let log_run = service.join("log/run");
        assert!(std::fs::read_to_string(log_run).unwrap().contains("svlogd"));
    }
    assert_eq!(host::autostart_status()["installed"], true);
    assert_eq!(host::autostart_remove().unwrap()["removed"], true);
    assert_eq!(host::autostart_status()["installed"], false);
    #[cfg(target_os = "android")]
    {
        std::env::remove_var("PREFIX");
        match old_home {
            Some(h) => std::env::set_var("HOME", h),
            None => std::env::remove_var("HOME"),
        }
        let _ = std::fs::remove_dir_all(&prefix);
        let _ = std::fs::remove_dir_all(&home);
    }
    #[cfg(not(target_os = "android"))]
    std::env::remove_var("XDG_CONFIG_HOME");
}

fn body_frame(message: &Value, end: bool) -> ServiceFrame {
    let body = encode_control_message(message).unwrap();
    decode_service_frame(&body_chunk_frame(1, &body, end)).unwrap()
}
fn response_frame(status: u64) -> ServiceFrame {
    let mut resp = uint_field(1, status);
    resp.extend(uint_field(4, 0));
    let mut frame = uint_field(1, 1);
    frame.extend(bytes_field(3, &resp));
    decode_service_frame(&frame).unwrap()
}

#[derive(Default)]
struct FakeTransport {
    sent: Mutex<Vec<Value>>,
    incoming: Mutex<VecDeque<ServiceFrame>>,
    fail_connects: AtomicUsize,
    connects: AtomicUsize,
    assembler: Mutex<FrameAssembler>,
    decoder: Mutex<ControlMessageDecoder>,
}
impl FakeTransport {
    fn queue_invoke(&self, id: &str, command: &str, params: Value) {
        self.incoming.lock().unwrap().push_back(body_frame(
            &json!({"method": "link.invoke", "id": id,
                    "command": command, "params": params}),
            false,
        ));
    }
    fn queue_end(&self) {
        self.incoming
            .lock()
            .unwrap()
            .push_back(decode_service_frame(&body_chunk_frame(1, &[], true)).unwrap());
    }
    fn results(&self) -> Vec<Value> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m["method"] == "link.result")
            .cloned()
            .collect()
    }
    fn register_params(&self) -> Value {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .find(|m| m["method"] == "link.register")
            .map(|m| m["params"].clone())
            .unwrap_or(Value::Null)
    }
}
#[async_trait]
impl LinkTransport for FakeTransport {
    async fn connect(&self, _url: &str, _vm: &VmCredentials) -> LinkResult<()> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        if self.fail_connects.load(Ordering::SeqCst) > 0 {
            self.fail_connects.fetch_sub(1, Ordering::SeqCst);
            return Err(LinkError("connection_failed"));
        }
        Ok(())
    }
    async fn send_frames(&self, frames: Vec<Vec<u8>>) -> LinkResult<()> {
        for frame in frames {
            let record = self
                .assembler
                .lock()
                .unwrap()
                .feed(&frame)
                .map_err(|_| LinkError("protocol_error"))?;
            let Some(record) = record else { continue };
            let (_service, service_frame) =
                decode_service(&record).map_err(|_| LinkError("protocol_error"))?;
            let decoded =
                decode_service_frame(&service_frame).map_err(|_| LinkError("protocol_error"))?;
            if decoded.body.is_empty() {
                continue;
            }
            let messages = self
                .decoder
                .lock()
                .unwrap()
                .feed(&decoded.body)
                .map_err(|_| LinkError("protocol_error"))?;
            for message in messages {
                if message["method"] == "link.register" {
                    let mut incoming = self.incoming.lock().unwrap();
                    incoming
                        .push_front(body_frame(&json!({"id": message["id"], "ok": true}), false));
                    incoming.push_front(response_frame(200));
                }
                self.sent.lock().unwrap().push(message);
            }
        }
        Ok(())
    }
    async fn recv_frame(&self, timeout: Duration) -> LinkResult<Option<ServiceFrame>> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            if let Some(frame) = self.incoming.lock().unwrap().pop_front() {
                return Ok(Some(frame));
            }
            if std::time::Instant::now() >= deadline {
                return Err(LinkError("connection_timeout"));
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
    async fn ping(&self) -> LinkResult<()> {
        Ok(())
    }
    async fn close(&self) {}
}

fn test_tools(dir: &std::path::Path, mode: ApprovalMode) -> Arc<DeviceTools> {
    Arc::new(DeviceTools::with_activity(
        vec![dir.to_path_buf()],
        mode,
        ActivityStore::new(dir.join("activity")),
    ))
}
fn test_config() -> LinkConfig {
    LinkConfig {
        once: true,
        keepalive: Duration::from_millis(50),
        register_timeout: Duration::from_secs(5),
        watchdog: Duration::from_secs(5),
        reconnect_backoff: vec![Duration::from_millis(10)],
        ..LinkConfig::default()
    }
}
async fn wait_for<F: Fn() -> bool>(check: F) {
    for _ in 0..200 {
        if check() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("condition not met in time");
}

#[tokio::test]
async fn link_register_invoke_dedupe_and_journal() {
    let dir = temp_dir("link");
    let transport = Arc::new(FakeTransport::default());
    let journal_path = dir.join("device-dedupe.json");
    let link = DeviceLink::new(
        VmCredentials {
            vm_id: "vm-1".into(),
            vm_auth_token: "tok".into(),
        },
        "homelink-test1".into(),
        test_tools(&dir, ApprovalMode::Auto),
        test_config(),
        transport.clone(),
        Some(DedupeJournal::new(journal_path.clone())),
        None,
    )
    .unwrap();
    let run = tokio::spawn(async move { link.run().await });
    wait_for(|| transport.register_params() != Value::Null).await;
    let params = transport.register_params();
    assert_eq!(params["node_id"], "homelink-test1");
    assert_eq!(params["device_family"], "homehub");
    assert_eq!(params["commands_v2"].as_object().unwrap().len(), 49);
    assert_eq!(params["workspaces"].as_array().unwrap().len(), 1);
    transport.queue_invoke(
        "inv-1",
        "code.write",
        json!({"path": "a.txt", "content": "hello"}),
    );
    wait_for(|| transport.results().len() == 1).await;
    assert_eq!(transport.results()[0]["ok"], true);
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "hello");
    // Duplicate id: answered from cache, never re-executed or re-sent.
    transport.queue_invoke(
        "inv-1",
        "code.write",
        json!({"path": "a.txt", "content": "changed"}),
    );
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(transport.results().len(), 1);
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "hello");
    transport.queue_end();
    run.await.unwrap().unwrap();
    // Journal survived: a fresh link answers already_completed.
    assert!(DedupeJournal::new(journal_path.clone()).seen("inv-1"));
    let transport2 = Arc::new(FakeTransport::default());
    let link2 = DeviceLink::new(
        VmCredentials {
            vm_id: "vm-1".into(),
            vm_auth_token: "tok".into(),
        },
        "homelink-test1".into(),
        test_tools(&dir, ApprovalMode::Auto),
        test_config(),
        transport2.clone(),
        Some(DedupeJournal::new(journal_path)),
        None,
    )
    .unwrap();
    let run2 = tokio::spawn(async move { link2.run().await });
    wait_for(|| transport2.register_params() != Value::Null).await;
    transport2.queue_invoke(
        "inv-1",
        "code.write",
        json!({"path": "a.txt", "content": "again"}),
    );
    wait_for(|| transport2.results().len() == 1).await;
    assert_eq!(transport2.results()[0]["error"], "already_completed");
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "hello");
    transport2.queue_end();
    run2.await.unwrap().unwrap();
}

#[tokio::test]
async fn link_refresh_once_per_outage_then_registers() {
    let dir = temp_dir("link-refresh");
    let transport = Arc::new(FakeTransport::default());
    transport.fail_connects.store(1, Ordering::SeqCst);
    let refreshes = Arc::new(AtomicUsize::new(0));
    let counter = refreshes.clone();
    let refresh: bridge_device::link::RefreshFn = Arc::new(move || {
        let counter = counter.clone();
        Box::pin(async move {
            counter.fetch_add(1, Ordering::SeqCst);
            Some(VmCredentials {
                vm_id: "vm-2".into(),
                vm_auth_token: "fresh".into(),
            })
        })
    });
    let mut config = test_config();
    config.once = false;
    let link = DeviceLink::new(
        VmCredentials {
            vm_id: "vm-1".into(),
            vm_auth_token: "stale".into(),
        },
        "homelink-test2".into(),
        test_tools(&dir, ApprovalMode::Auto),
        config,
        transport.clone(),
        None,
        Some(refresh),
    )
    .unwrap();
    let run = tokio::spawn(async move { link.run().await });
    wait_for(|| transport.register_params() != Value::Null).await;
    assert_eq!(refreshes.load(Ordering::SeqCst), 1);
    assert_eq!(transport.connects.load(Ordering::SeqCst), 2);
    transport.queue_invoke("inv-h", "bridge.health", json!({}));
    wait_for(|| transport.results().len() == 1).await;
    assert_eq!(transport.results()[0]["payload"]["commands"], 49);
    run.abort();
}

#[tokio::test]
async fn approvals_inbox_grant_and_deny() {
    let dir = temp_dir("approvals");
    let config = temp_dir("approvals-cfg");
    let paths = DevicePaths::resolve(Some(&config), None);
    let mut tools = DeviceTools::with_activity(
        vec![dir.to_path_buf()],
        ApprovalMode::OnRequest,
        ActivityStore::new(config.join("activity")),
    );
    tools.set_approver(host::inbox_approver(&paths, Duration::from_secs(10)));
    let tools = Arc::new(tools);
    let dispatch = {
        let tools = tools.clone();
        tokio::spawn(async move {
            tools
                .dispatch(
                    "code.write",
                    json!({"path": "b.txt", "content": "approved"}),
                )
                .await
        })
    };
    let workflow = host::approval_workflow(&paths);
    wait_for(|| !workflow.pending_approvals().is_empty()).await;
    let pending = workflow.pending_approvals();
    assert_eq!(pending[0]["action"], "device.code.write");
    let id = pending[0]["approval_id"].as_str().unwrap().to_string();
    workflow.approve(&id, "yes").unwrap();
    let result = dispatch.await.unwrap();
    assert_eq!(result["ok"], true);
    assert_eq!(
        std::fs::read_to_string(dir.join("b.txt")).unwrap(),
        "approved"
    );
    // Denied: file never written.
    let dispatch = {
        let tools = tools.clone();
        tokio::spawn(async move {
            tools
                .dispatch("code.write", json!({"path": "c.txt", "content": "denied"}))
                .await
        })
    };
    wait_for(|| !workflow.pending_approvals().is_empty()).await;
    let id = workflow.pending_approvals()[0]["approval_id"]
        .as_str()
        .unwrap()
        .to_string();
    workflow.approve(&id, "no").unwrap();
    let result = dispatch.await.unwrap();
    assert_eq!(result["error"], "approval_denied");
    assert!(!dir.join("c.txt").exists());
}

#[tokio::test]
async fn websocket_noise_loopback_register_and_invoke() {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let server = tokio::spawn(async move {
        let (stream, _addr) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let params: snow::params::NoiseParams = "Noise_XX_25519_AESGCM_SHA256".parse().unwrap();
        let keypair = snow::Builder::new(params.clone())
            .generate_keypair()
            .unwrap();
        let mut handshake = snow::Builder::new(params)
            .local_private_key(&keypair.private)
            .build_responder()
            .unwrap();
        let mut buf = vec![0u8; 65535];
        let first = match ws.next().await.unwrap().unwrap() {
            Message::Binary(data) => data,
            _ => panic!("handshake binary"),
        };
        handshake.read_message(&first, &mut buf).unwrap();
        let len = handshake.write_message(&[], &mut buf).unwrap();
        ws.send(Message::Binary(buf[..len].to_vec().into()))
            .await
            .unwrap();
        let third = match ws.next().await.unwrap().unwrap() {
            Message::Binary(data) => data,
            _ => panic!("handshake binary"),
        };
        handshake.read_message(&third, &mut buf).unwrap();
        let mut noise = handshake.into_transport_mode().unwrap();
        let mut assembler = FrameAssembler::new();
        let mut decoder = ControlMessageDecoder::new();
        let mut register_id: String;
        let mut result: Option<Value> = None;
        // Read register request + control, answer, invoke, read result.
        while result.is_none() {
            let data = match ws.next().await {
                Some(Ok(Message::Binary(data))) => data,
                Some(Ok(Message::Ping(payload))) => {
                    let _ = ws.send(Message::Pong(payload)).await;
                    continue;
                }
                _ => break,
            };
            let mut plain = vec![0u8; data.len()];
            let len = noise.read_message(&data, &mut plain).unwrap();
            plain.truncate(len);
            let Some(record) = assembler.feed(&plain).unwrap() else {
                continue;
            };
            let (_svc, frame) = decode_service(&record).unwrap();
            if frame.is_empty() {
                continue;
            }
            let decoded = decode_service_frame(&frame).unwrap();
            if decoded.body.is_empty() {
                continue;
            }
            for message in decoder.feed(&decoded.body).unwrap() {
                if message["method"] == "link.register" {
                    register_id = message["id"].as_str().unwrap().to_string();
                    assert_eq!(message["params"]["node_id"], "homelink-loop1");
                    let mut resp = uint_field(1, 200);
                    resp.extend(uint_field(4, 0));
                    let mut resp_frame = uint_field(1, 1);
                    resp_frame.extend(bytes_field(3, &resp));
                    for outbound in [
                        resp_frame,
                        body_chunk_frame(
                            1,
                            &encode_control_message(&json!({"id": register_id, "ok": true}))
                                .unwrap(),
                            false,
                        ),
                        body_chunk_frame(
                            1,
                            &encode_control_message(&json!({
                            "method": "link.invoke", "id": "inv-ws",
                            "command": "bridge.health", "params": {}}))
                            .unwrap(),
                            false,
                        ),
                    ] {
                        for chunk in encode_service(0, &outbound, Some(new_chunk_id())).unwrap() {
                            let mut cipher = vec![0u8; chunk.len() + 16];
                            let len = noise.write_message(&chunk, &mut cipher).unwrap();
                            cipher.truncate(len);
                            ws.send(Message::Binary(cipher.into())).await.unwrap();
                        }
                    }
                } else if message["method"] == "link.result" {
                    result = Some(message);
                }
            }
        }
        let _ = ws.close(None).await;
        result.unwrap()
    });
    let dir = temp_dir("ws");
    let mut config = test_config();
    config.gateway_url = format!("ws://127.0.0.1:{port}/v1/noise");
    let link = DeviceLink::new(
        VmCredentials {
            vm_id: "vm-1".into(),
            vm_auth_token: "tok".into(),
        },
        "homelink-loop1".into(),
        test_tools(&dir, ApprovalMode::Auto),
        config,
        Arc::new(bridge_device::WsTransport::new()),
        None,
        None,
    )
    .unwrap();
    let run = tokio::time::timeout(Duration::from_secs(10), link.run()).await;
    assert!(run.is_ok(), "link run timed out");
    let result = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result["id"], "inv-ws");
    assert_eq!(result["ok"], true);
    assert_eq!(result["payload"]["commands"], 49);
}
