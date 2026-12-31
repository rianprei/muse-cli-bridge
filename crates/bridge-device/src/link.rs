//! Noise XX device link, ported from device/link.py: register with
//! link.register, receive link.invoke, answer link.result at most once
//! per id. Invokes are deduplicated (memory + persisted journal),
//! bounded-concurrency with a FIFO inbox, watchdogged, and completed
//! results sit in an outbox flushed after every (re)registration.
//! Nothing here logs an argument or value; errors are fixed codes.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::io::Read;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio_tungstenite::tungstenite::Message;

use crate::auth::VmCredentials;
use crate::framing::{
    application_request, body_chunk_frame, decode_service, decode_service_frame,
    encode_control_message, encode_service, new_chunk_id, safe_error_code, ControlMessageDecoder,
    DedupeJournal, FrameAssembler, ServiceFrame,
};
use crate::{commands_v2, is_mutating, DeviceTools};

pub const GATEWAY_WS_URL: &str = "wss://hatch.metaaivm.com/v1/noise";
const CONTROL_PATH: &str = "/link-control";
const DEVICE_VERSION: &str = "0.1.0";
const DEVICE_FAMILY: &str = "homehub";
const DEVICE_MODEL: &str = "cli";
const MAX_COMPLETED: usize = 128;
const MAX_SEEN: usize = 8192;
const MAX_INVOKE_ID: usize = 256;
const DEFAULT_TIMEOUT_S: f64 = 120.0;
const MAX_TIMEOUT_S: f64 = 600.0;
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
    AppleWebKit/537.36 (KHTML, like Gecko) Chrome/153.0.0.0 Safari/537.36";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkError(pub &'static str);
impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for LinkError {}
pub type LinkResult<T> = Result<T, LinkError>;
fn err<T>(code: &'static str) -> LinkResult<T> {
    Err(LinkError(code))
}

fn sd_notify(state: &str) {
    let Ok(address) = std::env::var("NOTIFY_SOCKET") else {
        return;
    };
    if address.is_empty() {
        return;
    }
    use std::os::unix::net::UnixDatagram;
    if let Ok(sock) = UnixDatagram::unbound() {
        if let Some(abstract_name) = address.strip_prefix('@') {
            #[cfg(target_os = "linux")]
            use std::os::linux::net::SocketAddrExt;
            #[cfg(target_os = "android")]
            use std::os::android::net::SocketAddrExt;
            use std::os::unix::net::SocketAddr;
            if let Ok(addr) = SocketAddr::from_abstract_name(abstract_name) {
                let _ = sock.send_to_addr(state.as_bytes(), &addr);
            }
        } else {
            let _ = sock.send_to(state.as_bytes(), &address);
        }
    }
}

#[derive(Debug, Clone)]
pub struct LinkConfig {
    pub gateway_url: String,
    pub display_name: String,
    pub platform: String,
    pub max_concurrency: usize,
    pub max_queue: usize,
    pub watchdog: Duration,
    pub register_timeout: Duration,
    pub keepalive: Duration,
    pub reconnect_backoff: Vec<Duration>,
    pub backoff_reset: Duration,
    pub once: bool,
}
impl Default for LinkConfig {
    fn default() -> Self {
        Self {
            gateway_url: GATEWAY_WS_URL.to_string(),
            display_name: "muse-cli-bridge CLI".to_string(),
            platform: if cfg!(target_os = "windows") {
                "windows"
            } else if cfg!(target_os = "macos") {
                "darwin"
            } else {
                "linux"
            }
            .to_string(),
            max_concurrency: 8,
            max_queue: 64,
            watchdog: Duration::from_secs(15),
            register_timeout: Duration::from_secs(15),
            keepalive: Duration::from_secs(15),
            reconnect_backoff: [0.5, 1.0, 2.0, 4.0, 8.0, 15.0]
                .iter()
                .map(|s| Duration::from_secs_f64(*s))
                .collect(),
            backoff_reset: Duration::from_secs(10),
            once: false,
        }
    }
}

/// Transport seam (offline tests inject a fake; production is WsTransport).
#[async_trait]
pub trait LinkTransport: Send + Sync {
    async fn connect(&self, gateway_url: &str, vm: &VmCredentials) -> LinkResult<()>;
    async fn send_frames(&self, frames: Vec<Vec<u8>>) -> LinkResult<()>;
    /// Ok(None) = partial record; Err(connection_timeout) = idle read.
    async fn recv_frame(&self, timeout: Duration) -> LinkResult<Option<ServiceFrame>>;
    async fn ping(&self) -> LinkResult<()>;
    async fn close(&self);
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;
/// Noise_XX_25519_AESGCM_SHA256 over websocket with bearer auth
/// (device/link.py DeviceTransport; curl_cffi there, rustls here).
/// Sink, source and noise state lock separately: a pending recv never
/// blocks a result send (encrypt/decrypt hold the noise lock only for
/// the cipher operation itself).
pub struct WsTransport {
    sink: tokio::sync::Mutex<Option<futures::stream::SplitSink<WsStream, Message>>>,
    source: tokio::sync::Mutex<Option<futures::stream::SplitStream<WsStream>>>,
    noise: Mutex<Option<snow::TransportState>>,
    assembler: Mutex<FrameAssembler>,
    send_lock: tokio::sync::Mutex<()>,
    timeout: Duration,
}
impl Default for WsTransport {
    fn default() -> Self {
        Self::new()
    }
}
impl WsTransport {
    pub fn new() -> Self {
        Self {
            sink: tokio::sync::Mutex::new(None),
            source: tokio::sync::Mutex::new(None),
            noise: Mutex::new(None),
            assembler: Mutex::new(FrameAssembler::new()),
            send_lock: tokio::sync::Mutex::new(()),
            timeout: Duration::from_secs(10),
        }
    }
    async fn send_binary(&self, data: Vec<u8>) -> LinkResult<()> {
        let mut slot = self.sink.lock().await;
        let sink = slot.as_mut().ok_or(LinkError("not_connected"))?;
        tokio::time::timeout(self.timeout, sink.send(Message::Binary(data.into())))
            .await
            .map_err(|_| LinkError("connection_failed"))?
            .map_err(|_| LinkError("connection_failed"))
    }
}
fn valid_vm_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}
fn fs_read_urandom(buf: &mut [u8]) {
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        let _ = file.read_exact(buf);
    }
}
#[async_trait]
impl LinkTransport for WsTransport {
    async fn connect(&self, gateway_url: &str, vm: &VmCredentials) -> LinkResult<()> {
        if !valid_vm_id(&vm.vm_id)
            || vm.vm_auth_token.is_empty()
            || vm.vm_auth_token.len() > 4096
            || vm
                .vm_auth_token
                .chars()
                .any(|c| (c as u32) < 32 || (c as u32) == 127)
        {
            return err("invalid_credentials");
        }
        let encoded: String = url::form_urlencoded::byte_serialize(vm.vm_id.as_bytes()).collect();
        let url = format!("{gateway_url}?vm_id={encoded}");
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut request = url
            .into_client_request()
            .map_err(|_| LinkError("connection_failed"))?;
        request.headers_mut().insert(
            "Authorization",
            format!("Bearer {}", vm.vm_auth_token)
                .parse()
                .map_err(|_| LinkError("invalid_credentials"))?,
        );
        request.headers_mut().insert(
            "User-Agent",
            USER_AGENT
                .parse()
                .map_err(|_| LinkError("connection_failed"))?,
        );
        bridge_core::install_tls_crypto_provider();
        let (mut stream, _response) =
            tokio::time::timeout(self.timeout, tokio_tungstenite::connect_async(request))
                .await
                .map_err(|_| LinkError("connection_failed"))?
                .map_err(|_| LinkError("connection_failed"))?;
        let mut private = [0u8; 32];
        fs_read_urandom(&mut private);
        let params: snow::params::NoiseParams = "Noise_XX_25519_AESGCM_SHA256"
            .parse()
            .map_err(|_| LinkError("handshake_failed"))?;
        let mut handshake = snow::Builder::new(params)
            .local_private_key(&private)
            .build_initiator()
            .map_err(|_| LinkError("handshake_failed"))?;
        let mut buf = vec![0u8; 65535];
        let len = handshake
            .write_message(&[], &mut buf)
            .map_err(|_| LinkError("handshake_failed"))?;
        tokio::time::timeout(
            self.timeout,
            stream.send(Message::Binary(buf[..len].to_vec().into())),
        )
        .await
        .map_err(|_| LinkError("connection_failed"))?
        .map_err(|_| LinkError("connection_failed"))?;
        let reply = tokio::time::timeout(self.timeout, stream.next())
            .await
            .map_err(|_| LinkError("connection_failed"))?;
        let data = match reply {
            Some(Ok(Message::Binary(data))) => data,
            _ => return err("connection_failed"),
        };
        handshake
            .read_message(&data, &mut buf)
            .map_err(|_| LinkError("handshake_failed"))?;
        let len = handshake
            .write_message(&[], &mut buf)
            .map_err(|_| LinkError("handshake_failed"))?;
        tokio::time::timeout(
            self.timeout,
            stream.send(Message::Binary(buf[..len].to_vec().into())),
        )
        .await
        .map_err(|_| LinkError("connection_failed"))?
        .map_err(|_| LinkError("connection_failed"))?;
        if !handshake.is_handshake_finished() {
            return err("handshake_failed");
        }
        let noise = handshake
            .into_transport_mode()
            .map_err(|_| LinkError("handshake_failed"))?;
        let (sink, source) = stream.split();
        *self.sink.lock().await = Some(sink);
        *self.source.lock().await = Some(source);
        *self.noise.lock().unwrap() = Some(noise);
        self.assembler.lock().unwrap().clear();
        Ok(())
    }
    async fn send_frames(&self, frames: Vec<Vec<u8>>) -> LinkResult<()> {
        let _guard = self.send_lock.lock().await;
        for plaintext in frames {
            let ciphertext = {
                let mut slot = self.noise.lock().unwrap();
                let noise = slot.as_mut().ok_or(LinkError("not_connected"))?;
                let mut buf = vec![0u8; plaintext.len() + 16];
                let len = noise
                    .write_message(&plaintext, &mut buf)
                    .map_err(|_| LinkError("protocol_error"))?;
                buf.truncate(len);
                buf
            };
            self.send_binary(ciphertext).await?;
        }
        Ok(())
    }
    async fn recv_frame(&self, timeout: Duration) -> LinkResult<Option<ServiceFrame>> {
        let mut slot = self.source.lock().await;
        let source = slot.as_mut().ok_or(LinkError("not_connected"))?;
        loop {
            let next = tokio::time::timeout(timeout, source.next())
                .await
                .map_err(|_| LinkError("connection_timeout"))?;
            match next {
                Some(Ok(Message::Binary(data))) => {
                    let plaintext = {
                        let mut noise_slot = self.noise.lock().unwrap();
                        let noise = noise_slot.as_mut().ok_or(LinkError("not_connected"))?;
                        let mut buf = vec![0u8; data.len()];
                        let len = noise
                            .read_message(&data, &mut buf)
                            .map_err(|_| LinkError("protocol_error"))?;
                        buf.truncate(len);
                        buf
                    };
                    let record = self
                        .assembler
                        .lock()
                        .unwrap()
                        .feed(&plaintext)
                        .map_err(|_| LinkError("protocol_error"))?;
                    let Some(record) = record else {
                        return Ok(None);
                    };
                    let (_service, frame) =
                        decode_service(&record).map_err(|_| LinkError("protocol_error"))?;
                    if frame.is_empty() {
                        return Ok(None);
                    }
                    return Ok(Some(
                        decode_service_frame(&frame).map_err(|_| LinkError("protocol_error"))?,
                    ));
                }
                Some(Ok(Message::Ping(payload))) => {
                    let _guard = self.send_lock.lock().await;
                    let mut sink_slot = self.sink.lock().await;
                    if let Some(sink) = sink_slot.as_mut() {
                        let _ = sink.send(Message::Pong(payload)).await;
                    }
                }
                Some(Ok(Message::Pong(_))) => continue,
                Some(Ok(Message::Close(_))) | None => return err("connection_closed"),
                Some(Ok(_)) => return err("protocol_error"),
                Some(Err(_)) => return err("connection_failed"),
            }
        }
    }
    async fn ping(&self) -> LinkResult<()> {
        let _guard = self.send_lock.lock().await;
        let mut slot = self.sink.lock().await;
        let sink = slot.as_mut().ok_or(LinkError("not_connected"))?;
        tokio::time::timeout(self.timeout, sink.send(Message::Ping(Vec::new().into())))
            .await
            .map_err(|_| LinkError("connection_timeout"))?
            .map_err(|_| LinkError("connection_timeout"))
    }
    async fn close(&self) {
        *self.noise.lock().unwrap() = None;
        self.assembler.lock().unwrap().clear();
        *self.source.lock().await = None;
        let mut slot = self.sink.lock().await;
        if let Some(mut sink) = slot.take() {
            let _ = sink.close().await;
        }
    }
}

pub type RefreshFn =
    Arc<dyn Fn() -> Pin<Box<dyn Future<Output = Option<VmCredentials>> + Send>> + Send + Sync>;

#[derive(Default)]
struct LinkState {
    completed: VecDeque<(String, Value)>,
    seen: VecDeque<String>,
    sent: VecDeque<String>,
    pending: VecDeque<(String, Value)>,
    queue: VecDeque<(String, String, Value, Duration)>,
    queued_ids: HashSet<String>,
    inflight: HashSet<String>,
}
impl LinkState {
    fn remember_seen(&mut self, id: &str) {
        if !self.seen.iter().any(|x| x == id) {
            self.seen.push_back(id.to_string());
        }
        while self.seen.len() > MAX_SEEN {
            self.seen.pop_front();
        }
    }
    fn remember(&mut self, id: &str, result: Value) {
        self.completed.retain(|(x, _)| x != id);
        self.completed.push_back((id.to_string(), result));
        while self.completed.len() > MAX_COMPLETED {
            self.completed.pop_front();
        }
        self.remember_seen(id);
    }
    fn enqueue_pending(&mut self, id: &str, result: Value) {
        self.pending.retain(|(x, _)| x != id);
        self.pending.push_back((id.to_string(), result));
        while self.pending.len() > MAX_COMPLETED {
            self.pending.pop_front();
        }
    }
}

struct Inner {
    vm: Mutex<VmCredentials>,
    node_id: String,
    config: LinkConfig,
    tools: Arc<DeviceTools>,
    transport: Arc<dyn LinkTransport>,
    state: Mutex<LinkState>,
    journal: Option<Mutex<DedupeJournal>>,
    semaphore: Arc<Semaphore>,
    decoder: Mutex<ControlMessageDecoder>,
    refresh: Option<RefreshFn>,
    registered: Mutex<Option<Instant>>,
    send_result_lock: tokio::sync::Mutex<()>,
}

pub struct DeviceLink {
    inner: Arc<Inner>,
}
impl DeviceLink {
    pub fn new(
        vm: VmCredentials,
        node_id: String,
        tools: Arc<DeviceTools>,
        config: LinkConfig,
        transport: Arc<dyn LinkTransport>,
        journal: Option<DedupeJournal>,
        refresh: Option<RefreshFn>,
    ) -> LinkResult<Self> {
        if node_id.is_empty() || node_id.len() > 128 {
            return err("invalid_node_id");
        }
        let semaphore = Arc::new(Semaphore::new(config.max_concurrency.max(1)));
        Ok(Self {
            inner: Arc::new(Inner {
                vm: Mutex::new(vm),
                node_id,
                config,
                tools,
                transport,
                state: Mutex::new(LinkState::default()),
                journal: journal.map(Mutex::new),
                semaphore,
                decoder: Mutex::new(ControlMessageDecoder::new()),
                refresh,
                registered: Mutex::new(None),
                send_result_lock: tokio::sync::Mutex::new(()),
            }),
        })
    }
    pub fn node_id(&self) -> &str {
        &self.inner.node_id
    }
    pub fn is_registered(&self) -> bool {
        self.inner.registered.lock().unwrap().is_some()
    }
}

impl Inner {
    async fn send_control(&self, message: &Value) -> LinkResult<()> {
        let body = encode_control_message(message).map_err(|e| LinkError(e.0))?;
        let frame = body_chunk_frame(1, &body, false);
        let frames = encode_service(0, &frame, Some(new_chunk_id())).map_err(|e| LinkError(e.0))?;
        self.transport.send_frames(frames).await
    }
    async fn open_control(&self) -> LinkResult<String> {
        let request = application_request(1, "POST", CONTROL_PATH, &[], &[], false);
        let frames =
            encode_service(0, &request, Some(new_chunk_id())).map_err(|e| LinkError(e.0))?;
        self.transport.send_frames(frames).await?;
        let roots = self.tools.roots_snapshot();
        let workspace = roots
            .first()
            .map(|r| r.display().to_string())
            .unwrap_or_default();
        let mut params = json!({
            "workspace": workspace,
            "node_id": self.node_id,
            "display_name": self.config.display_name,
            "platform": self.config.platform,
            "version": DEVICE_VERSION,
            "device_family": DEVICE_FAMILY,
            "model_id": DEVICE_MODEL,
            "is_wakeup_supported": false,
            "commands_v2": commands_v2(),
        });
        // Only a single-root device exposes the redundant list; never
        // disclose the full allowlist of a multi-root daemon.
        if roots.len() == 1 {
            params["workspaces"] = json!([workspace]);
        }
        let register_id = uuid::Uuid::new_v4().to_string();
        self.send_control(&json!({"type": "req", "id": register_id,
            "method": "link.register", "params": params}))
            .await?;
        Ok(register_id)
    }
    fn handle_message(self: &Arc<Self>, message: &Value, register_id: &str) -> LinkResult<bool> {
        let id = message
            .get("id")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        if id == register_id && message.get("method").is_none() {
            if message.get("error").is_some_and(|v| !v.is_null())
                || message.get("ok") == Some(&Value::Bool(false))
                || message.get("status").and_then(|v| v.as_str()) == Some("err")
            {
                return err("registration_failed");
            }
            *self.registered.lock().unwrap() = Some(Instant::now());
            sd_notify("READY=1");
            return Ok(true);
        }
        if matches!(
            message.get("event").and_then(|v| v.as_str()),
            Some("link.unpaired") | Some("node.unpaired")
        ) {
            return err("device_unpaired");
        }
        if message.get("method").and_then(|v| v.as_str()) == Some("link.invoke")
            && self.registered.lock().unwrap().is_some()
        {
            self.dispatch_invoke(message);
        }
        Ok(false)
    }
    async fn read_one(self: &Arc<Self>, timeout: Duration, register_id: &str) -> LinkResult<bool> {
        let frame = self.transport.recv_frame(timeout).await?;
        let Some(frame) = frame else { return Ok(false) };
        if frame.id != 1 {
            return Ok(false);
        }
        if frame.kind == "reset" {
            return err("protocol_error");
        }
        if frame.kind == "response" && !(200..300).contains(&frame.status) {
            return err("connection_failed");
        }
        let mut registered_now = false;
        if !frame.body.is_empty() {
            let messages = self
                .decoder
                .lock()
                .unwrap()
                .feed(&frame.body)
                .map_err(|_| LinkError("protocol_error"))?;
            for message in &messages {
                if self.handle_message(message, register_id)? {
                    registered_now = true;
                }
            }
        }
        if frame.end {
            return err("connection_closed");
        }
        Ok(registered_now)
    }
}

impl Inner {
    async fn send_result_once(&self, invoke_id: &str, result: &Value) -> LinkResult<()> {
        let _guard = self.send_result_lock.lock().await;
        {
            let mut state = self.state.lock().unwrap();
            if state.sent.iter().any(|x| x == invoke_id) {
                state.pending.retain(|(x, _)| x != invoke_id);
                return Ok(());
            }
        }
        let mut message = json!({"method": "link.result", "id": invoke_id});
        if let (Some(dst), Some(src)) = (message.as_object_mut(), result.as_object()) {
            for (key, value) in src {
                dst.insert(key.clone(), value.clone());
            }
        }
        let send = tokio::time::timeout(self.config.watchdog, self.send_control(&message)).await;
        match send {
            Ok(Ok(())) => {}
            Ok(Err(LinkError(code)))
                if code == "outbound_too_large" || code == "outbound_invalid" =>
            {
                let fallback = json!({"method": "link.result", "id": invoke_id,
                    "ok": false, "error": "result_too_large"});
                tokio::time::timeout(self.config.watchdog, self.send_control(&fallback))
                    .await
                    .map_err(|_| LinkError("connection_timeout"))??;
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => return err("connection_timeout"),
        }
        let mut state = self.state.lock().unwrap();
        state.sent.push_back(invoke_id.to_string());
        while state.sent.len() > MAX_SEEN {
            state.sent.pop_front();
        }
        state.pending.retain(|(x, _)| x != invoke_id);
        Ok(())
    }
    async fn flush_outbox(self: &Arc<Self>) {
        let pending: Vec<(String, Value)> =
            self.state.lock().unwrap().pending.iter().cloned().collect();
        for (id, result) in pending {
            if self.send_result_once(&id, &result).await.is_err() {
                return;
            }
        }
    }
    fn spawn_send(self: &Arc<Self>, invoke_id: String, result: Value) {
        let inner = self.clone();
        tokio::spawn(async move {
            let _ = inner.send_result_once(&invoke_id, &result).await;
        });
    }
    fn dispatch_invoke(self: &Arc<Self>, message: &Value) {
        let invoke_id = match message.get("id") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => return,
        };
        if invoke_id.is_empty() || invoke_id.len() > MAX_INVOKE_ID {
            return;
        }
        let command = message
            .get("command")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        let params = message
            .get("params")
            .cloned()
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({}));
        let timeout = message
            .get("timeout_ms")
            .and_then(|v| v.as_f64())
            .filter(|ms| *ms > 0.0)
            .map(|ms| Duration::from_secs_f64((ms / 1000.0).min(MAX_TIMEOUT_S)))
            .unwrap_or_else(|| Duration::from_secs_f64(DEFAULT_TIMEOUT_S));
        enum Action {
            Spawn,
            Queue,
            Reply(Value),
            Ignore,
        }
        let action = {
            let mut state = self.state.lock().unwrap();
            if let Some((_, result)) = state.completed.iter().find(|(x, _)| x == &invoke_id) {
                Action::Reply(result.clone())
            } else if state.seen.iter().any(|x| x == &invoke_id)
                || self
                    .journal
                    .as_ref()
                    .is_some_and(|j| j.lock().unwrap().seen(&invoke_id))
            {
                Action::Reply(json!({"ok": false, "error": "already_completed"}))
            } else if state.inflight.contains(&invoke_id) || state.queued_ids.contains(&invoke_id) {
                Action::Ignore // one result will be sent for this id
            } else if state.inflight.len() >= self.config.max_concurrency.max(1)
                && state.queue.len() >= self.config.max_queue
            {
                Action::Reply(json!({"ok": false, "error": "busy"}))
            } else {
                state.remember_seen(&invoke_id);
                if state.inflight.len() >= self.config.max_concurrency.max(1) {
                    state.queued_ids.insert(invoke_id.clone());
                    state.queue.push_back((
                        invoke_id.clone(),
                        command.clone(),
                        params.clone(),
                        timeout,
                    ));
                    Action::Queue
                } else {
                    state.inflight.insert(invoke_id.clone());
                    Action::Spawn
                }
            }
        };
        match action {
            Action::Reply(result) => self.spawn_send(invoke_id, result),
            Action::Spawn => self.spawn_invoke(invoke_id, command, params, timeout),
            Action::Queue | Action::Ignore => {}
        }
    }
    fn spawn_invoke(
        self: &Arc<Self>,
        invoke_id: String,
        command: String,
        params: Value,
        timeout: Duration,
    ) {
        let inner = self.clone();
        tokio::spawn(async move {
            inner.run_invoke(invoke_id, command, params, timeout).await;
        });
    }
    async fn run_invoke(
        self: &Arc<Self>,
        invoke_id: String,
        command: String,
        params: Value,
        timeout: Duration,
    ) {
        let _permit = self.semaphore.acquire().await.ok();
        let execute = async {
            let value = self
                .tools
                .dispatch_with_id(&invoke_id, &command, params)
                .await;
            if value.get("ok") == Some(&Value::Bool(true)) {
                let payload = value
                    .get("payload")
                    .cloned()
                    .filter(|v| v.is_object())
                    .unwrap_or_else(|| json!({}));
                json!({"ok": true, "payload": payload})
            } else {
                json!({"ok": false, "error": safe_error_code(
                    value.get("error").and_then(|v| v.as_str()))})
            }
        };
        let result = match tokio::time::timeout(timeout + self.config.watchdog, execute).await {
            Ok(result) => result,
            Err(_) => json!({"ok": false, "error": "invoke_timeout"}),
        };
        {
            let mut state = self.state.lock().unwrap();
            state.remember(&invoke_id, result.clone());
            state.enqueue_pending(&invoke_id, result.clone());
        }
        let _ = self.send_result_once(&invoke_id, &result).await;
        if is_mutating(&command) {
            if let Some(journal) = &self.journal {
                journal.lock().unwrap().add(&invoke_id);
            }
        }
        let next = {
            let mut state = self.state.lock().unwrap();
            state.inflight.remove(&invoke_id);
            let mut next = Vec::new();
            while state.inflight.len() < self.config.max_concurrency.max(1) {
                let Some(item) = state.queue.pop_front() else {
                    break;
                };
                state.queued_ids.remove(&item.0);
                state.inflight.insert(item.0.clone());
                next.push(item);
            }
            next
        };
        for (id, command, params, timeout) in next {
            self.spawn_invoke(id, command, params, timeout);
        }
    }
}

impl DeviceLink {
    async fn connect_once(&self) -> LinkResult<()> {
        let inner = &self.inner;
        let vm = inner.vm.lock().unwrap().clone();
        inner
            .transport
            .connect(&inner.config.gateway_url, &vm)
            .await?;
        inner.decoder.lock().unwrap().clear();
        *inner.registered.lock().unwrap() = None;
        let register_id = inner.open_control().await?;
        let deadline = Instant::now() + inner.config.register_timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return err("connection_timeout");
            }
            if inner.read_one(remaining, &register_id).await? {
                break;
            }
        }
        inner.flush_outbox().await;
        // Serve: idle reads ping instead of tearing the link down.
        loop {
            match inner.read_one(inner.config.keepalive, &register_id).await {
                Ok(_) => {}
                Err(LinkError("connection_timeout")) => {
                    tokio::time::timeout(inner.config.watchdog, inner.transport.ping())
                        .await
                        .map_err(|_| LinkError("connection_timeout"))??;
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Serve invokes, reconnecting with bounded jittered backoff.
    /// Returns the last fixed failure code in once mode (Ok if the link
    /// registered and later dropped cleanly is still an Err code: the
    /// caller decides exit status; Python run() returns None either way
    /// in once mode, so once mode always returns Ok here and the code is
    /// only logged by the caller through `last_error`).
    pub async fn run(&self) -> LinkResult<()> {
        let heartbeat = tokio::spawn(async {
            loop {
                sd_notify("WATCHDOG=1");
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        });
        let result = self.run_loop().await;
        heartbeat.abort();
        result
    }
    async fn run_loop(&self) -> LinkResult<()> {
        let inner = &self.inner;
        let mut backoff_index = 0usize;
        let mut refresh_attempted = false;
        loop {
            let failure = match self.connect_once().await {
                Ok(()) => "connection_closed",
                Err(e) => e.0,
            };
            let registered_at = *inner.registered.lock().unwrap();
            inner.transport.close().await;
            *inner.registered.lock().unwrap() = None;
            inner.decoder.lock().unwrap().clear();
            if failure == "device_unpaired" && inner.config.once {
                return err("device_unpaired");
            }
            let stable = registered_at.is_some_and(|at| at.elapsed() >= inner.config.backoff_reset);
            if stable {
                backoff_index = 0;
            }
            // Refresh tokens are single use: one attempt per outage; any
            // successful registration re-arms it for a later expiry.
            if registered_at.is_some() {
                refresh_attempted = false;
            } else if failure == "connection_failed" && !refresh_attempted {
                refresh_attempted = true;
                if let Some(refresh) = &inner.refresh {
                    if let Some(vm) = refresh().await {
                        if valid_vm_id(&vm.vm_id) && !vm.vm_auth_token.is_empty() {
                            *inner.vm.lock().unwrap() = vm;
                        }
                    }
                }
            }
            if inner.config.once {
                return if registered_at.is_some() || failure == "connection_closed" {
                    Ok(())
                } else {
                    Err(LinkError(failure))
                };
            }
            let base = inner
                .config
                .reconnect_backoff
                .get(backoff_index.min(inner.config.reconnect_backoff.len() - 1))
                .copied()
                .unwrap_or(Duration::from_secs(1));
            backoff_index += 1;
            let mut jitter = [0u8; 2];
            fs_read_urandom(&mut jitter);
            let fraction = u16::from_le_bytes(jitter) as f64 / 65535.0;
            tokio::time::sleep(base.mul_f64(fraction)).await;
        }
    }
    pub async fn close(&self) {
        self.inner.transport.close().await;
    }
}
