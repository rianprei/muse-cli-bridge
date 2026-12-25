//! Parser for the MSP JSONL stream emitted by `muse exec --json`.
//! Total parser: malformed lines are ignored, never an error.

use bridge_core::{Chunk, ChunkKind};
use serde_json::Value;

pub fn parse_event(line: &str) -> Option<Chunk> {
    let event: Value = serde_json::from_str(line).ok()?;
    let payload_type = event.get("payload_type")?.as_str()?;
    if !["run.output.delta", "run.terminal.completed", "run.usage"].contains(&payload_type) {
        return None;
    }
    let payload = event.get("payload")?;
    if !payload.is_object() {
        return None;
    }
    if payload_type == "run.usage" {
        return Some(Chunk::new(ChunkKind::Usage).with_data(payload.clone()));
    }
    let text = payload.get("text")?.as_str()?;
    Some(if payload_type == "run.output.delta" {
        Chunk::text_delta(text)
    } else {
        Chunk::final_text(text)
    })
}
