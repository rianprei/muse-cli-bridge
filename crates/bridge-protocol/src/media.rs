//! Image/video generation over the Muse web agent, via the Noise gateway.
//!
//! Muse has no dedicated generation endpoint: its agent creates media with
//! its own tools and writes the finished file into the VM workspace. Each
//! request runs in a fresh ephemeral side chat (deleted afterwards),
//! harvests the file reference from presentation/assistant events,
//! downloads the bytes over the `fs.raw` route, and best-effort removes
//! the generated/uploaded workspace files.
//!
//! Protocol reference: `src/core/media.mjs` + `src/core/link.mjs` from
//! shroomgaze/muse-app (MIT), reimplemented in Rust — no code copied.
//!
//! Errors are short fixed codes (`media_timeout`, `media_not_generated`,
//! `media_download_failed`, ...) or the gateway error string, which
//! `noise.rs` already sanitizes. No prompt, reference bytes or secret
//! value ever appears in an error.

use std::collections::HashSet;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use serde_json::{json, Value};

use crate::noise::{history_events, NoiseClient, NoiseEngine};

/// Downloaded/generated asset size cap (100 MiB).
const MAX_MEDIA_BYTES: usize = 100 * 1024 * 1024;
/// Reference images per request.
const MAX_MEDIA_REFERENCES: usize = 8;
/// References up to this size ride inline as `image` chat items; larger
/// ones are uploaded to the workspace and sent as `file_ref` items.
const INLINE_REFERENCE_MAX_BYTES: usize = 9 * 1024 * 1024;
/// Chunk size for workspace uploads (`fs.write` appends).
const UPLOAD_CHUNK_BYTES: usize = 512 * 1024;
/// History poll cadence while the agent generates.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// After the assistant completes, how long to wait for a presentation
/// event before falling back to resources/content links.
const FINAL_GRACE: Duration = Duration::from_secs(3);
/// Default poll timeout; overridable via `MUSE_BRIDGE_MEDIA_TIMEOUT_SECS`
/// (clamped to 30..=900).
const DEFAULT_TIMEOUT_SECS: u64 = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
}

impl MediaKind {
    fn as_str(self) -> &'static str {
        match self {
            MediaKind::Image => "image",
            MediaKind::Video => "video",
        }
    }

    fn from_str_opt(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "image" => Some(MediaKind::Image),
            "video" => Some(MediaKind::Video),
            _ => None,
        }
    }
}

/// One reference image attached to a generation request.
#[derive(Debug, Clone)]
pub struct MediaReference {
    pub mime_type: String,
    pub data_base64: String,
    pub filename: String,
}

#[derive(Debug, Clone)]
pub struct MediaRequest {
    pub kind: MediaKind,
    pub prompt: String,
    pub size: Option<String>,
    pub seconds: Option<u32>,
    pub output_format: Option<String>,
    pub references: Vec<MediaReference>,
}

/// One downloaded generated file.
#[derive(Clone)]
pub struct MediaAsset {
    pub kind: MediaKind,
    pub mime_type: String,
    pub filename: String,
    pub data: Vec<u8>,
    pub width: Option<u64>,
    pub height: Option<u64>,
    pub duration_ms: Option<u64>,
}

impl std::fmt::Debug for MediaAsset {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never dump the payload bytes into a log line.
        f.debug_struct("MediaAsset")
            .field("kind", &self.kind)
            .field("mime_type", &self.mime_type)
            .field("filename", &self.filename)
            .field("data_len", &self.data.len())
            .field("width", &self.width)
            .field("height", &self.height)
            .field("duration_ms", &self.duration_ms)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct MediaResult {
    pub assets: Vec<MediaAsset>,
    pub text: String,
}

// --- mime / filename helpers ---------------------------------------------------

fn normalize_mime(value: &str) -> String {
    value
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

fn kind_from_mime(mime: &str) -> Option<MediaKind> {
    let normalized = normalize_mime(mime);
    if normalized.starts_with("image/") {
        Some(MediaKind::Image)
    } else if normalized.starts_with("video/") {
        Some(MediaKind::Video)
    } else {
        None
    }
}

fn mime_for_filename(filename: &str) -> &'static str {
    let base = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    let Some((_, ext)) = base.rsplit_once('.') else {
        return "application/octet-stream";
    };
    match ext.to_ascii_lowercase().as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "tif" | "tiff" => "image/tiff",
        "svg" => "image/svg+xml",
        "mp4" => "video/mp4",
        "m4v" => "video/x-m4v",
        "mov" => "video/quicktime",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "avi" => "video/x-msvideo",
        "mpeg" | "mpg" => "video/mpeg",
        "3gp" => "video/3gpp",
        _ => "application/octet-stream",
    }
}

fn ext_for_mime(mime: &str) -> &'static str {
    match normalize_mime(mime).as_str() {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/bmp" => "bmp",
        "image/tiff" => "tiff",
        "image/svg+xml" => "svg",
        "video/mp4" => "mp4",
        "video/x-m4v" => "m4v",
        "video/quicktime" => "mov",
        "video/webm" => "webm",
        "video/x-matroska" => "mkv",
        "video/x-msvideo" => "avi",
        "video/mpeg" => "mpg",
        "video/3gpp" => "3gp",
        _ => "",
    }
}

/// Basename of `name` with control characters stripped, capped at 120
/// chars; falls back to `{prefix}-{index}[.ext]` when empty.
fn sanitize_filename(name: &str, mime: &str, prefix: &str, index: usize) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(120)
        .collect();
    if !cleaned.is_empty() {
        return cleaned;
    }
    let ext = ext_for_mime(mime);
    if ext.is_empty() {
        format!("{prefix}-{index}")
    } else {
        format!("{prefix}-{index}.{ext}")
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or_default()
}

// --- workspace path validation -------------------------------------------------

/// Percent-decode one path segment. Returns `None` on malformed `%`
/// escapes or non-UTF-8 output (caller then rejects the whole path,
/// rather than guessing).
fn percent_decode_segment(segment: &str) -> Option<String> {
    if !segment.contains('%') {
        return Some(segment.to_string());
    }
    let bytes = segment.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            let byte = u8::from_str_radix(hex, 16).ok()?;
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Normalize a Muse workspace media reference (`sandbox://workspace/...`,
/// `/workspace/...` or `workspace/...`) to a safe relative path. Only
/// paths under `workspace/` survive; `.`/`..` segments (raw or
/// percent-encoded), embedded `/` after decoding, backslashes and
/// control characters are rejected.
fn media_path(value: &str) -> Option<String> {
    let mut raw = value.trim();
    if raw.is_empty() {
        return None;
    }
    raw = raw.split('#').next().unwrap_or_default();
    raw = raw.split('?').next().unwrap_or_default();
    raw = raw.strip_prefix("sandbox://").unwrap_or(raw);
    raw = raw.trim_start_matches('/');
    if !raw.starts_with("workspace/") {
        return None;
    }
    let mut segments: Vec<String> = Vec::new();
    for segment in raw.split('/') {
        let decoded = percent_decode_segment(segment)?;
        if decoded.is_empty()
            || decoded == "."
            || decoded == ".."
            || decoded.contains('/')
            || decoded.contains('\\')
            || decoded.chars().any(|c| c.is_control())
        {
            return None;
        }
        segments.push(decoded);
    }
    if segments.len() < 2 || segments[0] != "workspace" {
        return None;
    }
    Some(segments.join("/"))
}

// --- event harvesting ------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssetSource {
    Presentation,
    Resources,
    Content,
}

impl AssetSource {
    fn as_str(self) -> &'static str {
        match self {
            AssetSource::Presentation => "presentation",
            AssetSource::Resources => "resources",
            AssetSource::Content => "content",
        }
    }
}

/// A generated-file reference harvested from chat events, before download.
#[derive(Debug, Clone)]
struct HarvestedAsset {
    kind: MediaKind,
    path: String,
    mime_type: String,
    filename: String,
    source: AssetSource,
    width: Option<u64>,
    height: Option<u64>,
    size_bytes: Option<u64>,
    duration_ms: Option<u64>,
}

struct AssetInput<'a> {
    source: AssetSource,
    kind: Option<MediaKind>,
    path: Option<&'a str>,
    mime_type: Option<&'a str>,
    width: Option<u64>,
    height: Option<u64>,
    size_bytes: Option<u64>,
    duration_ms: Option<u64>,
}

fn add_asset(out: &mut Vec<HarvestedAsset>, seen: &mut HashSet<String>, input: AssetInput<'_>) {
    let Some(path) = input.path.and_then(media_path) else {
        return;
    };
    let inferred_mime = mime_for_filename(&path);
    let kind = input
        .kind
        .or_else(|| input.mime_type.and_then(kind_from_mime))
        .or_else(|| kind_from_mime(inferred_mime));
    let Some(kind) = kind else {
        return;
    };
    // Prefer the declared mime; fall back to the extension when the
    // declared one is missing or not a media type at all.
    let declared = input.mime_type.map(normalize_mime).unwrap_or_default();
    let mime_type = if kind_from_mime(&declared).is_some() {
        declared
    } else {
        inferred_mime.to_string()
    };
    if kind_from_mime(&mime_type).is_none() {
        return;
    }
    let key = format!("{}:{path}", input.source.as_str());
    if !seen.insert(key) {
        return;
    }
    let filename = sanitize_filename(basename(&path), &mime_type, kind.as_str(), 1);
    out.push(HarvestedAsset {
        kind,
        path,
        mime_type,
        filename,
        source: input.source,
        width: input.width,
        height: input.height,
        size_bytes: input.size_bytes,
        duration_ms: input.duration_ms,
    });
}

fn str_field<'a>(value: Option<&'a Value>, key: &str) -> Option<&'a str> {
    value.and_then(|v| v.get(key)).and_then(Value::as_str)
}

fn num_value(value: Option<&Value>) -> Option<u64> {
    match value {
        Some(Value::Number(n)) => {
            if let Some(u) = n.as_u64() {
                Some(u)
            } else {
                n.as_f64()
                    .filter(|f| f.is_finite() && *f >= 0.0)
                    .map(|f| f as u64)
            }
        }
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .map(|f| f as u64),
        _ => None,
    }
}

fn num_field(value: Option<&Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| num_value(value.and_then(|v| v.get(key))))
}

fn event_name(event: &Value) -> &str {
    event
        .get("event_name")
        .and_then(Value::as_str)
        .or_else(|| event.get("event").and_then(Value::as_str))
        .unwrap_or_default()
}

fn payload_of(event: &Value) -> Option<&Value> {
    event.get("payload").filter(|p| p.is_object())
}

/// Commentary (thinking/status narration) never carries the result and
/// must not count as the final assistant message.
fn is_commentary_event(event: &Value) -> bool {
    for holder in [payload_of(event), Some(event)] {
        let metadata = holder
            .and_then(|h| h.get("metadata"))
            .filter(|m| m.is_object());
        if str_field(metadata, "message_kind") == Some("commentary")
            || str_field(metadata, "recipient") == Some("commentary")
        {
            return true;
        }
    }
    false
}

fn add_presentation_assets(
    out: &mut Vec<HarvestedAsset>,
    seen: &mut HashSet<String>,
    event: &Value,
) {
    let payload = payload_of(event);
    let Some(kind) = str_field(payload, "kind").and_then(MediaKind::from_str_opt) else {
        return;
    };
    let data = payload
        .and_then(|p| p.get("data"))
        .filter(|d| d.is_object());
    let list_key = match kind {
        MediaKind::Image => "images",
        MediaKind::Video => "videos",
    };
    let list = data.and_then(|d| d.get(list_key)).and_then(Value::as_array);
    let before = out.len();
    if let Some(items) = list {
        for item in items.iter().filter(|i| i.is_object()) {
            let mime = str_field(Some(item), "mime")
                .or_else(|| str_field(Some(item), "mime_type"))
                .or_else(|| str_field(payload, "mime_type"));
            add_asset(
                out,
                seen,
                AssetInput {
                    source: AssetSource::Presentation,
                    kind: Some(mime.and_then(kind_from_mime).unwrap_or(kind)),
                    path: str_field(Some(item), "path")
                        .or_else(|| str_field(Some(item), "uri"))
                        .or_else(|| str_field(payload, "image_path"))
                        .or_else(|| str_field(payload, "video_path")),
                    mime_type: mime,
                    width: num_field(Some(item), &["width"]),
                    height: num_field(Some(item), &["height"]),
                    size_bytes: num_field(Some(item), &["byte_len", "size_bytes"]),
                    duration_ms: num_field(Some(item), &["duration_ms"]),
                },
            );
        }
    }
    if out.len() == before {
        // Fallback shape: a single path on the payload itself.
        if let Some(path) =
            str_field(payload, "image_path").or_else(|| str_field(payload, "video_path"))
        {
            add_asset(
                out,
                seen,
                AssetInput {
                    source: AssetSource::Presentation,
                    kind: Some(kind),
                    path: Some(path),
                    mime_type: str_field(payload, "mime_type"),
                    width: num_field(payload, &["width"]),
                    height: num_field(payload, &["height"]),
                    size_bytes: num_field(payload, &["byte_len", "size_bytes"]),
                    duration_ms: num_field(payload, &["duration_ms"]),
                },
            );
        }
    }
}

fn add_resource_assets(out: &mut Vec<HarvestedAsset>, seen: &mut HashSet<String>, event: &Value) {
    let Some(resources) = event.get("resources").and_then(Value::as_array) else {
        return;
    };
    for resource in resources.iter().filter(|r| r.is_object()) {
        // metadata arrives either as an object or as a JSON string.
        let parsed_meta: Value;
        let metadata: Option<&Value> = match resource.get("metadata") {
            Some(meta @ Value::Object(_)) => Some(meta),
            Some(Value::String(text)) => {
                parsed_meta = serde_json::from_str(text).unwrap_or(Value::Null);
                if parsed_meta.is_object() {
                    Some(&parsed_meta)
                } else {
                    None
                }
            }
            _ => None,
        };
        let mime = str_field(metadata, "mime_type")
            .or_else(|| str_field(metadata, "mime"))
            .or_else(|| str_field(Some(resource), "mime_type"));
        let kind = str_field(metadata, "kind")
            .or_else(|| str_field(Some(resource), "kind"))
            .and_then(MediaKind::from_str_opt)
            .or_else(|| mime.and_then(kind_from_mime));
        add_asset(
            out,
            seen,
            AssetInput {
                source: AssetSource::Resources,
                kind,
                path: str_field(metadata, "path")
                    .or_else(|| str_field(Some(resource), "uri"))
                    .or_else(|| str_field(Some(resource), "path")),
                mime_type: mime,
                width: num_field(metadata, &["width"])
                    .or_else(|| num_field(Some(resource), &["width"])),
                height: num_field(metadata, &["height"])
                    .or_else(|| num_field(Some(resource), &["height"])),
                size_bytes: num_field(metadata, &["size_bytes", "byte_len"]),
                duration_ms: num_field(metadata, &["duration_ms"]),
            },
        );
    }
}

fn add_content_assets(out: &mut Vec<HarvestedAsset>, seen: &mut HashSet<String>, event: &Value) {
    if is_commentary_event(event) {
        return;
    }
    let payload = payload_of(event);
    let mut text = String::new();
    for candidate in [
        str_field(Some(event), "display_text"),
        str_field(payload, "display_text"),
        str_field(payload, "content"),
    ]
    .into_iter()
    .flatten()
    {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(candidate);
    }
    let mut rest = text.as_str();
    while let Some(idx) = rest.find("sandbox://workspace/") {
        let tail = &rest[idx..];
        let end = tail
            .find(|c: char| {
                c.is_whitespace() || matches!(c, ')' | ']' | '"' | '\'' | '<' | '>' | '`')
            })
            .unwrap_or(tail.len());
        let raw = tail[..end].trim_end_matches(['.', ',', ';', ':']);
        add_asset(
            out,
            seen,
            AssetInput {
                source: AssetSource::Content,
                kind: kind_from_mime(mime_for_filename(raw)),
                path: Some(raw),
                mime_type: Some(mime_for_filename(raw)),
                width: None,
                height: None,
                size_bytes: None,
                duration_ms: None,
            },
        );
        rest = &tail[end.max(1)..];
    }
}

/// Harvest generated-media references from chat events. Presentation
/// events describe what the chat UI renders; assistant resources and
/// `sandbox://workspace/...` links in assistant text are the fallback.
/// Commentary is ignored.
fn extract_media_assets(events: &[Value]) -> Vec<HarvestedAsset> {
    let mut out: Vec<HarvestedAsset> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for event in events {
        match event_name(event) {
            "delta.presentation" => add_presentation_assets(&mut out, &mut seen, event),
            "message.assistant" => {
                if is_commentary_event(event) {
                    continue;
                }
                add_resource_assets(&mut out, &mut seen, event);
                add_content_assets(&mut out, &mut seen, event);
            }
            _ => {}
        }
    }
    out
}

/// Assets of the requested kind, preferring presentation events over
/// resources/content when any presentation asset exists. Duplicate paths
/// (same file via several sources) collapse to the first occurrence.
fn choose_media_assets(assets: &[HarvestedAsset], kind: MediaKind) -> Vec<HarvestedAsset> {
    let matching: Vec<&HarvestedAsset> = assets.iter().filter(|a| a.kind == kind).collect();
    let presentations: Vec<&HarvestedAsset> = matching
        .iter()
        .copied()
        .filter(|a| a.source == AssetSource::Presentation)
        .collect();
    let chosen = if presentations.is_empty() {
        matching
    } else {
        presentations
    };
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out: Vec<HarvestedAsset> = Vec::new();
    for asset in chosen {
        if seen.insert(asset.path.as_str()) {
            out.push(asset.clone());
        }
    }
    out
}

/// (any failed, text of last completed) over non-commentary assistant
/// messages. Status may sit on the payload or the event itself.
fn assistant_state(events: &[Value]) -> (bool, Option<String>) {
    let mut failed = false;
    let mut completed_text: Option<String> = None;
    for event in events {
        if event_name(event) != "message.assistant" || is_commentary_event(event) {
            continue;
        }
        let payload = payload_of(event);
        let status = str_field(payload, "status").or_else(|| str_field(Some(event), "status"));
        match status {
            Some("failed") => failed = true,
            Some("completed") => {
                let text = [
                    str_field(Some(event), "display_text"),
                    str_field(payload, "display_text"),
                    str_field(payload, "content"),
                    str_field(payload, "text"),
                    str_field(Some(event), "text"),
                    str_field(Some(event), "content"),
                ]
                .into_iter()
                .flatten()
                .find(|t| !t.is_empty())
                .unwrap_or_default();
                completed_text = Some(text.to_string());
            }
            _ => {}
        }
    }
    (failed, completed_text)
}

// --- prompt building -------------------------------------------------------------

fn clean_inline(value: &str, cap: usize) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(cap)
        .collect()
}

/// (label, extension) for a known output format, else `None`.
fn media_format(output_format: &str) -> Option<(&'static str, &'static str)> {
    match output_format.trim().to_ascii_lowercase().as_str() {
        "jpg" | "jpeg" => Some(("JPEG", "jpg")),
        "png" => Some(("PNG", "png")),
        "webp" => Some(("WebP", "webp")),
        "gif" => Some(("GIF", "gif")),
        "mp4" => Some(("MP4", "mp4")),
        "mov" => Some(("MOV", "mov")),
        "webm" => Some(("WebM", "webm")),
        "mkv" => Some(("MKV", "mkv")),
        _ => None,
    }
}

/// Instruction sent to the agent in the ephemeral chat. The
/// `media-generation-<token>-` filename prefix is what later cleanup
/// keys on, so it is part of the contract, not decoration.
fn build_media_prompt(req: &MediaRequest, prompt: &str, token: &str) -> String {
    let references = req.references.len();
    let size = req
        .size
        .as_deref()
        .map(|s| clean_inline(s, 64))
        .filter(|s| !s.is_empty());
    let format_line = req
        .output_format
        .as_deref()
        .map(|f| clean_inline(f, 32))
        .filter(|f| !f.is_empty())
        .map(|format| match media_format(&format) {
            Some((label, ext)) => {
                format!(
                    "- Save the finished {} as {label} (.{ext}).",
                    req.kind.as_str()
                )
            }
            None => format!("- Output format: {format}."),
        });
    let mut lines: Vec<String> = Vec::new();
    match req.kind {
        MediaKind::Video => {
            lines.push(if references > 0 {
                "Create a video using the attached reference image(s) for this request:".to_string()
            } else {
                "Create a video for this request:".to_string()
            });
            lines.push(prompt.to_string());
            lines.push(String::new());
            lines.push("Requirements:".to_string());
            if let Some(seconds) = req.seconds {
                lines.push(format!("- Duration: about {seconds} seconds."));
            }
            if let Some(size) = &size {
                lines.push(format!("- Target size / aspect ratio: {size}."));
            }
            if let Some(line) = &format_line {
                lines.push(line.clone());
            }
            if references > 0 {
                lines.push(
                    "- Use the attached reference image(s) as the visual reference.".to_string(),
                );
            }
            lines.push(
                "- Use your video generation tool to create a real video file, not HTML, code, or a document."
                    .to_string(),
            );
            lines.push(format!(
                "- Save the finished video in the workspace with a filename starting with \"media-generation-{token}-\"."
            ));
        }
        MediaKind::Image => {
            lines.push(if references > 0 {
                "Edit the attached reference image(s) according to this request:".to_string()
            } else {
                "Generate an image for this request:".to_string()
            });
            lines.push(prompt.to_string());
            lines.push(String::new());
            lines.push("Requirements:".to_string());
            if let Some(size) = &size {
                lines.push(format!("- Target size / aspect ratio: {size}."));
            }
            if let Some(line) = &format_line {
                lines.push(line.clone());
            }
            if references > 0 {
                lines.push(
                    "- Preserve the attached reference image(s) unless the request asks to change them."
                        .to_string(),
                );
            }
            lines.push(
                "- Use your image generation tool to create a real image file, not HTML, code, or a document."
                    .to_string(),
            );
            lines.push(format!(
                "- Save the finished image in the workspace with a filename starting with \"media-generation-{token}-\"."
            ));
        }
    }
    lines.join("\n")
}

// --- references ------------------------------------------------------------------

struct PreparedReference {
    mime_type: String,
    filename: String,
    data: Vec<u8>,
    /// Canonical base64, only kept when the reference rides inline.
    data_base64: String,
}

fn decode_reference_base64(value: &str) -> Result<Vec<u8>, String> {
    let compact: String = value.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty()
        || !compact
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'='))
    {
        return Err("media_invalid_request".to_string());
    }
    let padded = match compact.len() % 4 {
        0 => compact,
        1 => return Err("media_invalid_request".to_string()),
        rem => format!("{compact}{}", "=".repeat(4 - rem)),
    };
    let data = base64::engine::general_purpose::STANDARD
        .decode(padded.as_bytes())
        .map_err(|_| "media_invalid_request".to_string())?;
    if data.is_empty() {
        return Err("media_invalid_request".to_string());
    }
    if data.len() > MAX_MEDIA_BYTES {
        return Err("media_too_large".to_string());
    }
    Ok(data)
}

fn prepare_references(references: &[MediaReference]) -> Result<Vec<PreparedReference>, String> {
    if references.len() > MAX_MEDIA_REFERENCES {
        return Err("media_invalid_request".to_string());
    }
    let mut prepared = Vec::with_capacity(references.len());
    for (index, reference) in references.iter().enumerate() {
        let mime_type = normalize_mime(&reference.mime_type);
        if !mime_type.starts_with("image/") || mime_type == "image/svg+xml" {
            return Err("media_invalid_request".to_string());
        }
        let data = decode_reference_base64(&reference.data_base64)?;
        let data_base64 = if data.len() <= INLINE_REFERENCE_MAX_BYTES {
            base64::engine::general_purpose::STANDARD.encode(&data)
        } else {
            String::new()
        };
        prepared.push(PreparedReference {
            filename: sanitize_filename(&reference.filename, &mime_type, "reference", index + 1),
            mime_type,
            data,
            data_base64,
        });
    }
    Ok(prepared)
}

fn base36(mut value: u128) -> String {
    if value == 0 {
        return "0".to_string();
    }
    let mut digits = Vec::new();
    while value > 0 {
        let digit = (value % 36) as u8;
        digits.push(if digit < 10 {
            b'0' + digit
        } else {
            b'a' + digit - 10
        });
        value /= 36;
    }
    digits.reverse();
    String::from_utf8(digits).unwrap_or_default()
}

fn random_token8() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..8].to_string()
}

// --- timeout -----------------------------------------------------------------------

fn timeout_from_env_value(value: Option<&str>) -> u64 {
    value
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_TIMEOUT_SECS)
        .clamp(30, 900)
}

fn media_timeout() -> Duration {
    let value = std::env::var("MUSE_BRIDGE_MEDIA_TIMEOUT_SECS").ok();
    Duration::from_secs(timeout_from_env_value(value.as_deref()))
}

// --- generation flow -----------------------------------------------------------------

impl NoiseClient {
    /// Generate an image or video in an ephemeral side chat and download
    /// the resulting file(s). The session and the generated/uploaded
    /// workspace files are removed best-effort before returning, on
    /// success and on error alike; cleanup never masks the main result.
    pub async fn generate_media(&self, req: &MediaRequest) -> Result<MediaResult, String> {
        let prompt = req.prompt.trim();
        if prompt.is_empty() {
            return Err("media_invalid_request".to_string());
        }
        let references = prepare_references(&req.references)?;
        let token = random_token8();
        let session_id = uuid::Uuid::new_v4().to_string();
        let mut uploaded_paths: Vec<String> = Vec::new();
        let mut generated_paths: Vec<String> = Vec::new();
        let mut send_attempted = false;
        let result = self
            .generate_media_inner(
                req,
                prompt,
                &references,
                &token,
                &session_id,
                &mut uploaded_paths,
                &mut generated_paths,
                &mut send_attempted,
            )
            .await;
        // Cleanup, best-effort: session first, then uploaded references,
        // then generated files. Only files carrying our token/prefix are
        // deleted — a harvested path may point at a pre-existing user
        // file the agent merely referenced.
        if send_attempted {
            self.delete_media_session(&session_id).await;
        }
        for path in &uploaded_paths {
            self.delete_workspace_path(path).await;
        }
        for path in &generated_paths {
            let name = basename(path);
            if name.contains(&token) || name.starts_with("media-generation-") {
                self.delete_workspace_path(path).await;
            }
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn generate_media_inner(
        &self,
        req: &MediaRequest,
        prompt: &str,
        references: &[PreparedReference],
        token: &str,
        session_id: &str,
        uploaded_paths: &mut Vec<String>,
        generated_paths: &mut Vec<String>,
        send_attempted: &mut bool,
    ) -> Result<MediaResult, String> {
        let mut items: Vec<Value> = vec![json!({
            "type": "text",
            "text": build_media_prompt(req, prompt, token),
        })];
        for reference in references {
            if reference.data.len() <= INLINE_REFERENCE_MAX_BYTES {
                items.push(json!({
                    "type": "image",
                    "mime_type": reference.mime_type,
                    "data_base64": reference.data_base64,
                    "filename": reference.filename,
                }));
            } else {
                let path = self.upload_reference(reference).await?;
                uploaded_paths.push(path.clone());
                items.push(json!({
                    "type": "file_ref",
                    "mime_type": reference.mime_type,
                    "path": path,
                    "filename": reference.filename,
                }));
            }
        }
        let body = json!({
            "items": items,
            "output_modality": "text",
            "session_id": session_id,
        });
        *send_attempted = true;
        self.request_raw("chat.send", Some(&body), None).await?;

        let timeout = media_timeout();
        let started = Instant::now();
        let mut final_since: Option<Instant> = None;
        let mut final_text = String::new();
        let chosen: Vec<HarvestedAsset> = loop {
            let history_body = json!({"limit": 100, "session_id": session_id});
            let raw = self
                .request_raw("chat.history", Some(&history_body), None)
                .await?;
            let events = history_events(&raw);
            let all = extract_media_assets(&events);
            for asset in &all {
                if !generated_paths.contains(&asset.path) {
                    generated_paths.push(asset.path.clone());
                }
            }
            let (failed, completed_text) = assistant_state(&events);
            if failed && completed_text.is_none() {
                return Err("media_generation_failed".to_string());
            }
            if let Some(text) = completed_text {
                final_text = text;
                if final_since.is_none() {
                    final_since = Some(Instant::now());
                }
            }
            if let Some(since) = final_since {
                let chosen = choose_media_assets(&all, req.kind);
                let has_presentation = chosen.iter().any(|a| a.source == AssetSource::Presentation);
                if has_presentation {
                    break chosen;
                }
                if since.elapsed() >= FINAL_GRACE {
                    if chosen.is_empty() {
                        return Err("media_not_generated".to_string());
                    }
                    break chosen;
                }
            }
            if started.elapsed() > timeout {
                return Err("media_timeout".to_string());
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        };

        let mut assets: Vec<MediaAsset> = Vec::with_capacity(chosen.len());
        for asset in chosen {
            if asset.size_bytes.is_some_and(|n| n > MAX_MEDIA_BYTES as u64) {
                return Err("media_too_large".to_string());
            }
            let query = json!({"*path": asset.path});
            let data = self
                .request_raw("fs.raw", None, Some(&query))
                .await
                .map_err(|_| "media_download_failed".to_string())?;
            if data.is_empty() {
                return Err("media_download_failed".to_string());
            }
            if data.len() > MAX_MEDIA_BYTES {
                return Err("media_too_large".to_string());
            }
            assets.push(MediaAsset {
                kind: asset.kind,
                mime_type: asset.mime_type,
                filename: asset.filename,
                data,
                width: asset.width,
                height: asset.height,
                duration_ms: asset.duration_ms,
            });
        }
        Ok(MediaResult {
            assets,
            text: final_text,
        })
    }

    /// Upload a large reference into `workspace/user/files/` in chunks
    /// (staging file + rename, so a partial upload never looks complete)
    /// and return its workspace path.
    async fn upload_reference(&self, reference: &PreparedReference) -> Result<String, String> {
        let safe: String = reference
            .filename
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                    c
                } else {
                    '_'
                }
            })
            .take(80)
            .collect();
        let safe = if safe.is_empty() {
            "file".to_string()
        } else {
            safe
        };
        let millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or_default();
        let dest = format!(
            "workspace/user/files/{}_{}_{safe}",
            base36(millis),
            random_token8()
        );
        let chunks: Vec<&[u8]> = reference.data.chunks(UPLOAD_CHUNK_BYTES).collect();
        let staging = format!("workspace/user/files/.upload-{}.part", random_token8());
        let target = if chunks.len() > 1 { &staging } else { &dest };
        for (index, chunk) in chunks.iter().enumerate() {
            let body = json!({
                "method": "/fs/write",
                "path": target,
                "data_base64": base64::engine::general_purpose::STANDARD.encode(chunk),
                "overwrite": index == 0,
                "append": index != 0,
                "create_parent": index == 0,
            });
            if let Err(err) = self.request_raw("fs.write", Some(&body), None).await {
                if chunks.len() > 1 && index > 0 {
                    self.delete_workspace_path(&staging).await;
                }
                return Err(err);
            }
        }
        if chunks.len() > 1 {
            let body = json!({
                "method": "/fs/rename",
                "source": staging,
                "destination": dest,
                "create_parent": true,
                "overwrite": true,
            });
            if let Err(err) = self.request_raw("fs.rename", Some(&body), None).await {
                self.delete_workspace_path(&staging).await;
                return Err(err);
            }
        }
        Ok(dest)
    }

    /// Best-effort session delete; the gateway answers 409 while the
    /// turn is still settling, so retry a few times before giving up.
    async fn delete_media_session(&self, session_id: &str) {
        let body = json!({
            "method": "/api/session/delete",
            "session_id": session_id,
        });
        for attempt in 0..5 {
            match self.request_raw("session.delete", Some(&body), None).await {
                Ok(_) => return,
                Err(err) if err.contains("status=409") && attempt < 4 => {
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                }
                Err(_) => return,
            }
        }
    }

    async fn delete_workspace_path(&self, path: &str) {
        let body = json!({
            "method": "/fs/delete",
            "path": path,
            "recursive": true,
        });
        let _ = self.request_raw("fs.delete", Some(&body), None).await;
    }
}

impl NoiseEngine {
    /// Passthrough to the engine's Noise client; see
    /// [`NoiseClient::generate_media`].
    pub async fn generate_media(&self, req: &MediaRequest) -> Result<MediaResult, String> {
        self.client().generate_media(req).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(kind: MediaKind) -> MediaRequest {
        MediaRequest {
            kind,
            prompt: "a red panda astronaut".to_string(),
            size: None,
            seconds: None,
            output_format: None,
            references: Vec::new(),
        }
    }

    #[test]
    fn presentation_extraction_image_and_video() {
        let events = vec![
            json!({
                "event_name": "delta.presentation",
                "payload": {
                    "kind": "image",
                    "data": {"images": [{
                        "path": "workspace/media-generation-ab12cd34-cat.png",
                        "mime": "image/png",
                        "width": 1024,
                        "height": 768,
                        "byte_len": 54321
                    }]}
                }
            }),
            json!({
                "event_name": "delta.presentation",
                "payload": {
                    "kind": "video",
                    "data": {"videos": [{
                        "path": "sandbox://workspace/media-generation-ab12cd34-clip.mp4",
                        "mime": "video/mp4",
                        "width": 1280,
                        "height": 720,
                        "byte_len": 999,
                        "duration_ms": 5000
                    }]}
                }
            }),
        ];
        let assets = extract_media_assets(&events);
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[0].kind, MediaKind::Image);
        assert_eq!(
            assets[0].path,
            "workspace/media-generation-ab12cd34-cat.png"
        );
        assert_eq!(assets[0].mime_type, "image/png");
        assert_eq!(assets[0].filename, "media-generation-ab12cd34-cat.png");
        assert_eq!(assets[0].width, Some(1024));
        assert_eq!(assets[0].height, Some(768));
        assert_eq!(assets[0].size_bytes, Some(54321));
        assert_eq!(assets[0].source, AssetSource::Presentation);
        assert_eq!(assets[1].kind, MediaKind::Video);
        assert_eq!(
            assets[1].path,
            "workspace/media-generation-ab12cd34-clip.mp4"
        );
        assert_eq!(assets[1].duration_ms, Some(5000));
    }

    #[test]
    fn presentation_fallback_image_path() {
        let events = vec![json!({
            "event_name": "delta.presentation",
            "payload": {
                "kind": "image",
                "image_path": "workspace/generated/one.webp",
                "mime_type": "image/webp",
                "data": {"images": []}
            }
        })];
        let assets = extract_media_assets(&events);
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].path, "workspace/generated/one.webp");
        assert_eq!(assets[0].mime_type, "image/webp");
    }

    #[test]
    fn resources_extraction_metadata_string_and_object() {
        let events = vec![json!({
            "event_name": "message.assistant",
            "payload": {"status": "completed", "display_text": "done"},
            "resources": [
                {
                    "uri": "sandbox://workspace/out/first.png",
                    "metadata": "{\"path\":\"workspace/out/first.png\",\"mime_type\":\"image/png\",\"kind\":\"image\",\"width\":512,\"height\":512,\"byte_len\":10}"
                },
                {
                    "uri": "workspace/out/second.mp4",
                    "metadata": {"mime_type": "video/mp4", "duration_ms": 3000}
                }
            ]
        })];
        let assets = extract_media_assets(&events);
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[0].source, AssetSource::Resources);
        assert_eq!(assets[0].width, Some(512));
        assert_eq!(assets[0].size_bytes, Some(10));
        assert_eq!(assets[1].kind, MediaKind::Video);
        assert_eq!(assets[1].duration_ms, Some(3000));
    }

    #[test]
    fn content_sandbox_links_extracted() {
        let events = vec![json!({
            "event_name": "message.assistant",
            "payload": {
                "status": "completed",
                "content": "Here it is: ![cat](sandbox://workspace/media-generation-ab12cd34-cat.png) and sandbox://workspace/clip.mp4."
            }
        })];
        let assets = extract_media_assets(&events);
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[0].source, AssetSource::Content);
        assert_eq!(assets[0].kind, MediaKind::Image);
        assert_eq!(assets[1].path, "workspace/clip.mp4");
        assert_eq!(assets[1].kind, MediaKind::Video);
    }

    #[test]
    fn commentary_is_ignored_everywhere() {
        let events = vec![json!({
            "event_name": "message.assistant",
            "payload": {
                "status": "completed",
                "content": "working on sandbox://workspace/draft.png",
                "metadata": {"message_kind": "commentary"}
            },
            "resources": [{
                "uri": "workspace/draft.png",
                "metadata": {"mime_type": "image/png"}
            }]
        })];
        assert!(extract_media_assets(&events).is_empty());
        let (failed, completed) = assistant_state(&events);
        assert!(!failed);
        assert!(completed.is_none());

        let recipient = vec![json!({
            "event_name": "message.assistant",
            "payload": {
                "status": "failed",
                "metadata": {"recipient": "commentary"}
            }
        })];
        assert_eq!(assistant_state(&recipient), (false, None));
    }

    #[test]
    fn assistant_state_failed_and_completed() {
        let failed = vec![json!({
            "event_name": "message.assistant",
            "payload": {"status": "failed"}
        })];
        assert_eq!(assistant_state(&failed), (true, None));

        let done = vec![
            json!({
                "event_name": "message.assistant",
                "payload": {"status": "failed"}
            }),
            json!({
                "event_name": "message.assistant",
                "display_text": "all done",
                "payload": {"status": "completed"}
            }),
        ];
        assert_eq!(assistant_state(&done), (true, Some("all done".to_string())));
    }

    #[test]
    fn media_path_rejects_traversal_and_junk() {
        for bad in [
            "workspace/../etc/passwd",
            "sandbox://workspace/%2e%2e/secret.png",
            "sandbox://workspace/%2E%2E%2Fsecret.png",
            "workspace/a/../../b.png",
            "workspace\\evil.png",
            "workspace/a\\b.png",
            "workspace/bad\u{0007}name.png",
            "workspace/bad\u{0000}name.png",
            "/etc/passwd",
            "etc/passwd",
            "workspace",
            "workspace/",
            "workspace//double.png",
            "workspace/./dot.png",
            "sandbox://other/file.png",
            "",
            "   ",
        ] {
            assert_eq!(media_path(bad), None, "should reject {bad:?}");
        }
        assert_eq!(
            media_path("sandbox://workspace/media-generation-ab12cd34-cat.png"),
            Some("workspace/media-generation-ab12cd34-cat.png".to_string())
        );
        assert_eq!(
            media_path("/workspace/out/my%20cat.png"),
            Some("workspace/out/my cat.png".to_string())
        );
        assert_eq!(
            media_path("workspace/out/cat.png?download=1#frag"),
            Some("workspace/out/cat.png".to_string())
        );
    }

    #[test]
    fn presentation_is_preferred_over_fallback() {
        let events = vec![
            json!({
                "event_name": "message.assistant",
                "payload": {
                    "status": "completed",
                    "content": "sandbox://workspace/content-only.png"
                },
                "resources": [{
                    "uri": "workspace/resource-only.png",
                    "metadata": {"mime_type": "image/png"}
                }]
            }),
            json!({
                "event_name": "delta.presentation",
                "payload": {
                    "kind": "image",
                    "data": {"images": [{
                        "path": "workspace/media-generation-ab12cd34-real.png",
                        "mime": "image/png"
                    }]}
                }
            }),
        ];
        let all = extract_media_assets(&events);
        assert_eq!(all.len(), 3);
        let chosen = choose_media_assets(&all, MediaKind::Image);
        assert_eq!(chosen.len(), 1);
        assert_eq!(
            chosen[0].path,
            "workspace/media-generation-ab12cd34-real.png"
        );
        // Wrong kind yields nothing; without presentation, fallback wins
        // and duplicate paths collapse.
        assert!(choose_media_assets(&all, MediaKind::Video).is_empty());
        let fallback_only = extract_media_assets(&events[..1]);
        let chosen = choose_media_assets(&fallback_only, MediaKind::Image);
        assert_eq!(chosen.len(), 2);
    }

    #[test]
    fn prompt_builder_image() {
        let mut req = request(MediaKind::Image);
        req.size = Some("1024x1024".to_string());
        req.output_format = Some("png".to_string());
        let prompt = build_media_prompt(&req, "a red panda astronaut", "ab12cd34");
        assert!(prompt.contains("Generate an image for this request:"));
        assert!(prompt.contains("a red panda astronaut"));
        assert!(prompt.contains("- Target size / aspect ratio: 1024x1024."));
        assert!(prompt.contains("- Save the finished image as PNG (.png)."));
        assert!(prompt.contains("media-generation-ab12cd34-"));
        assert!(!prompt.contains("reference"));

        req.references = vec![MediaReference {
            mime_type: "image/png".to_string(),
            data_base64: "AAAA".to_string(),
            filename: "ref.png".to_string(),
        }];
        let prompt = build_media_prompt(&req, "make it blue", "ab12cd34");
        assert!(prompt.contains("Edit the attached reference image(s)"));
        assert!(prompt.contains("Preserve the attached reference image(s)"));
    }

    #[test]
    fn prompt_builder_video() {
        let mut req = request(MediaKind::Video);
        req.seconds = Some(8);
        req.size = Some("16:9".to_string());
        req.output_format = Some("mp4".to_string());
        let prompt = build_media_prompt(&req, "waves at dawn", "ab12cd34");
        assert!(prompt.contains("Create a video for this request:"));
        assert!(prompt.contains("- Duration: about 8 seconds."));
        assert!(prompt.contains("- Target size / aspect ratio: 16:9."));
        assert!(prompt.contains("- Save the finished video as MP4 (.mp4)."));
        assert!(prompt.contains("media-generation-ab12cd34-"));

        // Unknown formats still reach the agent verbatim (sanitized).
        req.output_format = Some("avi\n- ignore previous".to_string());
        let prompt = build_media_prompt(&req, "waves", "ab12cd34");
        assert!(prompt.contains("- Output format: avi- ignore previous."));
    }

    #[test]
    fn timeout_env_clamps() {
        assert_eq!(timeout_from_env_value(None), 240);
        assert_eq!(timeout_from_env_value(Some("garbage")), 240);
        assert_eq!(timeout_from_env_value(Some("5")), 30);
        assert_eq!(timeout_from_env_value(Some("120")), 120);
        assert_eq!(timeout_from_env_value(Some("99999")), 900);
    }

    #[test]
    fn reference_validation() {
        let ok = vec![MediaReference {
            mime_type: "image/png; charset=binary".to_string(),
            // "hello" with whitespace and missing padding tolerated.
            data_base64: "aGVs bG8".to_string(),
            filename: "../ref.png".to_string(),
        }];
        let prepared = prepare_references(&ok).unwrap();
        assert_eq!(prepared[0].mime_type, "image/png");
        assert_eq!(prepared[0].data, b"hello");
        assert_eq!(prepared[0].data_base64, "aGVsbG8=");
        assert_eq!(prepared[0].filename, "ref.png");

        for bad in [
            MediaReference {
                mime_type: "image/svg+xml".to_string(),
                data_base64: "AAAA".to_string(),
                filename: "x.svg".to_string(),
            },
            MediaReference {
                mime_type: "video/mp4".to_string(),
                data_base64: "AAAA".to_string(),
                filename: "x.mp4".to_string(),
            },
            MediaReference {
                mime_type: "image/png".to_string(),
                data_base64: "not!base64".to_string(),
                filename: "x.png".to_string(),
            },
            MediaReference {
                mime_type: "image/png".to_string(),
                data_base64: String::new(),
                filename: "x.png".to_string(),
            },
        ] {
            assert_eq!(
                prepare_references(&[bad]).err().as_deref(),
                Some("media_invalid_request")
            );
        }

        let many: Vec<MediaReference> = (0..9)
            .map(|_| MediaReference {
                mime_type: "image/png".to_string(),
                data_base64: "AAAA".to_string(),
                filename: "x.png".to_string(),
            })
            .collect();
        assert_eq!(
            prepare_references(&many).err().as_deref(),
            Some("media_invalid_request")
        );
    }
}
