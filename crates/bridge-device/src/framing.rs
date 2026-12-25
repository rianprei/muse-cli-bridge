//! Wire framing ported from device/framing.py, dedupe.py, lock.py and
//! autostart.py: protobuf-varint transport chunks, service records,
//! control-stream JSON, the persisted dedupe journal, the flock daemon
//! lock and the systemd autostart unit text.

use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

pub const MAX_CHUNK_BYTES: usize = 65_489;
pub const MAX_CHUNKS: u64 = 256;
pub const MAX_OUTBOUND_MESSAGE: usize = 256 * 1024;
pub const MAX_INBOUND_MESSAGE: usize = 4 * 1024 * 1024;
pub const MAX_ASSEMBLY_TOTAL: usize = 32 * 1024 * 1024;
pub const MAX_ASSEMBLY_RECORDS: usize = 64;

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
fn first_bytes(fields: &HashMap<u64, Vec<FieldValue>>, number: u64) -> Option<&[u8]> {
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
    if !(1..=MAX_CHUNKS).contains(&count) || index >= count {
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
    let count = record.len().div_ceil(MAX_CHUNK_BYTES).max(1) as u64;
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

/// Reassembles chunked transport frames into whole records, bounded
/// (device/framing.py FrameAssembler: retransmits deduped, a conflicting
/// retransmit or oversized record drops the record with a fixed error,
/// a count mismatch drops it silently, total assembly is capped by
/// evicting the oldest records).
type AssemblyRecord = (u64, HashMap<u64, Vec<u8>>, usize);
#[derive(Default)]
pub struct FrameAssembler {
    records: HashMap<u64, AssemblyRecord>,
    order: VecDeque<u64>,
}
impl FrameAssembler {
    pub fn new() -> Self {
        Self::default()
    }
    fn drop_record(&mut self, chunk_id: u64) {
        self.records.remove(&chunk_id);
        self.order.retain(|id| *id != chunk_id);
    }
    pub fn feed(&mut self, data: &[u8]) -> FResult<Option<Vec<u8>>> {
        let frame = decode_transport_frame(data)?;
        if !self.records.contains_key(&frame.chunk_id) {
            while self.records.len() >= MAX_ASSEMBLY_RECORDS {
                match self.order.pop_front() {
                    Some(old) => {
                        self.records.remove(&old);
                    }
                    None => break,
                }
            }
            self.order.push_back(frame.chunk_id);
            self.records
                .insert(frame.chunk_id, (frame.count, HashMap::new(), 0));
        }
        {
            let (count, chunks, _) = self.records.get(&frame.chunk_id).unwrap();
            if *count != frame.count {
                self.drop_record(frame.chunk_id);
                return Ok(None);
            }
            if let Some(prior) = chunks.get(&frame.index) {
                if *prior != frame.payload {
                    self.drop_record(frame.chunk_id);
                    return Err(FrameError("invalid_frame"));
                }
                return Ok(None);
            }
        }
        let mut total: usize = self.records.values().map(|r| r.2).sum();
        while total + frame.payload.len() > MAX_ASSEMBLY_TOTAL && self.records.len() > 1 {
            match self.order.iter().find(|id| **id != frame.chunk_id).copied() {
                Some(old) => {
                    if let Some(rec) = self.records.remove(&old) {
                        total -= rec.2;
                    }
                    self.order.retain(|id| *id != old);
                }
                None => break,
            }
        }
        let complete = {
            let (count, chunks, size) = self.records.get_mut(&frame.chunk_id).unwrap();
            *size += frame.payload.len();
            let oversized = *size > MAX_INBOUND_MESSAGE;
            chunks.insert(frame.index, frame.payload);
            if oversized {
                None
            } else {
                Some(chunks.len() as u64 == *count)
            }
        };
        match complete {
            None => {
                self.drop_record(frame.chunk_id);
                Err(FrameError("invalid_frame"))
            }
            Some(false) => Ok(None),
            Some(true) => {
                let (count, chunks, _) = self.records.remove(&frame.chunk_id).unwrap();
                self.order.retain(|id| *id != frame.chunk_id);
                let mut out = Vec::new();
                for i in 0..count {
                    out.extend_from_slice(&chunks[&i]);
                }
                Ok(Some(out))
            }
        }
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

/// One decoded service frame (device/framing.py decode_service_frame).
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceFrame {
    pub id: u64,
    pub kind: &'static str,
    pub status: u64,
    pub verb: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub end: bool,
}

fn header_list(fields: &HashMap<u64, Vec<FieldValue>>, number: u64) -> Vec<(String, String)> {
    let mut out = Vec::new();
    if let Some(items) = fields.get(&number) {
        for item in items {
            if let FieldValue::Bytes(raw) = item {
                if let Ok(header) = parse_fields(raw) {
                    out.push((
                        String::from_utf8_lossy(first_bytes(&header, 1).unwrap_or(&[]))
                            .into_owned(),
                        String::from_utf8_lossy(first_bytes(&header, 2).unwrap_or(&[]))
                            .into_owned(),
                    ));
                }
            }
        }
    }
    out
}

pub fn decode_service_frame(data: &[u8]) -> FResult<ServiceFrame> {
    let parsed = parse_fields(data)?;
    let id = first_uint(&parsed, 1, 0);
    let blank = |kind| ServiceFrame {
        id,
        kind,
        status: 0,
        verb: String::new(),
        path: String::new(),
        headers: Vec::new(),
        body: Vec::new(),
        end: false,
    };
    if let Some(response) = first_bytes(&parsed, 3) {
        let resp = parse_fields(response)?;
        let mut frame = blank("response");
        frame.status = first_uint(&resp, 1, 0);
        frame.headers = header_list(&resp, 2);
        frame.body = first_bytes(&resp, 3).unwrap_or(&[]).to_vec();
        frame.end = first_uint(&resp, 4, 0) == 1;
        return Ok(frame);
    }
    if let Some(request) = first_bytes(&parsed, 2) {
        let req = parse_fields(request)?;
        let mut frame = blank("request");
        frame.verb = String::from_utf8_lossy(first_bytes(&req, 1).unwrap_or(&[])).into_owned();
        frame.path = String::from_utf8_lossy(first_bytes(&req, 2).unwrap_or(&[])).into_owned();
        frame.headers = header_list(&req, 3);
        frame.body = first_bytes(&req, 4).unwrap_or(&[]).to_vec();
        frame.end = first_uint(&req, 5, 0) == 1;
        return Ok(frame);
    }
    if let Some(chunk) = first_bytes(&parsed, 4) {
        let chunk = parse_fields(chunk)?;
        let mut frame = blank("body");
        frame.body = first_bytes(&chunk, 1).unwrap_or(&[]).to_vec();
        frame.end = first_uint(&chunk, 2, 0) == 1;
        return Ok(frame);
    }
    if parsed.contains_key(&5) {
        return Ok(blank("reset"));
    }
    Err(FrameError("unexpected_frame"))
}

/// Reduce a tool error to a short fixed-shape code (never free text).
pub fn safe_error_code(value: Option<&str>) -> String {
    if let Some(value) = value {
        if !value.is_empty()
            && value.chars().count() <= 80
            && value
                .chars()
                .all(|c| c.is_alphanumeric() || c == '_' || c == '-')
        {
            return value.chars().take(80).collect();
        }
    }
    "command_failed".to_string()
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

pub struct ControlMessageDecoder {
    buffer: Vec<u8>,
    limit: usize,
}
impl Default for ControlMessageDecoder {
    fn default() -> Self {
        Self::new()
    }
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

pub const MAX_DEDUPE_IDS: usize = 4096;

/// Bounded persisted invoke-id journal (device/dedupe.py): private 0600
/// JSON `{"ids": [...]}` so a replayed mutating invoke after a restart is
/// answered without executing again. Ids only, never params. The earlier
/// Rust hashed-line format is still read and migrated on the next add.
pub struct DedupeJournal {
    path: PathBuf,
    ids: VecDeque<String>,
    hashed: VecDeque<String>,
    cap: usize,
}
impl DedupeJournal {
    pub fn new(path: PathBuf) -> Self {
        Self::with_cap(path, MAX_DEDUPE_IDS)
    }
    pub fn with_cap(path: PathBuf, cap: usize) -> Self {
        let cap = cap.max(1);
        let mut journal = Self {
            path,
            ids: VecDeque::new(),
            hashed: VecDeque::new(),
            cap,
        };
        if let Ok(raw) = fs::read_to_string(&journal.path) {
            let parsed = serde_json::from_str::<Value>(&raw).ok();
            match parsed
                .as_ref()
                .and_then(|v| v.get("ids"))
                .and_then(|v| v.as_array())
            {
                Some(list) => {
                    for item in list
                        .iter()
                        .rev()
                        .take(cap)
                        .collect::<Vec<_>>()
                        .into_iter()
                        .rev()
                    {
                        if let Some(id) = item.as_str() {
                            if !id.is_empty()
                                && id.len() <= 256
                                && !journal.ids.iter().any(|x| x == id)
                            {
                                journal.ids.push_back(id.to_string());
                            }
                        }
                    }
                }
                None => {
                    for line in raw.lines() {
                        if line.len() == 64 && line.chars().all(|c| c.is_ascii_hexdigit()) {
                            journal.hashed.push_back(line.to_string());
                        }
                    }
                    while journal.hashed.len() > cap {
                        journal.hashed.pop_front();
                    }
                }
            }
        }
        journal
    }
    pub fn seen(&self, invoke_id: &str) -> bool {
        !invoke_id.is_empty()
            && invoke_id.len() <= 256
            && (self.ids.iter().any(|x| x == invoke_id)
                || self.hashed.contains(&dedupe_key(invoke_id)))
    }
    pub fn add(&mut self, invoke_id: &str) {
        if invoke_id.is_empty() || invoke_id.len() > 256 || self.seen(invoke_id) {
            return;
        }
        self.ids.push_back(invoke_id.to_string());
        while self.ids.len() > self.cap {
            self.ids.pop_front();
        }
        let _ = self.persist();
    }
    fn persist(&self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
                let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
            }
        }
        let payload = serde_json::json!({"ids": self.ids.iter().collect::<Vec<_>>()});
        let tmp = self
            .path
            .with_extension(format!("tmp-{}", std::process::id()));
        let write = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            file.write_all(payload.to_string().as_bytes())?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &self.path)?;
            fs::set_permissions(&self.path, fs::Permissions::from_mode(0o600))
        })();
        if write.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write
    }
}

/// Single-daemon lock (device/lock.py): flock-held 0600 pid/node file.
/// A live owner is never killed; a stale pid is replaced. The fd (and the
/// flock) is held for the daemon's lifetime, so a second daemon on the
/// same state fails soft instead of registering the node twice.
pub struct DeviceLock {
    path: PathBuf,
    node_id: String,
    file: Option<fs::File>,
}
fn flock(file: &fs::File, operation: i32) -> std::io::Result<()> {
    use std::os::unix::io::AsRawFd;
    extern "C" {
        fn flock(fd: i32, operation: i32) -> i32;
    }
    if unsafe { flock(file.as_raw_fd(), operation) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}
const LOCK_EX: i32 = 2;
const LOCK_NB: i32 = 4;
const LOCK_UN: i32 = 8;
impl DeviceLock {
    pub fn new(path: PathBuf, node_id: &str) -> Self {
        Self {
            path,
            node_id: node_id.to_string(),
            file: None,
        }
    }
    fn alive(pid: i64) -> bool {
        pid > 1 && Path::new(&format!("/proc/{pid}")).exists()
    }
    fn owner_pid(path: &Path) -> Option<i64> {
        fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|v| v.get("pid").and_then(|p| p.as_i64()))
    }
    pub fn running(path: &Path) -> bool {
        Self::owner_pid(path).map(Self::alive).unwrap_or(false)
    }
    pub fn acquire(&mut self) -> bool {
        use std::io::{Seek, SeekFrom};
        if self.file.is_some() {
            return true;
        }
        let node_id = self.node_id.clone();
        let path = self.path.clone();
        let attempt = (|| -> Option<fs::File> {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent).ok()?;
                    let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
                }
            }
            if let Ok(meta) = fs::symlink_metadata(&path) {
                if !meta.file_type().is_file() || meta.nlink() > 1 {
                    return None;
                }
            }
            let mut file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(&path)
                .ok()?;
            let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
            flock(&file, LOCK_EX | LOCK_NB).ok()?;
            if let Some(owner) = Self::owner_pid(&path) {
                if Self::alive(owner) && owner != std::process::id() as i64 {
                    let _ = flock(&file, LOCK_UN);
                    return None;
                }
            }
            file.set_len(0).ok()?;
            file.seek(SeekFrom::Start(0)).ok()?;
            let payload = serde_json::json!({"pid": std::process::id(), "node_id": node_id});
            file.write_all(payload.to_string().as_bytes()).ok()?;
            file.sync_all().ok()?;
            Some(file)
        })();
        match attempt {
            Some(file) => {
                self.file = Some(file);
                true
            }
            None => false,
        }
    }
    pub fn release(&mut self) {
        if let Some(file) = self.file.take() {
            let _ = file.set_len(0);
            let _ = file.sync_all();
            let _ = flock(&file, LOCK_UN);
        }
    }
}
impl Drop for DeviceLock {
    fn drop(&mut self) {
        self.release();
    }
}

pub fn shlex_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "@%_+=:,./-".contains(c))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// systemd --user unit text (device/autostart.py UNIT_TEMPLATE).
pub fn autostart_unit(binary: &Path, workspaces: &[PathBuf]) -> String {
    let mut argv = vec![
        shlex_quote(&binary.display().to_string()),
        "device".to_string(),
        "daemon".to_string(),
    ];
    for root in workspaces {
        argv.push("--workspace".to_string());
        argv.push(shlex_quote(&root.display().to_string()));
    }
    format!("[Unit]\nDescription=Muse CLI Bridge headless device daemon\nAfter=network-online.target\nWants=network-online.target\n\n[Service]\nType=simple\nExecStart={}\nRestart=always\nRestartSec=5\n# Commands run by the daemon share its cgroup: an OOM-killed job must not stop it.\nOOMPolicy=continue\n\n[Install]\nWantedBy=default.target\n", argv.join(" "))
}

/// Healthcheck oneshot: restarts the daemon unit if it is not active.
/// Log goes to ~/.local/state/muse-bridge/ via systemd StandardOutput.
pub fn healthcheck_service_unit() -> String {
    "[Unit]\nDescription=Muse CLI Bridge healthcheck\n\n[Service]\nType=oneshot\nExecStart=/bin/sh -c \"systemctl --user is-active --quiet muse-cli-bridge.service || systemctl --user restart muse-cli-bridge.service\"\nStandardOutput=append:%h/.local/state/muse-bridge/healthcheck.log\nStandardError=append:%h/.local/state/muse-bridge/healthcheck.log\n".to_string()
}
/// Healthcheck timer: every 2 minutes (BRIDGE.md contract).
pub fn healthcheck_timer_unit() -> String {
    "[Unit]\nDescription=Muse CLI Bridge healthcheck timer\n\n[Timer]\nOnBootSec=2min\nOnUnitActiveSec=2min\nUnit=muse-cli-bridge-healthcheck.service\n\n[Install]\nWantedBy=timers.target\n".to_string()
}
