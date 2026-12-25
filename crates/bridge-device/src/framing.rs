//! Wire framing ported from device/framing.py: protobuf-varint transport
//! chunks, service records, control-stream JSON, dedupe, daemon lock and
//! systemd autostart unit text. The gateway websocket link itself is a
//! documented TODO in RUST_REWRITE.md (needs live proof, separate node id).

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const MAX_CHUNK_BYTES: usize = 65_489;
pub const MAX_CHUNKS: u64 = 256;
pub const MAX_OUTBOUND_MESSAGE: usize = 256 * 1024;
pub const MAX_INBOUND_MESSAGE: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameError(pub &'static str);
impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for FrameError {}
type FResult<T> = Result<T, FrameError>;

pub fn varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let b = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(b);
            break;
        }
        out.push(b | 0x80);
    }
    out
}
pub fn uint_field(number: u64, value: u64) -> Vec<u8> {
    let mut out = varint(number << 3);
    out.extend(varint(value));
    out
}
pub fn bytes_field(number: u64, value: &[u8]) -> Vec<u8> {
    let mut out = varint((number << 3) | 2);
    out.extend(varint(value.len() as u64));
    out.extend_from_slice(value);
    out
}
pub fn str_field(number: u64, value: &str) -> Vec<u8> {
    bytes_field(number, value.as_bytes())
}

pub fn read_varint(data: &[u8], mut pos: usize) -> FResult<(u64, usize)> {
    let mut value: u64 = 0;
    let mut shift = 0;
    loop {
        let b = *data.get(pos).ok_or(FrameError("truncated"))?;
        pos += 1;
        value |= ((b & 0x7f) as u64) << shift;
        if b & 0x80 == 0 {
            return Ok((value, pos));
        }
        shift += 7;
        if shift >= 64 {
            return Err(FrameError("invalid_varint"));
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum FieldValue {
    UInt(u64),
    Bytes(Vec<u8>),
}

pub fn parse_fields(data: &[u8]) -> FResult<HashMap<u64, Vec<FieldValue>>> {
    let mut out: HashMap<u64, Vec<FieldValue>> = HashMap::new();
    let mut pos = 0;
    while pos < data.len() {
        let (tag, next) = read_varint(data, pos)?;
        pos = next;
        let number = tag >> 3;
        match tag & 7 {
            0 => {
                let (v, n) = read_varint(data, pos)?;
                pos = n;
                out.entry(number).or_default().push(FieldValue::UInt(v));
            }
            2 => {
                let (len, n) = read_varint(data, pos)?;
                pos = n;
                let end = pos
                    .checked_add(len as usize)
                    .ok_or(FrameError("truncated"))?;
                let slice = data.get(pos..end).ok_or(FrameError("truncated"))?;
                out.entry(number)
                    .or_default()
                    .push(FieldValue::Bytes(slice.to_vec()));
                pos = end;
            }
            1 => {
                pos = pos.checked_add(8).ok_or(FrameError("truncated"))?;
                if pos > data.len() {
                    return Err(FrameError("truncated"));
                }
            }
            5 => {
                pos = pos.checked_add(4).ok_or(FrameError("truncated"))?;
                if pos > data.len() {
                    return Err(FrameError("truncated"));
                }
            }
            _ => return Err(FrameError("invalid_wire_type")),
        }
    }
    Ok(out)
}

fn first_uint(fields: &HashMap<u64, Vec<FieldValue>>, number: u64, default: u64) -> u64 {
    match fields.get(&number).and_then(|v| v.first()) {
        Some(FieldValue::UInt(v)) => *v,
        Some(FieldValue::Bytes(b)) if b.len() <= 8 => {
            b.iter().fold(0u64, |acc, x| (acc << 8) | *x as u64)
        }
        _ => default,
    }
}
fn first_bytes<'a>(fields: &'a HashMap<u64, Vec<FieldValue>>, number: u64) -> Option<&'a [u8]> {
    match fields.get(&number).and_then(|v| v.first()) {
        Some(FieldValue::Bytes(b)) => Some(b),
        _ => None,
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Frame {
    pub chunk_id: u64,
    pub index: u64,
    pub count: u64,
    pub payload: Vec<u8>,
}

pub fn encode_transport_frame(
    chunk_id: u64,
    index: u64,
    count: u64,
    chunk: &[u8],
) -> FResult<Vec<u8>> {
    if count < 1 || count > MAX_CHUNKS || index >= count {
        return Err(FrameError("invalid_frame"));
    }
    if chunk.len() > MAX_CHUNK_BYTES {
        return Err(FrameError("chunk_too_large"));
    }
    let mut out = uint_field(1, chunk_id);
    out.extend(uint_field(2, index));
    out.extend(uint_field(3, count));
    out.extend(bytes_field(4, chunk));
    Ok(out)
}

pub fn decode_transport_frame(data: &[u8]) -> FResult<Frame> {
    let fields = parse_fields(data)?;
    let frame = Frame {
        chunk_id: first_uint(&fields, 1, 0),
        index: first_uint(&fields, 2, 0),
        count: first_uint(&fields, 3, 1),
        payload: first_bytes(&fields, 4).unwrap_or(&[]).to_vec(),
    };
    if frame.count < 1 || frame.count > MAX_CHUNKS || frame.index >= frame.count {
        return Err(FrameError("invalid_frame"));
    }
    if frame.payload.len() > MAX_CHUNK_BYTES {
        return Err(FrameError("chunk_too_large"));
    }
    Ok(frame)
}

pub fn new_chunk_id() -> u64 {
    let mut b = [0u8; 8];
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut b);
    }
    u64::from_le_bytes(b)
}

pub fn encode_service(service: u64, frame: &[u8], chunk_id: Option<u64>) -> FResult<Vec<Vec<u8>>> {
    let mut record = uint_field(1, service);
    record.extend(bytes_field(2, frame));
    if record.len() > MAX_CHUNK_BYTES * MAX_CHUNKS as usize {
        return Err(FrameError("record_too_large"));
    }
    let count = ((record.len() + MAX_CHUNK_BYTES - 1) / MAX_CHUNK_BYTES).max(1) as u64;
    let ident = chunk_id.unwrap_or_else(new_chunk_id);
    (0..count)
        .map(|i| {
            let start = i as usize * MAX_CHUNK_BYTES;
            let end = ((i as usize + 1) * MAX_CHUNK_BYTES).min(record.len());
            encode_transport_frame(ident, i, count, &record[start..end])
        })
        .collect()
}

pub fn decode_service(data: &[u8]) -> FResult<(u64, Vec<u8>)> {
    let fields = parse_fields(data)?;
    if let Some(req) = first_bytes(&fields, 2) {
        if !req.is_empty() {
            return Ok((first_uint(&fields, 1, 0), req.to_vec()));
        }
    }
    if let Some(resp) = first_bytes(&fields, 1) {
        if !resp.is_empty() {
            if let Ok(nested) = parse_fields(resp) {
                if [2u64, 3, 4, 5].iter().any(|n| nested.contains_key(n)) {
                    return Ok((0, resp.to_vec()));
                }
            }
        }
    }
    Ok((0, Vec::new()))
}

/// Reassembles chunked transport frames into whole records, bounded.
#[derive(Default)]
pub struct FrameAssembler {
    records: HashMap<u64, (u64, HashMap<u64, Vec<u8>>)>, // id -> (count, chunks)
    order: VecDeque<u64>,
}
impl FrameAssembler {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn feed(&mut self, data: &[u8]) -> FResult<Option<Vec<u8>>> {
        let frame = decode_transport_frame(data)?;
        if !self.records.contains_key(&frame.chunk_id) {
            while self.records.len() >= 64 {
                if let Some(old) = self.order.pop_front() {
                    self.records.remove(&old);
                }
            }
            self.order.push_back(frame.chunk_id);
            self.records
                .insert(frame.chunk_id, (frame.count, HashMap::new()));
        }
        let complete = {
            let (count, chunks) = self.records.get_mut(&frame.chunk_id).unwrap();
            if *count != frame.count {
                return Err(FrameError("invalid_frame"));
            }
            chunks.insert(frame.index, frame.payload);
            chunks.len() as u64 == *count
        };
        if complete {
            let (count, chunks) = self.records.remove(&frame.chunk_id).unwrap();
            self.order.retain(|id| *id != frame.chunk_id);
            let mut out = Vec::new();
            for i in 0..count {
                out.extend_from_slice(&chunks[&i]);
            }
            if out.len() > MAX_INBOUND_MESSAGE {
                return Err(FrameError("record_too_large"));
            }
            return Ok(Some(out));
        }
        Ok(None)
    }
    pub fn clear(&mut self) {
        self.records.clear();
        self.order.clear();
    }
}
pub type FrameDecoder = FrameAssembler;

pub fn application_request(
    stream_id: u64,
    verb: &str,
    path: &str,
    body: &[u8],
    headers: &[(String, String)],
    end_body: bool,
) -> Vec<u8> {
    let mut request = str_field(1, verb);
    request.extend(str_field(2, path));
    for (k, v) in headers {
        let mut h = str_field(1, k);
        h.extend(str_field(2, v));
        request.extend(bytes_field(3, &h));
    }
    if !body.is_empty() {
        request.extend(bytes_field(4, body));
    }
    request.extend(uint_field(5, if end_body { 1 } else { 0 }));
    let mut out = uint_field(1, stream_id);
    out.extend(bytes_field(2, &request));
    out
}

pub fn body_chunk_frame(stream_id: u64, body: &[u8], end_body: bool) -> Vec<u8> {
    let mut chunk = bytes_field(1, body);
    chunk.extend(uint_field(2, if end_body { 1 } else { 0 }));
    let mut out = uint_field(1, stream_id);
    out.extend(bytes_field(4, &chunk));
    out
}

pub fn reset_frame(stream_id: u64, code: u64, message: &str) -> Vec<u8> {
    let mut reset = uint_field(1, code);
    reset.extend(str_field(2, message));
    let mut out = uint_field(1, stream_id);
    out.extend(bytes_field(5, &reset));
    out
}

pub fn encode_control_message(message: &Value) -> FResult<Vec<u8>> {
    if !message.is_object() {
        return Err(FrameError("outbound_invalid"));
    }
    let raw = serde_json::to_vec(message).map_err(|_| FrameError("outbound_invalid"))?;
    if raw.len() > MAX_OUTBOUND_MESSAGE {
        return Err(FrameError("outbound_too_large"));
    }
    let mut out = (raw.len() as u32).to_le_bytes().to_vec();
    out.extend(raw);
    Ok(out)
}

#[derive(Default)]
pub struct ControlMessageDecoder {
    buffer: Vec<u8>,
    limit: usize,
}
impl ControlMessageDecoder {
    pub fn new() -> Self {
        Self {
            buffer: Vec::new(),
            limit: MAX_INBOUND_MESSAGE,
        }
    }
    pub fn feed(&mut self, data: &[u8]) -> FResult<Vec<Value>> {
        self.buffer.extend_from_slice(data);
        let mut messages = Vec::new();
        while self.buffer.len() >= 4 {
            let len = u32::from_le_bytes(self.buffer[..4].try_into().unwrap()) as usize;
            if len > self.limit {
                return Err(FrameError("inbound_too_large"));
            }
            if self.buffer.len() < len + 4 {
                break;
            }
            let raw: Vec<u8> = self.buffer.drain(..len + 4).skip(4).collect();
            if raw.is_empty() {
                continue;
            }
            let msg: Value =
                serde_json::from_slice(&raw).map_err(|_| FrameError("protocol_error"))?;
            if !msg.is_object() {
                return Err(FrameError("protocol_error"));
            }
            messages.push(msg);
        }
        if self.buffer.len() > self.limit + 4 {
            return Err(FrameError("inbound_too_large"));
        }
        Ok(messages)
    }
    pub fn clear(&mut self) {
        self.buffer.clear();
    }
}

pub fn dedupe_key(invoke_id: &str) -> String {
    format!("{:x}", Sha256::digest(invoke_id.as_bytes()))
}

/// Bounded persisted invoke-id journal (ids hashed, never raw params).
pub struct DedupeJournal {
    path: PathBuf,
    ids: VecDeque<String>,
    cap: usize,
}
impl DedupeJournal {
    pub fn new(path: PathBuf) -> Self {
        let mut journal = Self {
            path,
            ids: VecDeque::new(),
            cap: 4096,
        };
        if let Ok(raw) = fs::read_to_string(&journal.path) {
            for line in raw.lines() {
                if line.len() == 64 {
                    journal.ids.push_back(line.to_string());
                }
            }
            while journal.ids.len() > journal.cap {
                journal.ids.pop_front();
            }
        }
        journal
    }
    pub fn seen(&self, invoke_id: &str) -> bool {
        !invoke_id.is_empty() && invoke_id.len() <= 256 && self.ids.contains(&dedupe_key(invoke_id))
    }
    pub fn add(&mut self, invoke_id: &str) {
        if invoke_id.is_empty() || invoke_id.len() > 256 {
            return;
        }
        let key = dedupe_key(invoke_id);
        if self.ids.contains(&key) {
            return;
        }
        self.ids.push_back(key);
        while self.ids.len() > self.cap {
            self.ids.pop_front();
        }
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut f) = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.path)
        {
            for id in &self.ids {
                let _ = writeln!(f, "{id}");
            }
        }
    }
}

/// Single-daemon lock: 0600 pid/node file; a live owner is never killed.
pub struct DeviceLock {
    path: PathBuf,
    node_id: String,
    owned: bool,
}
impl DeviceLock {
    pub fn new(path: PathBuf, node_id: &str) -> Self {
        Self {
            path,
            node_id: node_id.to_string(),
            owned: false,
        }
    }
    fn alive(pid: i64) -> bool {
        pid > 1 && Path::new(&format!("/proc/{pid}")).exists()
    }
    pub fn running(path: &Path) -> bool {
        fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get("pid").and_then(|p| p.as_i64()))
            .map(Self::alive)
            .unwrap_or(false)
    }
    pub fn acquire(&mut self) -> bool {
        if Self::running(&self.path) {
            return false;
        }
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let payload = serde_json::json!({"pid": std::process::id(), "node_id": self.node_id});
        let ok = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&self.path)
            .and_then(|mut f| writeln!(f, "{payload}"))
            .is_ok();
        self.owned = ok;
        ok
    }
    pub fn release(&mut self) {
        if self.owned {
            let _ = fs::remove_file(&self.path);
            self.owned = false;
        }
    }
}
impl Drop for DeviceLock {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn autostart_unit(binary: &Path, workspaces: &[PathBuf]) -> String {
    let ws: Vec<String> = workspaces
        .iter()
        .map(|w| format!("--workspace {}", w.display()))
        .collect();
    format!("[Unit]\nDescription=muse-cli-bridge device daemon\nAfter=network-online.target\n\n[Service]\nExecStart={} device daemon {}\nRestart=on-failure\nRestartSec=5\n\n[Install]\nWantedBy=default.target\n",
        binary.display(), ws.join(" "))
}
